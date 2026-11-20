//! Records a PTY byte stream into a store.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ops::Range;

use crate::encode::Target;
use crate::error::{Corruption, Error, Result, StoreContext, StoreError, StoreOp, corrupt};
use crate::image::{ImageHash, ImageSource, NoImageSource, Replay};
use crate::input::Input;
use crate::log::{
    self, FOCUS, IMAGE_INDEX, KeyHead, OUTPUT, PlacementRecord, RESIZE, RESOLVED, RowEncoder,
    RowRecord, SegmentWriter, TERMINAL, decode_dims, decode_resolved, decode_terminal,
    encode_keyframe, key_path, out_path, read_key_head, read_keyframe, read_records, record,
    resize_payload, resolved_payload,
};
use crate::reader::{Restore, restore_term};
use crate::replica::{Cursor, records_since};
use crate::store::Store;
use crate::term::{Dimensions, ENGINE_VERSION, Effect, Output, Term, TerminalInfo};

/// When the recorder takes keyframes and how much raw output it keeps. New
/// fields may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Raw output is kept for at least the last `raw_rows` rows; `u64::MAX` keeps all of it.
    pub raw_rows: u64,
    /// A keyframe after this many new rows.
    pub keyframe_rows: u64,
    /// A keyframe after this many output bytes.
    pub keyframe_bytes: u64,
    /// Row- and byte-triggered keyframes are at least this far apart in
    /// `at_micros`; `checkpoint`, `resize` and `set_terminal` are not.
    pub keyframe_micros: u64,
    /// Rows per row segment, and placements per placement segment.
    pub segment_rows: u64,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            raw_rows: 1_000,
            keyframe_rows: 500,
            keyframe_bytes: 4 << 20,
            keyframe_micros: 250_000,
            segment_rows: 65_536,
        }
    }
}

pub(crate) fn check(dims: Dimensions) -> Result<Dimensions> {
    if dims.cols == 0 || dims.rows == 0 {
        return Err(Error::InvalidDimensions(dims));
    }
    Ok(dims)
}

enum Step {
    /// An image the store lacks, as WebP.
    Image(ImageHash, Vec<u8>),
    Placement(PlacementRecord),
    /// A read of the image source, logged before the output record that
    /// holds the sequence that read it.
    Resolved(Option<Vec<u8>>),
    Key {
        /// Input index the keyframe was taken after.
        at: usize,
        meta: KeyHead,
        /// Where the keyframe lies in `Recorder::key_buf`.
        key: Range<usize>,
        /// Rows staged before the keyframe.
        rows: usize,
    },
}

/// The one writer of a log. The host guarantees that only one recorder works
/// on a store. After a store error every call returns `Error::Failed`: the
/// engine may be ahead of the log, so open the store again.
///
/// Calls block on the store. Run one recorder per session on its own thread
/// (or `spawn_blocking`); it is `Send`.
pub struct Recorder<S: Store> {
    store: S,
    options: Options,
    term: Term,
    position: u64,
    next_row: u64,
    /// Keyframes still in the store, oldest first; the raw log of each starts at its position.
    keys: Vec<KeyHead>,
    pending: bool,
    /// The first row of the history: ED 3 erased the rows before it.
    history_start: u64,
    /// The first placement the history may still show.
    placement_start: u64,
    rows: SegmentWriter<RowRecord>,
    placements: SegmentWriter<PlacementRecord>,
    /// The hashes in the image index.
    images: HashSet<ImageHash>,
    source: Box<dyn ImageSource + Send>,
    /// The store error that left the engine ahead of the log.
    failed: Option<StoreError>,
    // Buffers reused from call to call.
    row_encoder: RowEncoder,
    record_buf: Vec<u8>,
    key_buf: Vec<u8>,
    /// The raw log of the newest keyframe.
    out_path: String,
    /// The `at_micros` of the last record in `out_path`.
    out_at: Option<u64>,
}

impl<S: Store> Recorder<S> {
    /// Starts a log in an empty store.
    pub fn create(store: S, dims: Dimensions, at_micros: u64, options: Options) -> Result<Self> {
        let dims = check(dims)?;
        if !store.list("keys").at(StoreOp::List, "keys")?.is_empty() {
            return Err(Error::Exists);
        }
        // Without a keyframe nothing else counts: leftovers of an interrupted create.
        for dir in ["out", "rows", "placements", "images"] {
            for name in store.list(dir).at(StoreOp::List, dir)? {
                let path = format!("{dir}/{name}");
                store.remove(&path).at(StoreOp::Remove, &path)?;
            }
        }
        if store
            .size(IMAGE_INDEX)
            .at(StoreOp::Size, IMAGE_INDEX)?
            .is_some()
        {
            store.remove(IMAGE_INDEX).at(StoreOp::Remove, IMAGE_INDEX)?;
        }
        let term = Term::new(dims);
        let out = out_path(0);
        store.append(&out, &[]).at(StoreOp::Append, &out)?;
        let rows = SegmentWriter::new(&store, options.segment_rows)?;
        let placements = SegmentWriter::new(&store, options.segment_rows)?;
        let mut key_buf = Vec::new();
        let head = KeyHead {
            engine: ENGINE_VERSION,
            position: 0,
            at_micros,
            next_row: 0,
            history_start: 0,
            placement_start: 0,
        };
        encode_keyframe(&mut key_buf, &head, term.state());
        let key = key_path(0);
        store.put(&key, &key_buf).at(StoreOp::Put, &key)?;
        Ok(Recorder {
            store,
            options,
            term,
            position: 0,
            next_row: 0,
            keys: vec![head],
            pending: false,
            history_start: 0,
            placement_start: 0,
            rows,
            placements,
            images: HashSet::new(),
            source: Box::new(NoImageSource),
            failed: None,
            row_encoder: RowEncoder::default(),
            record_buf: Vec::new(),
            key_buf,
            out_path: out,
            out_at: None,
        })
    }

    /// Continues a log: cuts torn tails, loads the newest keyframe and replays
    /// the raw output after it.
    pub fn open(store: S, options: Options) -> Result<Self> {
        let positions = log::numbers(&store, "keys", "")?;
        let Some(&newest) = positions.last() else {
            return Err(Error::Missing);
        };
        let keys = positions
            .iter()
            .map(|&p| read_key_head(&store, p))
            .collect::<Result<Vec<_>>>()?;
        let (key, state) = read_keyframe(&store, newest)?;

        let out = out_path(newest);
        let (records, complete) = read_records(&store, &out)?;
        match store.size(&out).at(StoreOp::Size, &out)? {
            None => store.append(&out, &[]).at(StoreOp::Append, &out)?,
            Some(size) if size > complete => {
                store.truncate(&out, complete).at(StoreOp::Truncate, &out)?
            }
            Some(_) => {}
        }
        let mut rows = SegmentWriter::<RowRecord>::new(&store, options.segment_rows)?;
        let stored = rows.repair(&store)?;
        if stored < key.next_row {
            return Err(corrupt("rows", Corruption::Inconsistent));
        }
        let mut placements = SegmentWriter::<PlacementRecord>::new(&store, options.segment_rows)?;
        let stored_placements = placements.repair(&store)?;
        if stored_placements < state.images.next_placement {
            return Err(corrupt("placements", Corruption::Inconsistent));
        }
        let (_, mut images) = log::stored_images(&store)?;

        let mut term = Term::from_state(state);
        let mut position = newest;
        let mut next_row = key.next_row;
        let mut history_start = key.history_start;
        let mut placement_start = key.placement_start;
        let mut cut_placements = None;
        let mut erased = false;
        let mut row_encoder = RowEncoder::default();
        let mut replayed_placements = Vec::new();
        let mut failed = None;
        let mut scratch = Output::default();
        let mut replay = Replay::default();
        // Where each logged resolution not yet read starts in the raw log.
        let mut unread = VecDeque::new();
        let ats: Vec<(u64, u64)> = records.iter().map(|r| (r.start, r.at_micros)).collect();
        for rec in records {
            let base = position;
            let start = rec.start;
            let mut sink = |e: Effect<'_>| match e {
                Effect::Image(hash, webp) => {
                    if let Err(e) = log::store_image(&store, &mut images, &hash, webp) {
                        failed.get_or_insert(e);
                    }
                }
                Effect::Placement(p) if p.id >= stored_placements => {
                    replayed_placements.push(PlacementRecord {
                        at_micros: rec.at_micros,
                        placement: p.clone(),
                    });
                }
                Effect::Frozen { line, at } => {
                    if next_row >= stored {
                        rows.stage(next_row, rec.at_micros, base + at as u64, |out| {
                            row_encoder.encode(line, out)
                        });
                    }
                    next_row += 1;
                }
                Effect::HistoryErased {
                    placements_from,
                    next_placement,
                } => {
                    history_start = next_row;
                    placement_start = placements_from;
                    rows.cut(next_row);
                    cut_placements = Some(next_placement);
                    erased = true;
                }
                _ => {}
            };
            match rec.kind {
                OUTPUT => {
                    term.feed(&rec.payload, &mut replay, &mut scratch, &mut sink);
                    scratch.clear();
                    position += rec.payload.len() as u64;
                    unread.drain(..unread.len() - replay.0.len());
                }
                RESIZE => term.resize(check(decode_dims(&out, &rec.payload)?)?, &mut sink),
                TERMINAL => term.set_terminal(decode_terminal(&out, &rec.payload)?),
                RESOLVED => {
                    replay.0.push_back(decode_resolved(&out, &rec.payload)?);
                    unread.push_back(start);
                }
                FOCUS => {}
                _ => return Err(corrupt(&out, Corruption::Undecodable)),
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        // Resolutions whose output the torn tail lost would answer later reads.
        let mut out_at = ats.last().map(|&(_, at)| at);
        if let Some(&cut) = unread.front() {
            store.truncate(&out, cut).at(StoreOp::Truncate, &out)?;
            out_at = ats
                .iter()
                .rev()
                .find(|&&(start, _)| start < cut)
                .map(|&(_, at)| at);
        }
        // Placements and rows of output the raw log lost with its torn tail go too.
        let next_placement = term.state().images.next_placement;
        if stored_placements > next_placement {
            placements.truncate(&store, next_placement)?;
        }
        if let Some(id) = cut_placements {
            placements.cut(id);
        }
        placements.append(&store, &replayed_placements)?;
        if stored > next_row {
            rows.truncate(&store, next_row)?;
        }
        rows.write(&store, rows.staged())?;
        Ok(Recorder {
            store,
            options,
            term,
            position,
            next_row,
            keys,
            // A keyframe of another engine version is replaced at the next
            // chance, and an erased history is recorded by the next one.
            pending: erased || key.engine != ENGINE_VERSION,
            history_start,
            placement_start,
            rows,
            placements,
            images,
            source: Box::new(NoImageSource),
            failed: None,
            row_encoder,
            record_buf: Vec::new(),
            key_buf: Vec::new(),
            out_path: out,
            out_at,
        })
    }

    /// Records output from the PTY. Clears `out`, then fills it with what
    /// goes to every attached terminal, the answers for the PTY and the side
    /// effects for the host. A sequence the bytes leave unfinished is held
    /// back until the call that completes it.
    pub fn output(&mut self, at_micros: u64, bytes: &[u8], out: &mut Output) -> Result<()> {
        out.clear();
        self.guarded(|r| r.output_inner(at_micros, bytes, out))
    }

    fn output_inner(&mut self, at_micros: u64, bytes: &[u8], out: &mut Output) -> Result<()> {
        let base = self.position;
        let mut next_row = self.next_row;
        let mut pending = self.pending;
        let mut history_start = self.history_start;
        let mut placement_start = self.placement_start;
        let mut cut_placements = None;
        let mut steps = Vec::new();
        let Recorder {
            term,
            source,
            rows,
            row_encoder,
            key_buf,
            options,
            keys,
            images,
            ..
        } = self;
        let mut last = *keys.last().expect("a log has a keyframe");
        key_buf.clear();
        term.feed(bytes, &mut **source, out, &mut |e| match e {
            Effect::Image(hash, webp) => {
                if !images.contains(&hash) {
                    steps.push(Step::Image(hash, webp.to_vec()));
                }
            }
            Effect::Placement(p) => steps.push(Step::Placement(PlacementRecord {
                at_micros,
                placement: p.clone(),
            })),
            Effect::Resolved(data) => steps.push(Step::Resolved(data)),
            Effect::Frozen { line, at } => {
                rows.stage(next_row, at_micros, base + at as u64, |out| {
                    row_encoder.encode(line, out)
                });
                next_row += 1;
            }
            Effect::Ground(at, state) => {
                let position = base + at as u64;
                let triggered = next_row - last.next_row >= options.keyframe_rows
                    || position - last.position >= options.keyframe_bytes;
                let due = pending
                    || (triggered
                        && at_micros.saturating_sub(last.at_micros) >= options.keyframe_micros);
                if due && position > last.position && state.images.upload.is_none() {
                    let meta = KeyHead {
                        engine: ENGINE_VERSION,
                        position,
                        at_micros,
                        next_row,
                        history_start,
                        placement_start,
                    };
                    let start = key_buf.len();
                    encode_keyframe(key_buf, &meta, state);
                    steps.push(Step::Key {
                        at,
                        meta,
                        key: start..key_buf.len(),
                        rows: rows.staged(),
                    });
                    last = meta;
                    pending = false;
                }
            }
            Effect::HistoryErased {
                placements_from,
                next_placement,
            } => {
                history_start = next_row;
                placement_start = placements_from;
                rows.cut(next_row);
                cut_placements = Some(next_placement);
                // The keyframe at the next ground carries the boundary.
                pending = true;
            }
        });
        self.pending = pending;
        self.history_start = history_start;
        self.placement_start = placement_start;
        if let Some(id) = cut_placements {
            self.placements.cut(id);
        }
        let key_buf = std::mem::take(&mut self.key_buf);
        let written = self.write_steps(at_micros, bytes, steps, &key_buf);
        self.key_buf = key_buf;
        written?;
        self.position = base + bytes.len() as u64;
        self.next_row = next_row;
        Ok(())
    }

    /// Writes what one output call produced. Images, placements and
    /// resolutions go first, then the raw log, so that what the store holds
    /// can always be replayed; rows and keyframes follow.
    fn write_steps(
        &mut self,
        at_micros: u64,
        bytes: &[u8],
        steps: Vec<Step>,
        key_buf: &[u8],
    ) -> Result<()> {
        let mut logged = 0;
        let mut written = 0;
        let mut placements = Vec::new();
        let mut resolved = Vec::new();
        for step in steps {
            match step {
                Step::Image(hash, webp) => {
                    log::store_image(&self.store, &mut self.images, &hash, &webp)?
                }
                Step::Placement(p) => placements.push(p),
                Step::Resolved(data) => resolved.push(data),
                Step::Key {
                    at,
                    meta,
                    key,
                    rows,
                } => {
                    self.placements.append(&self.store, &placements)?;
                    placements.clear();
                    for data in resolved.drain(..) {
                        self.log(RESOLVED, at_micros, &resolved_payload(data.as_deref()))?;
                    }
                    self.log(OUTPUT, at_micros, &bytes[logged..at])?;
                    logged = at;
                    self.rows.write(&self.store, rows - written)?;
                    written = rows;
                    self.write_keyframe(meta, &key_buf[key])?;
                }
            }
        }
        self.placements.append(&self.store, &placements)?;
        for data in resolved {
            self.log(RESOLVED, at_micros, &resolved_payload(data.as_deref()))?;
        }
        self.log(OUTPUT, at_micros, &bytes[logged..])?;
        self.rows.write(&self.store, self.rows.staged())
    }

    /// Records a new window size and applies it; lines pushed off the top freeze.
    pub fn resize(&mut self, at_micros: u64, dims: Dimensions) -> Result<()> {
        self.guarded(|r| r.resize_inner(at_micros, dims))
    }

    fn resize_inner(&mut self, at_micros: u64, dims: Dimensions) -> Result<()> {
        let dims = check(dims)?;
        self.log(RESIZE, at_micros, &resize_payload(dims))?;
        let (position, mut next_row) = (self.position, self.next_row);
        let Recorder {
            term,
            rows,
            row_encoder,
            ..
        } = self;
        term.resize(dims, &mut |e| {
            if let Effect::Frozen { line, .. } = e {
                rows.stage(next_row, at_micros, position, |out| {
                    row_encoder.encode(line, out)
                });
                next_row += 1;
            }
        });
        self.rows.write(&self.store, self.rows.staged())?;
        self.next_row = next_row;
        self.checkpoint_inner(at_micros)
    }

    /// Records the cell size and colours of the terminals and applies them;
    /// queries are answered from them. Takes a keyframe when they changed.
    pub fn set_terminal(&mut self, at_micros: u64, info: TerminalInfo) -> Result<()> {
        self.guarded(|r| r.set_terminal_inner(at_micros, info))
    }

    fn set_terminal_inner(&mut self, at_micros: u64, info: TerminalInfo) -> Result<()> {
        if info.cell_width == 0 || info.cell_height == 0 {
            return Err(Error::InvalidCellSize {
                width: info.cell_width,
                height: info.cell_height,
            });
        }
        if self.term.state().terminal == info {
            return Ok(());
        }
        let payload = postcard::to_allocvec(&info).expect("postcard serializes every info");
        self.log(TERMINAL, at_micros, &payload)?;
        self.term.set_terminal(info);
        self.checkpoint_inner(at_micros)
    }

    /// Where kitty file, temporary-file and shared-memory transfers are read
    /// from; without one they fail. Each result is logged, so a replay of
    /// the log never reads again.
    pub fn set_image_source(&mut self, source: Box<dyn ImageSource + Send>) {
        self.source = source;
    }

    /// Records a focus change. The screen keeps no focus state.
    pub fn focus(&mut self, at_micros: u64, focused: bool) -> Result<()> {
        self.guarded(|r| r.log(FOCUS, at_micros, &[focused as u8]))
    }

    /// Takes a keyframe now, or at the end of an unfinished sequence or
    /// chunked image upload.
    pub fn checkpoint(&mut self, at_micros: u64) -> Result<()> {
        self.guarded(|r| r.checkpoint_inner(at_micros))
    }

    fn checkpoint_inner(&mut self, at_micros: u64) -> Result<()> {
        self.pending = true;
        let last = *self.keys.last().expect("a log has a keyframe");
        if self.term.at_ground() && self.position > last.position {
            let meta = KeyHead {
                engine: ENGINE_VERSION,
                position: self.position,
                at_micros,
                next_row: self.next_row,
                history_start: self.history_start,
                placement_start: self.placement_start,
            };
            let mut key = std::mem::take(&mut self.key_buf);
            key.clear();
            encode_keyframe(&mut key, &meta, self.term.state());
            let written = self.write_keyframe(meta, &key);
            self.key_buf = key;
            written?;
            self.pending = false;
        }
        Ok(())
    }

    /// Runs a mutator unless an earlier store error poisoned the recorder;
    /// a store error poisons it.
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if let Some(e) = &self.failed {
            return Err(Error::Failed(e.clone()));
        }
        let result = f(self);
        if let Err(Error::Store(e)) = &result {
            self.failed = Some(e.clone());
        }
        result
    }

    /// What a new terminal needs, as `Reader::restore` gives it, with the last
    /// `history_rows` rows in its scrollback. After `bytes`, the terminal
    /// follows `Output::shared` of the next calls.
    pub fn restore(&self, target: &Target, history_rows: u64) -> Result<Restore> {
        restore_term(
            &self.store,
            &self.term,
            self.position,
            self.history_start..self.next_row,
            target,
            history_rows,
        )
    }

    /// The records a replica at `cursor` lacks, at least one and about
    /// `max_bytes` of them unless it lacks none, and the cursor after them.
    /// A host calls it after each call that records, until it returns none.
    pub fn records_since(&self, cursor: &Cursor, max_bytes: u64) -> Result<(Vec<u8>, Cursor)> {
        records_since(&self.store, cursor, max_bytes)
    }

    /// Output bytes recorded so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn row_count(&self) -> u64 {
        self.next_row
    }

    /// Rows `range`, clamped to the history and the row count, as
    /// `Reader::rows` gives them.
    pub fn rows(&self, range: Range<u64>, target: &Target) -> Result<Vec<u8>> {
        let bounds = self.history_start..self.next_row;
        crate::reader::rows_bytes(&self.store, range, bounds, target)
    }

    /// The first row of the history: ED 3 (as `clear` sends) erased the rows
    /// before it.
    pub fn history_start(&self) -> u64 {
        self.history_start
    }

    pub fn dims(&self) -> Dimensions {
        self.term.state().dims()
    }

    /// Appends the bytes the program expects for a participant's `input`
    /// under the current modes; nothing when they give it no encoding. The
    /// host writes them to the PTY, for the participant in control only. A
    /// focus change is also recorded with `focus`.
    pub fn encode_input(&self, input: &Input, out: &mut Vec<u8>) {
        crate::input::encode(self.term.state(), input, out);
    }

    /// Whether the program reports the mouse; without it, a host uses the
    /// mouse itself, for selection and scrolling back.
    pub fn mouse_tracking(&self) -> bool {
        crate::input::mouse_tracking(self.term.state())
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &crate::term::State {
        self.term.state()
    }

    fn log(&mut self, kind: u8, at_micros: u64, payload: &[u8]) -> Result<()> {
        if kind == OUTPUT && payload.is_empty() {
            return Ok(());
        }
        self.record_buf.clear();
        record(kind, at_micros, self.out_at, payload, &mut self.record_buf);
        self.store
            .append(&self.out_path, &self.record_buf)
            .at(StoreOp::Append, &self.out_path)?;
        self.out_at = Some(at_micros);
        Ok(())
    }

    /// Writes a keyframe, starts its raw log and compacts.
    fn write_keyframe(&mut self, meta: KeyHead, bytes: &[u8]) -> Result<()> {
        let key = key_path(meta.position);
        self.store.put(&key, bytes).at(StoreOp::Put, &key)?;
        self.out_path = out_path(meta.position);
        self.store
            .append(&self.out_path, &[])
            .at(StoreOp::Append, &self.out_path)?;
        self.out_at = None;
        self.keys.push(meta);
        self.compact(meta.next_row)
    }

    /// Drops the raw log and keyframes before the newest keyframe that is at
    /// least `raw_rows` rows old, and the rows, placements and images before
    /// the newest keyframe's history boundary. Raw output before the boundary
    /// stays as long as `raw_rows` keeps it: replicas follow the log by it.
    /// The bounds come from the newest keyframe, which is durable.
    fn compact(&mut self, next_row: u64) -> Result<()> {
        let newest = *self.keys.last().expect("a log has a keyframe");
        let keep = next_row
            .checked_sub(self.options.raw_rows)
            .and_then(|t| self.keys.iter().rposition(|k| k.next_row <= t))
            .unwrap_or(0);
        for old in self.keys.drain(..keep) {
            let (out, key) = (out_path(old.position), key_path(old.position));
            self.store.remove(&out).at(StoreOp::Remove, &out)?;
            self.store.remove(&key).at(StoreOp::Remove, &key)?;
        }
        log::drop_segments::<RowRecord>(&self.store, newest.history_start)?;
        if log::drop_segments::<PlacementRecord>(&self.store, newest.placement_start)? {
            self.collect_images(newest.placement_start)?;
        }
        Ok(())
    }

    /// Removes the images no stored placement, no placement since the
    /// boundary and no program image id refers to. Their entries stay in the
    /// image index; the engine reports a removed image again when a transfer
    /// brings it back, and it is stored and indexed anew.
    fn collect_images(&mut self, placement_start: u64) -> Result<()> {
        let store = &self.store;
        let images = &self.term.state().images;
        let stored = log::read::<PlacementRecord>(
            store,
            log::first::<PlacementRecord>(store)?..log::count::<PlacementRecord>(store)?,
        )?;
        let keep: BTreeSet<ImageHash> = stored
            .iter()
            .map(|r| r.placement.image)
            .chain(
                images
                    .placed
                    .range(placement_start..)
                    .map(|(_, p)| p.public.image),
            )
            .chain(images.by_kitty_id.values().map(|k| k.hash))
            .collect();
        self.term.retain_images(&keep);
        log::remove_images(store, &mut self.images, &keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::tests::difference;
    use crate::reader::{Event, Reader};
    use crate::store::MemStore;
    use crate::term::tests::dims;
    use crate::term::{Signal, State};
    use crate::testgen::{Rng, Vocab, png, stream};

    /// One output call into a fresh `Output`.
    fn output<S: Store>(rec: &mut Recorder<S>, at: u64, bytes: &[u8]) -> Result<Output> {
        let mut out = Output::default();
        rec.output(at, bytes, &mut out).map(|()| out)
    }

    #[test]
    fn output_replaces_what_the_buffer_held() {
        let mut rec =
            Recorder::create(MemStore::default(), dims(80, 24), 1, Options::default()).unwrap();
        let mut out = Output::default();
        rec.output(2, b"a\x1b[6n", &mut out).unwrap();
        assert_eq!(
            (&out.shared[..], &out.reply[..]),
            (&b"a"[..], &b"\x1b[1;2R"[..])
        );
        rec.output(3, b"b\x07", &mut out).unwrap();
        assert_eq!(out.signals, [Signal::Bell]);
        rec.output(4, b"c", &mut out).unwrap();
        assert_eq!(
            out,
            Output {
                shared: b"c".to_vec(),
                ..Output::default()
            }
        );
    }

    #[test]
    fn a_raw_record_header_is_a_few_bytes() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 0, Options::default()).unwrap();
        for n in 1..=1000 {
            output(&mut rec, n, b"x").unwrap();
        }
        let size: u64 = store
            .list("out")
            .unwrap()
            .iter()
            .map(|name| store.size(&format!("out/{name}")).unwrap().unwrap())
            .sum();
        assert!(size <= 3 * 1000 + 16, "{size} bytes");
    }

    /// Timestamps from a counter.
    #[derive(Default)]
    struct Clock(u64);

    impl Clock {
        fn tick(&mut self) -> u64 {
            self.0 += 1;
            self.0
        }
    }

    /// The default options with keyframes as often as rows and bytes ask for them.
    fn no_interval() -> Options {
        Options {
            keyframe_micros: 0,
            ..Options::default()
        }
    }

    #[test]
    fn keyframes_wait_for_the_interval() {
        let store = MemStore::default();
        let options = Options {
            keyframe_rows: 10,
            keyframe_micros: 1_000,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 0, options).unwrap();
        let keys = || store.list("keys").unwrap().len();
        output(&mut rec, 1, &lines(1..=50)).unwrap();
        assert_eq!(keys(), 1);
        output(&mut rec, 1_000, b"x").unwrap();
        assert_eq!(keys(), 2);
        output(&mut rec, 1_001, b"y").unwrap();
        rec.checkpoint(1_002).unwrap();
        assert_eq!(keys(), 3, "a checkpoint is immediate");
        assert_restores(&Reader::open(store.clone()).unwrap(), rec.state());
    }

    /// A store that keeps nothing.
    struct Discard;

    impl Store for Discard {
        fn list(&self, _: &str) -> std::io::Result<Vec<String>> {
            Ok(Vec::new())
        }

        fn size(&self, _: &str) -> std::io::Result<Option<u64>> {
            Ok(None)
        }

        fn read_at(&self, _: &str, _: u64, _: u64) -> std::io::Result<Vec<u8>> {
            Ok(Vec::new())
        }

        fn append(&self, _: &str, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }

        fn put(&self, _: &str, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }

        fn truncate(&self, _: &str, _: u64) -> std::io::Result<()> {
            Ok(())
        }

        fn remove(&self, _: &str) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn steady_recording_does_not_allocate() {
        let mut input = Vec::new();
        for n in 0..2_000 {
            crate::testgen::numbered_line(n, true, &mut input);
        }
        let mut rec = Recorder::create(Discard, dims(80, 24), 0, Options::default()).unwrap();
        let mut out = Output::default();
        // One timestamp throughout: no keyframe after the first.
        let mut pass = || {
            for chunk in input.chunks(4 << 10) {
                rec.output(1, chunk, &mut out).unwrap();
            }
        };
        pass();
        let ((), n) = crate::testalloc::allocations(pass);
        assert_eq!(n, 0);
    }

    fn lines(range: std::ops::RangeInclusive<u64>) -> Vec<u8> {
        range
            .flat_map(|n| format!("{n}\r\n").into_bytes())
            .collect()
    }

    fn assert_restores(reader: &Reader<MemStore>, live: &State) {
        let restore = reader.restore(&Target::FULL, 0).unwrap();
        let mut term = Term::new(restore.dims);
        term.feed(
            &crate::encode::tests::kitty(&restore.bytes),
            &mut NoImageSource,
            &mut Output::default(),
            &mut |_| {},
        );
        if let Some(diff) = difference(live, term.state()) {
            panic!("restore differs from the live state: {diff}");
        }
    }

    #[test]
    fn the_recorder_restores_as_the_reader_does() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        output(&mut rec, 2, &lines(1..=100)).unwrap();
        output(&mut rec, 3, b"abc\x1b[3").unwrap();
        let live = rec.restore(&Target::FULL, 50).unwrap();
        let read = Reader::open(store)
            .unwrap()
            .restore(&Target::FULL, 50)
            .unwrap();
        assert_eq!(
            live.position,
            rec.position() - 3,
            "the carried CSI is resent"
        );
        assert_eq!(live.dims, dims(80, 24));
        assert_eq!(live, read);
    }

    fn output_of(events: &[Event]) -> Vec<u8> {
        events
            .iter()
            .flat_map(|e| match e {
                Event::Output { bytes, .. } => bytes.clone(),
                _ => Vec::new(),
            })
            .collect()
    }

    fn row_numbers(reader: &Reader<MemStore>) -> Vec<u64> {
        let count = reader.row_count().unwrap();
        reader
            .row_records(0..count)
            .unwrap()
            .iter()
            .map(|r| r.row.text().parse().unwrap())
            .collect()
    }

    #[test]
    fn restore_equals_the_live_state() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let options = Options {
            keyframe_rows: 50,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), dims(80, 24), clock.tick(), options).unwrap();
        let reader = Reader::open(store).unwrap();
        let mut rng = Rng::new(42);
        let sizes = [dims(100, 30), dims(60, 12), dims(90, 40)];
        for (round, size) in sizes.iter().enumerate() {
            let input = stream(&mut rng, 1_000_000, rec.dims(), Vocab { kitty_ids: true });
            let mut at = 0;
            while at < input.len() {
                let end = (at + rng.range(1, 4096) as usize).min(input.len());
                output(&mut rec, clock.tick(), &input[at..end]).unwrap();
                at = end;
            }
            assert_restores(&reader, rec.state());
            rec.resize(clock.tick(), *size).unwrap();
            assert_restores(&reader, rec.state());
            assert_eq!(
                reader.restore(&Target::FULL, 0).unwrap().dims,
                *size,
                "round {round}"
            );
        }
    }

    #[test]
    fn rows_are_endless() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let options = Options {
            segment_rows: 10_000,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), dims(80, 24), clock.tick(), options).unwrap();
        for start in (1..=60_000).step_by(1_000) {
            output(&mut rec, clock.tick(), &lines(start..=start + 999)).unwrap();
        }
        let reader = Reader::open(store.clone()).unwrap();
        assert_eq!(rec.row_count(), 59_977);
        assert_eq!(reader.row_count().unwrap(), 59_977);
        assert_eq!(log::segments(&store, "rows").unwrap().len(), 6);

        let texts: Vec<String> = reader
            .row_records(50_000..50_003)
            .unwrap()
            .iter()
            .map(|r| r.row.text())
            .collect();
        assert_eq!(texts, ["50001", "50002", "50003"]);
        let block = String::from_utf8(reader.rows(50_000..50_002, &Target::FULL).unwrap()).unwrap();
        let (first, second) = (block.find("50001").unwrap(), block.find("50002").unwrap());
        assert!(block[first..second].contains("\r\n"), "{block:?}");
        assert_eq!(reader.row_records(59_970..70_000).unwrap().len(), 7);

        // Each output call freezes 1,000 rows with one timestamp.
        let at = reader.row_records(33_333..33_334).unwrap()[0].at_micros;
        let row = reader.row_at_time(at).unwrap();
        assert_eq!(reader.row_records(row..row + 1).unwrap()[0].at_micros, at);
        assert!(reader.row_records(row - 1..row).unwrap()[0].at_micros < at);
        assert!(row <= 33_333 && 33_333 - row < 1_000);
        assert_eq!(reader.row_at_time(0).unwrap(), 0);
        assert_eq!(reader.row_at_time(u64::MAX).unwrap(), 59_977);
    }

    #[test]
    fn plain_rows_need_no_sgr() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 0, Options::default()).unwrap();
        let mut input = b"plain\r\n\x1b[31mred\x1b[0m plain\r\n".to_vec();
        input.extend(lines(1..=30));
        output(&mut rec, 1, &input).unwrap();
        let reader = Reader::open(store).unwrap();
        assert_eq!(
            String::from_utf8(reader.rows(0..2, &Target::FULL).unwrap()).unwrap(),
            "\x1b[0mplain\r\n\x1b[0;38;5;1mred\x1b[0m plain\r\n"
        );
    }

    fn total_size(store: &MemStore, dir: &str) -> u64 {
        store
            .list(dir)
            .unwrap()
            .iter()
            .map(|name| store.size(&format!("{dir}/{name}")).unwrap().unwrap())
            .sum()
    }

    #[test]
    fn plain_rows_cost_little() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let mut rec = Recorder::create(
            store.clone(),
            dims(80, 24),
            clock.tick(),
            Options::default(),
        )
        .unwrap();
        for chunk in lines(1..=10_000).chunks(4_096) {
            output(&mut rec, clock.tick(), chunk).unwrap();
        }
        let size = total_size(&store, "rows");
        assert!(
            size <= 9 * rec.row_count(),
            "{size} bytes for {} rows",
            rec.row_count()
        );
        let reader = Reader::open(store).unwrap();
        assert_eq!(
            row_numbers(&reader),
            (1..=rec.row_count()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_rebuilt_index_reads_the_same() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let options = Options {
            segment_rows: 1_000,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), dims(80, 24), clock.tick(), options.clone()).unwrap();
        for chunk in lines(1..=5_000).chunks(1_000) {
            output(&mut rec, clock.tick(), chunk).unwrap();
        }
        let reader = Reader::open(store.clone()).unwrap();
        let read = |reader: &Reader<MemStore>| {
            let count = reader.row_count().unwrap();
            let records = reader.row_records(0..count).unwrap();
            let at = records[3_333].at_micros;
            (records, reader.row_at_time(at).unwrap())
        };
        let before = read(&reader);
        drop(rec);
        let first = *log::segments(&store, "rows").unwrap().last().unwrap();
        store.remove(&format!("rows/{first:020}.idx")).unwrap();
        let _rec = Recorder::open(store.clone(), options).unwrap();
        assert_eq!(read(&reader), before);
    }

    #[test]
    fn reopen_after_a_torn_tail() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let mut rec =
            Recorder::create(store.clone(), dims(80, 24), clock.tick(), no_interval()).unwrap();
        for start in (1..=3_000).step_by(7) {
            output(&mut rec, clock.tick(), &lines(start..=start + 6)).unwrap();
        }
        drop(rec);
        let out = out_path(*log::numbers(&store, "out", "").unwrap().last().unwrap());
        store
            .truncate(&out, store.size(&out).unwrap().unwrap() - 5)
            .unwrap();
        let first = *log::segments(&store, "rows").unwrap().last().unwrap();
        let seg = format!("rows/{first:020}.seg");
        store
            .truncate(&seg, store.size(&seg).unwrap().unwrap() - 3)
            .unwrap();

        let mut rec = Recorder::open(store.clone(), no_interval()).unwrap();
        output(&mut rec, clock.tick(), &lines(3_006..=3_105)).unwrap();
        let reader = Reader::open(store).unwrap();
        let numbers = row_numbers(&reader);
        assert!(numbers.windows(2).all(|w| w[0] < w[1]), "{numbers:?}");
        assert_eq!(numbers.len() as u64, rec.row_count());
        assert!(numbers.contains(&3_010));
        assert_restores(&reader, rec.state());
    }

    #[test]
    fn compaction_keeps_rows_and_the_restore() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let options = Options {
            raw_rows: 1_000,
            keyframe_rows: 100,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), dims(80, 24), clock.tick(), options).unwrap();
        for start in (1..=20_000).step_by(50) {
            output(&mut rec, clock.tick(), &lines(start..=start + 49)).unwrap();
        }
        let reader = Reader::open(store).unwrap();
        let oldest = reader.oldest().unwrap();
        assert!(oldest > 0);
        assert!(matches!(
            reader.events(0, 1),
            Err(Error::Compacted { oldest: o }) if o == oldest
        ));
        let numbers = row_numbers(&reader);
        assert_eq!(numbers, (1..=19_977).collect::<Vec<u64>>());
        assert_restores(&reader, rec.state());
        let (events, end) = reader.events(oldest, u64::MAX).unwrap();
        assert_eq!(end, rec.position());
        let raw = String::from_utf8(output_of(&events)).unwrap();
        assert!(raw.contains("\r\n19000\r\n"), "{}", &raw[..80]);
    }

    /// A recorder that printed rows 1 to 100, then ran `clear`; the row
    /// count at the clear.
    fn cleared(store: &MemStore, options: Options, clock: &mut Clock) -> (Recorder<MemStore>, u64) {
        let mut rec = Recorder::create(store.clone(), dims(80, 24), clock.tick(), options).unwrap();
        output(&mut rec, clock.tick(), &lines(1..=100)).unwrap();
        output(&mut rec, clock.tick(), b"\x1b[H\x1b[2J\x1b[3J").unwrap();
        let count = rec.row_count();
        (rec, count)
    }

    #[test]
    fn clear_erases_the_history() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let options = Options {
            keyframe_rows: 10,
            keyframe_micros: 0,
            segment_rows: 16,
            ..Options::default()
        };
        let (mut rec, cleared) = cleared(&store, options.clone(), &mut clock);
        let reader = Reader::open(store.clone()).unwrap();
        assert_eq!(rec.history_start(), cleared);
        assert_eq!(reader.history_start().unwrap(), cleared);
        assert!(reader.row_records(0..cleared).unwrap().is_empty());
        let live = rec.restore(&Target::FULL, 1_000).unwrap();
        let read = reader.restore(&Target::FULL, 1_000).unwrap();
        for restore in [&live, &read] {
            assert!(!String::from_utf8_lossy(&restore.bytes).contains("\r\n77\r\n"));
        }
        assert_eq!(live, read);

        output(&mut rec, clock.tick(), &lines(101..=200)).unwrap();
        assert_eq!(row_numbers(&reader), (101..=177).collect::<Vec<u64>>());
        for first in log::segments(&store, "rows").unwrap() {
            assert!(first >= cleared, "segment {first} before {cleared}");
        }
        assert_restores(&reader, rec.state());
        drop(rec);
        assert_eq!(
            Recorder::open(store.clone(), options)
                .unwrap()
                .history_start(),
            cleared
        );
    }

    #[test]
    fn the_raw_output_outlives_a_clear() {
        let store = MemStore::default();
        let options = Options {
            keyframe_rows: 10,
            keyframe_micros: 0,
            segment_rows: 16,
            ..Options::default()
        };
        let (_rec, cleared) = cleared(&store, options, &mut Clock::default());
        let reader = Reader::open(store).unwrap();
        let (events, _) = reader.events(0, u64::MAX).unwrap();
        assert!(
            String::from_utf8(output_of(&events))
                .unwrap()
                .contains("\r\n77\r\n")
        );
        assert!(reader.row_records(0..cleared).unwrap().is_empty());
    }

    #[test]
    fn clear_removes_the_images_only_the_erased_history_shows() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let options = Options {
            keyframe_micros: 0,
            segment_rows: 1,
            ..Options::default()
        };
        let mut rec = Recorder::create(store.clone(), dims(80, 24), clock.tick(), options).unwrap();
        let image = |v: u8| {
            let png = png(25, 45, &[v; 25 * 45 * 4]);
            format!(
                "\x1b_Ga=T,f=100;{}\x1b\\\r\n",
                crate::image::base64_encode(&png)
            )
        };
        output(&mut rec, clock.tick(), image(10).as_bytes()).unwrap();
        output(&mut rec, clock.tick(), &lines(1..=30)).unwrap();
        output(&mut rec, clock.tick(), image(200).as_bytes()).unwrap();
        let reader = Reader::open(store.clone()).unwrap();
        let first = reader.placements(0..1).unwrap()[0].placement.image;
        let second = reader.placements(1..2).unwrap()[0].placement.image;
        assert_ne!(first, second);
        output(&mut rec, clock.tick(), b"\x1b[3J").unwrap();
        assert_eq!(store.list("images").unwrap(), [format!("{second}.webp")]);
        let placements = reader.placements(0..2).unwrap();
        assert!(!placements.is_empty());
        assert!(placements.iter().all(|r| r.placement.image == second));

        output(&mut rec, clock.tick(), &lines(31..=60)).unwrap();
        let count = reader.row_count().unwrap();
        let rows = String::from_utf8(reader.rows(0..count, &Target::FULL).unwrap()).unwrap();
        assert!(rows.contains("\x1b_gmerkt;i;"), "{rows:?}");
        assert_restores(&reader, rec.state());
    }

    #[test]
    fn side_effects_are_logged_but_never_restored() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        let input = b"a\x1b]52;c;aGk=\x07b\x1b[6nc";
        let out = output(&mut rec, 2, input).unwrap();
        assert_eq!(
            out.signals,
            [Signal::ClipboardWrite {
                bytes: b"\x1b]52;c;aGk=\x07".to_vec()
            }]
        );
        assert_eq!(out.shared, b"abc");
        assert_eq!(out.reply, b"\x1b[1;3R");
        let reader = Reader::open(store).unwrap();
        assert_eq!(output_of(&reader.events(0, u64::MAX).unwrap().0), input);
        let restore = reader.restore(&Target::FULL, 0).unwrap().bytes;
        let has = |needle: &[u8]| restore.windows(needle.len()).any(|w| w == needle);
        assert!(!has(b"]52;") && !has(b"[6n"));
        assert!(has(b"abc"));
    }

    #[test]
    fn the_terminal_info_survives_reopen() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        output(&mut rec, 2, b"x").unwrap();
        let info = TerminalInfo {
            background: [1, 2, 3],
            ..TerminalInfo::default()
        };
        rec.set_terminal(3, info.clone()).unwrap();
        drop(rec);
        let mut rec = Recorder::open(store.clone(), Options::default()).unwrap();
        let out = output(&mut rec, 4, b"\x1b]11;?\x07").unwrap();
        assert_eq!(out.reply, b"\x1b]11;rgb:0101/0202/0303\x07");
        let reader = Reader::open(store).unwrap();
        let (events, _) = reader.events(0, u64::MAX).unwrap();
        assert!(events.contains(&Event::Terminal { at_micros: 3, info }));
    }

    #[test]
    fn a_huge_line_is_kept_whole() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        let mut input = b"\x1b]133;A;".to_vec();
        input.resize(20 << 20, b'A');
        input.extend_from_slice(b"\x1b\\");
        output(&mut rec, 2, &input).unwrap();
        let annotations = &rec.state().grid().lines[0].annotations;
        assert_eq!(annotations.len(), 1);
        assert_eq!(annotations[0].bytes.len(), input.len());
        let reader = Reader::open(store).unwrap();
        let (events, end) = reader.events(0, 1).unwrap();
        assert_eq!(end, input.len() as u64);
        assert!(matches!(&events[..], [Event::Output { bytes, .. }] if *bytes == input));
    }

    #[test]
    fn an_image_is_stored_once_as_webp() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        let rgba: Vec<u8> = (0..25 * 45 * 4).map(|i| (i * 13 % 251) as u8).collect();
        let data = crate::image::base64_encode(&png(25, 45, &rgba));
        let command = format!("\x1b_Ga=T,f=100;{data}\x1b\\");
        output(&mut rec, 2, command.as_bytes()).unwrap();
        output(&mut rec, 3, b"\r\n").unwrap();
        output(&mut rec, 4, command.as_bytes()).unwrap();

        let objects = store.list("images").unwrap();
        assert_eq!(objects.len(), 1);
        let webp = store
            .read_at(&format!("images/{}", objects[0]), 0, 12)
            .unwrap();
        assert_eq!((&webp[0..4], &webp[8..12]), (&b"RIFF"[..], &b"WEBP"[..]));

        let reader = Reader::open(store).unwrap();
        let records = reader.placements(0..10).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].placement.image, records[1].placement.image);
        let restore = reader.restore(&Target::FULL, 0).unwrap();
        let transfers = restore
            .bytes
            .windows(11)
            .filter(|w| w == b"\x1b_gmerkt;i;")
            .count();
        assert_eq!(transfers, 1);
        assert_restores(&reader, rec.state());
        let image = reader.image(&records[0].placement.image).unwrap();
        let pixels = crate::image::Pixels::from_webp(&image).unwrap();
        assert_eq!((pixels.width, pixels.height, pixels.rgba), (25, 45, rgba));
    }

    #[test]
    fn an_iterm2_jpeg_is_stored_as_webp() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        let rgb: Vec<u8> = (0..4 * 4 * 3).map(|i| (i * 20) as u8).collect();
        let jpeg = crate::testgen::jpeg(4, 4, &rgb);
        let data = crate::image::base64_encode(&jpeg);
        output(
            &mut rec,
            2,
            format!("\x1b]1337;File=inline=1:{data}\x07").as_bytes(),
        )
        .unwrap();
        let reader = Reader::open(store).unwrap();
        let hash = reader.placements(0..1).unwrap()[0].placement.image;
        let webp = reader.image(&hash).unwrap();
        assert_eq!(&webp[0..4], b"RIFF");
        let stored = crate::image::Pixels::from_webp(&webp).unwrap();
        assert_eq!(Some(stored), crate::image::from_encoded(&jpeg));
    }

    #[test]
    fn oversized_images_never_reach_the_store() {
        let store = MemStore::default();
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        let data = crate::image::base64_encode(&vec![0; 16385 * 4]);
        output(
            &mut rec,
            2,
            format!("\x1b_Ga=T,f=32,s=16385,v=1,i=9;{data}\x1b\\").as_bytes(),
        )
        .unwrap();
        output(&mut rec, 3, b"\x1bPq!16385~\x1b\\").unwrap();
        assert!(store.list("images").unwrap().is_empty());
    }

    /// Files by name; counts its reads.
    struct Files {
        files: Vec<(String, Vec<u8>)>,
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ImageSource for Files {
        fn read(
            &mut self,
            _: crate::image::Medium,
            name: &str,
            _: u64,
            _: Option<u64>,
        ) -> std::io::Result<Vec<u8>> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.files
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, bytes)| bytes.clone())
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        }
    }

    const PATH: &str = "/tmp/tty-graphics-protocol-a.png";

    /// A recorder reading `PATH` as a PNG, its bytes and its read counter.
    fn with_file(
        store: &MemStore,
    ) -> (
        Recorder<MemStore>,
        Vec<u8>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let mut rec = Recorder::create(store.clone(), dims(80, 24), 1, Options::default()).unwrap();
        let rgba: Vec<u8> = (0..25 * 45 * 4).map(|i| (i % 7 * 30) as u8).collect();
        let bytes = png(25, 45, &rgba);
        let reads = std::sync::Arc::default();
        rec.set_image_source(Box::new(Files {
            files: vec![(PATH.to_owned(), bytes.clone())],
            reads: std::sync::Arc::clone(&reads),
        }));
        (rec, bytes, reads)
    }

    fn file_command(path: &str, id: u32) -> Vec<u8> {
        let name = crate::image::base64_encode(path.as_bytes());
        format!("\x1b_Ga=T,t=f,f=100,i={id};{name}\x1b\\").into_bytes()
    }

    #[test]
    fn a_file_transfer_is_read_once_and_replayed_from_the_log() {
        let store = MemStore::default();
        let (mut rec, _, reads) = with_file(&store);
        let out = output(&mut rec, 2, &file_command(PATH, 7)).unwrap();
        assert_eq!(out.reply, b"\x1b_Gi=7;OK\x1b\\");
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
        let live = rec.state().clone();
        drop(rec);
        let reopened = Recorder::open(store.clone(), Options::default()).unwrap();
        assert_eq!(difference(&live, reopened.state()), None);
        assert_eq!(reopened.state().images.by_kitty_id, live.images.by_kitty_id);
        assert_restores(&Reader::open(store).unwrap(), &live);
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn events_report_resolutions() {
        let store = MemStore::default();
        let (mut rec, bytes, _) = with_file(&store);
        output(&mut rec, 2, &file_command(PATH, 1)).unwrap();
        output(&mut rec, 3, &file_command("/tmp/missing", 2)).unwrap();
        let reader = Reader::open(store).unwrap();
        let (events, _) = reader.events(0, u64::MAX).unwrap();
        let resolved: Vec<_> = events
            .into_iter()
            .filter(|e| matches!(e, Event::Resolved { .. }))
            .collect();
        assert_eq!(
            resolved,
            [
                Event::Resolved {
                    at_micros: 2,
                    data: Some(bytes)
                },
                Event::Resolved {
                    at_micros: 3,
                    data: None
                },
            ]
        );
    }

    /// A store whose writes fail once its budget is spent. The failing
    /// append writes half its bytes first, as a crash in the middle would.
    #[derive(Clone)]
    struct Flaky {
        inner: MemStore,
        budget: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Flaky {
        fn spend(&self) -> std::io::Result<()> {
            use std::sync::atomic::Ordering::Relaxed;
            self.budget
                .try_update(Relaxed, Relaxed, |b| b.checked_sub(1))
                .map(drop)
                .map_err(|_| std::io::Error::other("injected"))
        }
    }

    impl Store for Flaky {
        fn list(&self, dir: &str) -> std::io::Result<Vec<String>> {
            self.inner.list(dir)
        }

        fn size(&self, path: &str) -> std::io::Result<Option<u64>> {
            self.inner.size(path)
        }

        fn read_at(&self, path: &str, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
            self.inner.read_at(path, offset, len)
        }

        fn append(&self, path: &str, bytes: &[u8]) -> std::io::Result<()> {
            if let Err(e) = self.spend() {
                self.inner.append(path, &bytes[..bytes.len() / 2])?;
                return Err(e);
            }
            self.inner.append(path, bytes)
        }

        fn put(&self, path: &str, bytes: &[u8]) -> std::io::Result<()> {
            self.spend()?;
            self.inner.put(path, bytes)
        }

        fn truncate(&self, path: &str, len: u64) -> std::io::Result<()> {
            self.spend()?;
            self.inner.truncate(path, len)
        }

        fn remove(&self, path: &str) -> std::io::Result<()> {
            self.spend()?;
            self.inner.remove(path)
        }
    }

    #[test]
    fn any_failed_write_leaves_a_log_that_opens_and_replays() {
        let d = dims(40, 12);
        let input = stream(&mut Rng::new(5), 3_000, d, Vocab { kitty_ids: false });
        let options = Options {
            keyframe_rows: 10,
            keyframe_micros: 0,
            raw_rows: u64::MAX,
            segment_rows: 8,
            ..Options::default()
        };
        for k in 0.. {
            let inner = MemStore::default();
            let flaky = Flaky {
                inner: inner.clone(),
                budget: std::sync::Arc::new(k.into()),
            };
            let mut clock = Clock::default();
            match Recorder::create(flaky, d, clock.tick(), options.clone()) {
                Err(_) if inner.list("keys").unwrap().is_empty() => continue,
                Err(_) => {}
                Ok(mut rec) => {
                    let failed = input
                        .chunks(97)
                        .any(|chunk| output(&mut rec, clock.tick(), chunk).is_err());
                    if !failed {
                        break;
                    }
                    assert!(
                        matches!(output(&mut rec, clock.tick(), b"x"), Err(Error::Failed(_))),
                        "budget {k}"
                    );
                }
            }
            let reopened = Recorder::open(inner.clone(), options.clone())
                .unwrap_or_else(|e| panic!("budget {k}: {e}"));
            let reader = Reader::open(inner).unwrap();
            let mut replay = Term::new(d);
            let mut frozen = 0;
            for event in reader.events(0, u64::MAX).unwrap().0 {
                if let Event::Output { bytes, .. } = event {
                    replay.feed(
                        &bytes,
                        &mut NoImageSource,
                        &mut Output::default(),
                        &mut |e| frozen += matches!(e, Effect::Frozen { .. }) as u64,
                    );
                }
            }
            if let Some(diff) = difference(reopened.state(), replay.state()) {
                panic!("budget {k}: {diff}");
            }
            assert_eq!(reader.row_count().unwrap(), frozen, "budget {k}");
            reader.restore(&Target::FULL, 1_000).unwrap();
        }
    }

    #[test]
    fn a_store_error_names_its_call_and_keeps_its_cause() {
        let flaky = |budget: usize| Flaky {
            inner: MemStore::default(),
            budget: std::sync::Arc::new(budget.into()),
        };
        let Err(Error::Store(e)) = Recorder::create(flaky(0), dims(8, 2), 1, Options::default())
        else {
            panic!("create spends the store's first write");
        };
        assert_eq!(
            (e.op(), e.path(), e.io().to_string().as_str()),
            (StoreOp::Append, "out/00000000000000000000", "injected")
        );

        let mut rec = Recorder::create(flaky(2), dims(8, 2), 1, Options::default()).unwrap();
        assert!(matches!(output(&mut rec, 2, b"x"), Err(Error::Store(_))));
        let err = output(&mut rec, 3, b"y").unwrap_err();
        let Error::Failed(e) = &err else {
            panic!("a poisoned recorder answers Failed, not {err:?}");
        };
        assert_eq!(e.op(), StoreOp::Append);
        assert!(e.path().starts_with("out/"), "{}", e.path());
        let source = std::error::Error::source(&err).expect("Failed keeps the store error");
        assert!(
            source.to_string().starts_with("cannot append to out/"),
            "{source}"
        );
    }

    #[test]
    fn recorders_and_readers_cross_threads() {
        fn send<T: Send>() {}
        fn sync<T: Sync>() {}
        send::<Recorder<crate::store::MemStore>>();
        send::<Reader<crate::store::MemStore>>();
        sync::<Reader<crate::store::MemStore>>();
    }

    /// About 100 MB of numbered lines.
    fn throughput_input(coloured: bool) -> Vec<u8> {
        let mut input = Vec::with_capacity(110 << 20);
        let mut n = 0;
        while input.len() < 100 << 20 {
            crate::testgen::numbered_line(n, coloured, &mut input);
            n += 1;
        }
        input
    }

    fn report(name: &str, input: &[u8], start: std::time::Instant) {
        let secs = start.elapsed().as_secs_f64();
        let lines = input.iter().filter(|&&b| b == b'\n').count();
        eprintln!(
            "{name}: {:.1} MB/s, {:.0} lines/s",
            input.len() as f64 / secs / 1e6,
            lines as f64 / secs
        );
    }

    /// Records `input` in `chunk`-byte calls, timed as if it arrived at 125 MB/s.
    fn record_throughput<S: Store>(name: &str, store: S, input: &[u8], chunk: usize) {
        let mut rec = Recorder::create(store, dims(80, 24), 0, Options::default()).unwrap();
        let mut out = Output::default();
        let start = std::time::Instant::now();
        for (k, bytes) in input.chunks(chunk).enumerate() {
            rec.output((k * chunk) as u64 / 125, bytes, &mut out)
                .unwrap();
        }
        report(name, input, start);
    }

    /// `cargo test --release --lib throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn throughput() {
        let plain = throughput_input(false);
        let coloured = throughput_input(true);
        for (name, input) in [("(a) feed plain", &plain), ("(b) feed coloured", &coloured)] {
            let mut term = Term::new(dims(80, 24));
            let mut out = Output::default();
            let start = std::time::Instant::now();
            for chunk in input.chunks(64 << 10) {
                out.clear();
                term.feed(chunk, &mut NoImageSource, &mut out, &mut |_| {});
            }
            report(name, input, start);
        }
        let cases = [
            ("(c) output plain 64K", &plain, 64 << 10),
            ("(d) output plain 4K", &plain, 4 << 10),
            ("(e) output coloured 4K", &coloured, 4 << 10),
        ];
        for (name, input, chunk) in cases {
            record_throughput(name, MemStore::default(), input, chunk);
        }
    }
}
