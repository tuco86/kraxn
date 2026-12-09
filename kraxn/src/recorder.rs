//! Records a PTY byte stream into a store.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ops::Range;

use crate::cell::Placement;
use crate::encode::Target;
use crate::error::{Corruption, Error, Result, StoreContext, StoreError, StoreOp, corrupt};
use crate::history::{self, History, Writer};
use crate::image::{ImageHash, ImageSource, NoImageSource, Replay};
use crate::input::Input;
use crate::log::{
    self, ANNOTATION, END, FOCUS, KeyHead, Keyframe, LogId, OUTPUT, RESIZE, RESOLVED, RowEncoder,
    TERMINAL, decode_dims, decode_resolved, decode_terminal, encode_keyframe, read_key_head,
    read_keyframe, read_records, record, replay_path, resize_payload, resolved_payload,
};
use crate::meta::{self, LogAnnotations, Meta};
use crate::reader::{Restore, restore_term};
use crate::replica::{Cursor, records_since, rows_held};
use crate::store::Store;
use crate::term::{Dimensions, ENGINE_VERSION, Effect, Output, Status, Term, TerminalInfo};

/// When the recorder takes keyframes and how much raw output it keeps. New
/// fields may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Raw output is kept for the last `raw_rows` rows or the last
    /// `raw_bytes` bytes, whichever is less, from the keyframe before them
    /// on; it goes a keyframe at a time. `u64::MAX` lifts the bound.
    pub raw_rows: u64,
    /// The bound on raw output in bytes beside `raw_rows`: a full-screen
    /// program, whose output makes no rows, cannot grow it without end.
    pub raw_bytes: u64,
    /// A keyframe after this many new rows.
    pub keyframe_rows: u64,
    /// A keyframe after this many output bytes.
    pub keyframe_bytes: u64,
    /// Row- and byte-triggered keyframes are at least this far apart in
    /// `at_micros`; `checkpoint`, `resize` and `set_terminal` are not.
    pub keyframe_micros: u64,
    /// The history compresses its rows and placements in blocks of about
    /// this many bytes: larger blocks compress better, smaller ones read a
    /// page of rows faster.
    pub block_bytes: u64,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            raw_rows: 1_000,
            raw_bytes: 64 << 20,
            keyframe_rows: 500,
            keyframe_bytes: 4 << 20,
            keyframe_micros: 250_000,
            block_bytes: history::BLOCK_BYTES as u64,
        }
    }
}

pub(crate) fn check(dims: Dimensions) -> Result<Dimensions> {
    if !dims.is_valid() {
        return Err(Error::InvalidDimensions(dims));
    }
    Ok(dims)
}

enum Step {
    /// An image the engine reported, as WebP when the store lacks it.
    Image(ImageHash, Option<Vec<u8>>),
    Placement(Placement),
    /// A read of the image source, logged before the output record that
    /// holds the sequence that read it.
    Resolved(Option<Vec<u8>>),
    Key {
        /// Input index the keyframe was taken after.
        at: usize,
        meta: KeyHead,
        /// Where the keyframe lies in `Recorder::key_buf`.
        key: Range<usize>,
        /// Rows frozen before the keyframe.
        rows: usize,
    },
}

/// What the replay of a raw log produced, in its order.
enum Replayed {
    Image(ImageHash, Vec<u8>),
    Placement(u64, Placement),
    /// A row: its id, `at_micros`, the time output first wrote to its line,
    /// its position and where its body ends in the buffer of encoded rows.
    Row(u64, u64, u64, u64, usize),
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
    /// Keyframes still in the store, oldest first; the raw log of each follows it.
    keys: Vec<KeyHead>,
    pending: bool,
    /// The first row of the history: ED 3 erased the rows before it.
    history_start: u64,
    /// The first placement the history may still show.
    placement_start: u64,
    history: Writer,
    /// The images the store holds.
    images: HashSet<ImageHash>,
    source: Box<dyn ImageSource + Send>,
    /// The store error that left the engine ahead of the log.
    failed: Option<StoreError>,
    // Buffers reused from call to call.
    row_encoder: RowEncoder,
    /// The rows one call froze, encoded, and per row its output position,
    /// the time output first wrote to its line and where it ends in
    /// `row_buf`.
    row_buf: Vec<u8>,
    row_ends: Vec<(u64, u64, usize)>,
    record_buf: Vec<u8>,
    key_buf: Vec<u8>,
    plain_buf: Vec<u8>,
    zstd_buf: Vec<u8>,
    /// The replay file of the newest keyframe, which its raw log grows.
    replay_path: String,
    /// The `at_micros` of the last raw record in `replay_path`.
    out_at: Option<u64>,
    /// The annotations as they stand, and when the log ended.
    meta: Meta,
}

impl<S: Store> Recorder<S> {
    /// Starts log `log` in an empty store. `log` names it on every node
    /// that holds a copy: the host picks one it never used before.
    pub fn create(
        store: S,
        log: LogId,
        dims: Dimensions,
        at_micros: u64,
        options: Options,
    ) -> Result<Self> {
        let dims = check(dims)?;
        if !store.list("replay").at(StoreOp::List, "replay")?.is_empty() {
            return Err(Error::Exists);
        }
        // Without a keyframe nothing else counts: leftovers of an interrupted
        // create. The history files are written anew.
        for name in store.list("images").at(StoreOp::List, "images")? {
            let path = format!("images/{name}");
            store.remove(&path).at(StoreOp::Remove, &path)?;
        }
        let history = Writer::create(&store, log)?.sealing_at(options.block_bytes as usize);
        let term = Term::new(dims);
        let head = KeyHead {
            engine: ENGINE_VERSION,
            log,
            position: 0,
            at_micros,
            next_row: 0,
            history_start: 0,
            placement_start: 0,
        };
        let (mut key_buf, mut plain_buf, mut zstd_buf) = (Vec::new(), Vec::new(), Vec::new());
        encode_keyframe(
            &mut key_buf,
            &head,
            term.state(),
            &LogAnnotations::new(),
            &mut plain_buf,
            &mut zstd_buf,
        );
        let path = replay_path(0);
        store.put(&path, &key_buf).at(StoreOp::Put, &path)?;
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
            history,
            images: HashSet::new(),
            source: Box::new(NoImageSource),
            failed: None,
            row_encoder: RowEncoder::default(),
            row_buf: Vec::new(),
            row_ends: Vec::new(),
            record_buf: Vec::new(),
            key_buf,
            plain_buf,
            zstd_buf,
            replay_path: path,
            out_at: None,
            meta: Meta::default(),
        })
    }

    /// Continues a log: cuts torn tails, loads the newest keyframe and replays
    /// the raw output after it. A keyframe another engine version took is
    /// taken up when its state decodes, and a keyframe of this engine
    /// follows at the next chance; `Error::OtherEngine` when it does not.
    pub fn open(store: S, options: Options) -> Result<Self> {
        let positions = log::numbers(&store, "replay", "")?;
        let Some(&newest) = positions.last() else {
            return Err(Error::Missing);
        };
        let keys = positions
            .iter()
            .map(|&p| Ok(read_key_head(&store, p)?.0))
            .collect::<Result<Vec<_>>>()?;
        let engine = keys.last().expect("a keyframe per position").engine;
        let Keyframe {
            head: key,
            state,
            annotations,
            len: raw_at,
        } = match read_keyframe(&store, newest) {
            // Another engine's state: this one takes it up when it decodes.
            Err(Error::Corrupt { .. }) if engine != ENGINE_VERSION => {
                return Err(Error::OtherEngine { found: engine });
            }
            key => key?,
        };
        let mut meta = Meta {
            annotations,
            finished: None,
        };
        let path = replay_path(newest);
        let (records, complete) = read_records(&store, &path, raw_at)?;
        if store.size(&path).at(StoreOp::Size, &path)?.unwrap_or(0) > complete {
            store
                .truncate(&path, complete)
                .at(StoreOp::Truncate, &path)?;
        }
        let mut history = Writer::open(&store)?.sealing_at(options.block_bytes as usize);
        let key_placements = state.images.next_placement;
        let stored = history.stored();
        if stored.row < key.next_row
            || stored.placement < key_placements
            || keys.iter().any(|k| k.log != history.log())
        {
            return Err(corrupt(history::HISTORY, Corruption::Inconsistent));
        }
        let mut images = log::stored_images(&store)?;

        let mut term = Term::from_state(state);
        let mut position = newest;
        let mut next_row = key.next_row;
        let mut history_start = key.history_start;
        let mut placement_start = key.placement_start;
        let mut erased = false;
        let mut row_encoder = RowEncoder::default();
        let mut row_buf = Vec::new();
        let mut made = Vec::new();
        let mut scratch = Output::default();
        let mut replay = Replay::default();
        // Where each logged resolution not yet read starts in the raw log.
        let mut unread = VecDeque::new();
        let ats: Vec<(u64, u64)> = records.iter().map(|r| (r.start, r.at_micros)).collect();
        for rec in records {
            let base = position;
            let start = rec.start;
            let mut sink = |e: Effect<'_>| match e {
                Effect::Image(hash, webp) => made.push(Replayed::Image(hash, webp.to_vec())),
                Effect::Placement(p) => made.push(Replayed::Placement(rec.at_micros, p.clone())),
                Effect::Frozen { line, at } => {
                    row_encoder.encode(line, &mut row_buf);
                    made.push(Replayed::Row(
                        next_row,
                        rec.at_micros,
                        line.first_at.unwrap_or(rec.at_micros),
                        base + at as u64,
                        row_buf.len(),
                    ));
                    next_row += 1;
                }
                Effect::HistoryErased { placements_from } => {
                    history_start = next_row;
                    placement_start = placements_from;
                    erased = true;
                }
                _ => {}
            };
            match rec.kind {
                OUTPUT => {
                    term.set_now(rec.at_micros);
                    term.feed(&rec.payload, &mut replay, &mut scratch, &mut sink);
                    scratch.clear();
                    position += rec.payload.len() as u64;
                    unread.drain(..unread.len() - replay.0.len());
                }
                RESIZE => term.resize(check(decode_dims(&path, &rec.payload)?)?, &mut sink),
                TERMINAL => term.set_terminal(decode_terminal(&path, &rec.payload)?),
                RESOLVED => {
                    replay.0.push_back(decode_resolved(&path, &rec.payload)?);
                    unread.push_back(start);
                }
                FOCUS => {}
                // The end freezes the final screen, as `finish` did.
                END => {
                    term.finish(&mut sink);
                    meta.apply(END, rec.at_micros, &rec.payload, &path)?;
                }
                ANNOTATION => {
                    meta.apply(ANNOTATION, rec.at_micros, &rec.payload, &path)?;
                }
                kind if log::raw_optional(kind) => {}
                kind => return Err(corrupt(&path, Corruption::UnknownKind { kind })),
            }
        }
        // Resolutions whose output the torn tail lost would answer later reads.
        let mut out_at = ats.last().map(|&(_, at)| at);
        if let Some(&cut) = unread.front() {
            store.truncate(&path, cut).at(StoreOp::Truncate, &path)?;
            out_at = ats
                .iter()
                .rev()
                .find(|&&(start, _)| start < cut)
                .map(|&(_, at)| at);
        }
        // Records of output the raw log lost with its torn tail go too.
        let next_placement = term.state().images.next_placement;
        let mut dropped = HashSet::new();
        let truncated = stored.row > next_row || stored.placement > next_placement;
        if truncated {
            dropped.extend(history.truncate(&store, next_row, next_placement)?);
        }
        let stored = history.stored();
        if stored.row < key.next_row || stored.placement < key_placements {
            return Err(corrupt(history::HISTORY, Corruption::Inconsistent));
        }
        // What the history lacks of the replay follows it, images first.
        let mut refs = HashSet::new();
        for m in &made {
            if let Replayed::Image(hash, webp) = m
                && (dropped.contains(hash) || !images.contains(hash))
            {
                log::store_image(&store, &mut images, hash, webp)?;
                refs.insert(*hash);
            }
        }
        let mut from = 0;
        for m in &made {
            match m {
                Replayed::Image(hash, _) => {
                    if refs.remove(hash) {
                        history.stage_image(hash);
                    }
                }
                Replayed::Placement(at, p) => {
                    if p.id >= stored.placement {
                        history.stage_placement(*at, p);
                    }
                }
                &Replayed::Row(id, at, first_at, position, end) => {
                    if id >= stored.row {
                        history.stage_row(at, first_at, position, |out| {
                            out.extend_from_slice(&row_buf[from..end])
                        });
                    }
                    from = end;
                }
            }
        }
        let next = history.next();
        if (next.row, next.placement) != (next_row, next_placement) {
            return Err(corrupt(history::HISTORY, Corruption::Inconsistent));
        }
        history.flush(&store)?;
        let at_micros = out_at.unwrap_or(key.at_micros);
        let mut recorder = Recorder {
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
            history,
            images,
            source: Box::new(NoImageSource),
            failed: None,
            row_encoder,
            row_buf: Vec::new(),
            row_ends: Vec::new(),
            record_buf: Vec::new(),
            key_buf: Vec::new(),
            plain_buf: Vec::new(),
            zstd_buf: Vec::new(),
            replay_path: path,
            out_at,
            meta,
        };
        // Replicas may hold history records the truncation dropped, which
        // the log now writes anew: a new generation makes them start over.
        if truncated {
            let origin = recorder.history.origin();
            let images = recorder.kept_images(origin.placement)?;
            recorder
                .history
                .rewrite(&recorder.store, origin.row, origin.placement, &images)?;
        }
        // Raw output a crash lost may have reached replicas: new output goes
        // to a new raw log, so theirs cannot seem to continue in the old one.
        if recorder.meta.finished.is_none() {
            recorder.checkpoint_inner(at_micros)?;
        }
        Ok(recorder)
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
        let mut steps = Vec::new();
        let Recorder {
            term,
            source,
            row_encoder,
            row_buf,
            row_ends,
            key_buf,
            plain_buf,
            zstd_buf,
            options,
            keys,
            images,
            meta: log_meta,
            ..
        } = self;
        let mut last = *keys.last().expect("a log has a keyframe");
        key_buf.clear();
        row_buf.clear();
        row_ends.clear();
        term.set_now(at_micros);
        term.feed(bytes, &mut **source, out, &mut |e| match e {
            Effect::Image(hash, webp) => {
                let webp = (!images.contains(&hash)).then(|| webp.to_vec());
                steps.push(Step::Image(hash, webp));
            }
            Effect::Placement(p) => steps.push(Step::Placement(p.clone())),
            Effect::Resolved(data) => steps.push(Step::Resolved(data)),
            Effect::Frozen { line, at } => {
                row_encoder.encode(line, row_buf);
                let first_at = line.first_at.unwrap_or(at_micros);
                row_ends.push((base + at as u64, first_at, row_buf.len()));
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
                        log: last.log,
                        position,
                        at_micros,
                        next_row,
                        history_start,
                        placement_start,
                    };
                    let start = key_buf.len();
                    encode_keyframe(
                        key_buf,
                        &meta,
                        state,
                        &log_meta.annotations,
                        plain_buf,
                        zstd_buf,
                    );
                    steps.push(Step::Key {
                        at,
                        meta,
                        key: start..key_buf.len(),
                        rows: row_ends.len(),
                    });
                    last = meta;
                    pending = false;
                }
            }
            Effect::HistoryErased { placements_from } => {
                history_start = next_row;
                placement_start = placements_from;
                // The keyframe at the next ground carries the boundary.
                pending = true;
            }
        });
        self.pending = pending;
        self.history_start = history_start;
        self.placement_start = placement_start;
        let key_buf = std::mem::take(&mut self.key_buf);
        let written = self.write_steps(at_micros, bytes, steps, &key_buf);
        self.key_buf = key_buf;
        written?;
        self.position = base + bytes.len() as u64;
        self.next_row = next_row;
        Ok(())
    }

    /// Writes what one output call produced. Images, their references,
    /// placements and resolutions go first, then the raw log, so that what
    /// the store holds can always be replayed; rows and keyframes follow.
    fn write_steps(
        &mut self,
        at_micros: u64,
        bytes: &[u8],
        steps: Vec<Step>,
        key_buf: &[u8],
    ) -> Result<()> {
        let mut logged = 0;
        let mut written = 0;
        let mut new = Vec::new();
        let mut placements = Vec::new();
        let mut resolved = Vec::new();
        for step in steps {
            match step {
                Step::Image(hash, webp) => new.push((hash, webp)),
                Step::Placement(p) => placements.push(p),
                Step::Resolved(data) => resolved.push(data),
                Step::Key {
                    at,
                    meta,
                    key,
                    rows,
                } => {
                    self.write_placements(at_micros, &mut new, &mut placements)?;
                    for data in resolved.drain(..) {
                        self.append_raw(RESOLVED, at_micros, &resolved_payload(data.as_deref()))?;
                    }
                    self.append_raw(OUTPUT, at_micros, &bytes[logged..at])?;
                    logged = at;
                    self.write_rows(at_micros, written..rows)?;
                    written = rows;
                    self.write_keyframe(meta, &key_buf[key])?;
                }
            }
        }
        self.write_placements(at_micros, &mut new, &mut placements)?;
        for data in resolved {
            self.append_raw(RESOLVED, at_micros, &resolved_payload(data.as_deref()))?;
        }
        self.append_raw(OUTPUT, at_micros, &bytes[logged..])?;
        self.write_rows(at_micros, written..self.row_ends.len())
    }

    /// Stores the images the store lacks, then writes references to all of
    /// them and the placements to the history.
    fn write_placements(
        &mut self,
        at_micros: u64,
        new: &mut Vec<(ImageHash, Option<Vec<u8>>)>,
        placements: &mut Vec<Placement>,
    ) -> Result<()> {
        for (hash, webp) in new.iter() {
            if let Some(webp) = webp {
                log::store_image(&self.store, &mut self.images, hash, webp)?;
            }
            self.history.stage_image(hash);
        }
        for p in placements.iter() {
            self.history.stage_placement(at_micros, p);
        }
        new.clear();
        placements.clear();
        self.history.flush(&self.store)
    }

    /// Writes the rows `range` of `row_ends` to the history.
    fn write_rows(&mut self, at_micros: u64, range: Range<usize>) -> Result<()> {
        let mut from = match range.start {
            0 => 0,
            k => self.row_ends[k - 1].2,
        };
        for &(position, first_at, end) in &self.row_ends[range] {
            self.history
                .stage_row(at_micros, first_at, position, |out| {
                    out.extend_from_slice(&self.row_buf[from..end])
                });
            from = end;
        }
        self.history.flush(&self.store)
    }

    /// Records a new window size and applies it; lines pushed off the top freeze.
    pub fn resize(&mut self, at_micros: u64, dims: Dimensions) -> Result<()> {
        self.guarded(|r| r.resize_inner(at_micros, dims))
    }

    fn resize_inner(&mut self, at_micros: u64, dims: Dimensions) -> Result<()> {
        let dims = check(dims)?;
        self.append_raw(RESIZE, at_micros, &resize_payload(dims))?;
        self.write_frozen(at_micros, |term, sink| term.resize(dims, sink))?;
        self.checkpoint_inner(at_micros)
    }

    /// Writes the rows `apply` freezes outside an output call, all at the
    /// current output position.
    fn write_frozen(
        &mut self,
        at_micros: u64,
        apply: impl FnOnce(&mut Term, &mut dyn FnMut(Effect<'_>)),
    ) -> Result<()> {
        let (position, mut next_row) = (self.position, self.next_row);
        let Recorder {
            term,
            row_encoder,
            row_buf,
            row_ends,
            ..
        } = self;
        row_buf.clear();
        row_ends.clear();
        apply(term, &mut |e| {
            if let Effect::Frozen { line, .. } = e {
                row_encoder.encode(line, row_buf);
                let first_at = line.first_at.unwrap_or(at_micros);
                row_ends.push((position, first_at, row_buf.len()));
                next_row += 1;
            }
        });
        self.write_rows(at_micros, 0..self.row_ends.len())?;
        self.next_row = next_row;
        Ok(())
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
        self.append_raw(TERMINAL, at_micros, &payload)?;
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
        self.guarded(|r| r.append_raw(FOCUS, at_micros, &[focused as u8]))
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
                log: last.log,
                position: self.position,
                at_micros,
                next_row: self.next_row,
                history_start: self.history_start,
                placement_start: self.placement_start,
            };
            let mut key = std::mem::take(&mut self.key_buf);
            key.clear();
            encode_keyframe(
                &mut key,
                &meta,
                self.term.state(),
                &self.meta.annotations,
                &mut self.plain_buf,
                &mut self.zstd_buf,
            );
            let written = self.write_keyframe(meta, &key);
            self.key_buf = key;
            written?;
            self.pending = false;
        }
        Ok(())
    }

    /// Sets annotation `key` of the log to `value`, or removes it for an
    /// empty value; nothing is recorded when that changes nothing.
    /// Annotations describe the log on every node that holds it (the
    /// command, its directory, the host, an exit status) and are not
    /// terminal state: a restore never sends them. `Error::InvalidAnnotation`
    /// past the limits.
    pub fn annotate(&mut self, at_micros: u64, key: &str, value: &str) -> Result<()> {
        self.guarded(|r| {
            if !r.meta.changes(key, value)? {
                return Ok(());
            }
            r.append_raw(ANNOTATION, at_micros, &meta::encode(key, value))?;
            r.meta.set(at_micros, key, value);
            Ok(())
        })
    }

    /// Ends the log: a keyframe unless the screen is in an unfinished
    /// sequence; the primary screen's lines from the top down to the last
    /// non-blank line or the cursor line, whichever is lower, frozen into
    /// the history as if they scrolled off (the alternate screen never
    /// freezes); the history's open block sealed; and an end record, all
    /// durable once it returns. Every later call that records answers
    /// `Error::Finished`, also after `open`.
    pub fn finish(&mut self, at_micros: u64) -> Result<()> {
        self.guarded(|r| {
            r.checkpoint_inner(at_micros)?;
            // The rows come before the end record, so a copy that holds the
            // end holds them.
            r.write_frozen(at_micros, |term, sink| term.finish(sink))?;
            r.history.seal_tail(&r.store)?;
            r.append_raw(END, at_micros, &[])?;
            r.store.sync().at(StoreOp::Sync, "")?;
            r.meta.finished = Some(at_micros);
            Ok(())
        })
    }

    /// The log's annotations.
    pub fn annotations(&self) -> &LogAnnotations {
        &self.meta.annotations
    }

    /// The `at_micros` of `finish`, once the log ended.
    pub fn finished(&self) -> Option<u64> {
        self.meta.finished
    }

    /// Runs a mutator unless an earlier store error poisoned the recorder or
    /// the log ended; a store error poisons it.
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if let Some(e) = &self.failed {
            return Err(Error::Failed(e.clone()));
        }
        if self.meta.finished.is_some() {
            return Err(Error::Finished);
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
            self.history.log(),
            &self.term,
            self.position,
            self.history_start..self.next_row,
            target,
            history_rows,
        )
    }

    /// The log this recorder writes.
    pub fn log(&self) -> LogId {
        self.history.log()
    }

    /// The program's titles, working directory and user variables, as the
    /// screen holds them.
    pub fn status(&self) -> Status {
        self.term.state().status()
    }

    /// The rows a replica at `cursor` holds in sealed history blocks:
    /// `release` before them drops nothing that replica lacks. Without the
    /// current history it holds none, and the answer is the first row this
    /// store holds.
    pub fn rows_held(&self, cursor: &Cursor) -> Result<u64> {
        rows_held(&self.store, cursor)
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

    /// The first row of the history the store holds: ED 3 (as `clear`
    /// sends) erased the rows before it, or `release` dropped them.
    pub fn history_start(&self) -> u64 {
        self.history_start.max(self.history.origin().row)
    }

    /// Drops the sealed history blocks wholly before row `before_row` from
    /// this store, for example once a replica holds them; never a block
    /// with a placement a later row shows, nor the open block. Images only
    /// the dropped blocks showed go too. Raw output and keyframes keep
    /// following `raw_rows`. A release is local: no record tells other
    /// copies, offsets stay what they were, and replicas whose cursors lie
    /// past the dropped blocks go on following; one before them gets
    /// `Error::Released`. Allowed after `finish`. Returns the first row the
    /// history holds.
    pub fn release(&mut self, before_row: u64) -> Result<u64> {
        if let Some(e) = &self.failed {
            return Err(Error::Failed(e.clone()));
        }
        let result = self.release_inner(before_row);
        if let Err(Error::Store(e)) = &result {
            self.failed = Some(e.clone());
        }
        result
    }

    fn release_inner(&mut self, before_row: u64) -> Result<u64> {
        let state = self.term.state();
        let screen = state.marked().first().copied().unwrap_or(u64::MAX);
        if let Some(r) = self.history.release(&self.store, before_row, screen)? {
            let state = self.term.state();
            let removed = log::remove_released_images(&self.store, &mut self.images, &r, state)?;
            // A transfer of one of them stores it again.
            self.term.forget_images(&removed);
        }
        Ok(self.history_start())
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

    fn append_raw(&mut self, kind: u8, at_micros: u64, payload: &[u8]) -> Result<()> {
        if kind == OUTPUT && payload.is_empty() {
            return Ok(());
        }
        self.record_buf.clear();
        record(kind, at_micros, self.out_at, payload, &mut self.record_buf);
        self.store
            .append(&self.replay_path, &self.record_buf)
            .at(StoreOp::Append, &self.replay_path)?;
        self.out_at = Some(at_micros);
        Ok(())
    }

    /// Writes a keyframe, which its raw log follows, and compacts.
    fn write_keyframe(&mut self, meta: KeyHead, bytes: &[u8]) -> Result<()> {
        // The keyframe counts rows and output the appends before it hold.
        self.store.sync().at(StoreOp::Sync, "")?;
        let path = replay_path(meta.position);
        self.store.put(&path, bytes).at(StoreOp::Put, &path)?;
        self.replay_path = path;
        self.out_at = None;
        self.keys.push(meta);
        self.compact()
    }

    /// Drops the keyframes and their raw logs before the newest keyframe
    /// that is at least `raw_rows` rows or `raw_bytes` bytes of output old,
    /// and the rows and placements before the newest keyframe's history
    /// boundary with the images only they show. Raw output before the
    /// boundary stays as long as `raw_rows` and `raw_bytes` keep it:
    /// replicas follow the log by it. The bounds come from the newest
    /// keyframe, which is durable.
    fn compact(&mut self) -> Result<()> {
        let newest = *self.keys.last().expect("a log has a keyframe");
        let (raw_rows, raw_bytes) = (self.options.raw_rows, self.options.raw_bytes);
        let keep = self
            .keys
            .iter()
            .rposition(|k| {
                newest.next_row.saturating_sub(k.next_row) >= raw_rows
                    || newest.position.saturating_sub(k.position) >= raw_bytes
            })
            .unwrap_or(0);
        for old in self.keys.drain(..keep) {
            let path = replay_path(old.position);
            self.store.remove(&path).at(StoreOp::Remove, &path)?;
        }
        let origin = self.history.origin();
        if origin.row < newest.history_start || origin.placement < newest.placement_start {
            let images = self.kept_images(newest.placement_start)?;
            self.history.rewrite(
                &self.store,
                newest.history_start,
                newest.placement_start,
                &images,
            )?;
            self.term.retain_images(&images);
            log::remove_images(&self.store, &mut self.images, &images)?;
        }
        Ok(())
    }

    /// The images a placement from `placement_start` on or a program image
    /// id refers to. The engine reports another image again when a transfer
    /// brings it back, and it is stored anew.
    fn kept_images(&self, placement_start: u64) -> Result<BTreeSet<ImageHash>> {
        let store = &self.store;
        let history = History::load(store)?;
        let stored = history.placements(store, placement_start..history.placement_count())?;
        let images = &self.term.state().images;
        Ok(stored
            .iter()
            .map(|r| r.placement.image)
            .chain(
                images
                    .placed
                    .range(placement_start..)
                    .map(|(_, p)| p.public.image),
            )
            .chain(images.by_kitty_id.values().map(|k| k.hash))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::tests::difference;
    use crate::reader::{Event, Reader};
    use crate::replica::Replica;
    use crate::store::MemStore;
    use crate::term::tests::dims;
    use crate::term::{Signal, State};
    use crate::testgen::{Rng, Vocab, png, stream};

    const LOG: LogId = LogId([7; 16]);

    /// One output call into a fresh `Output`.
    fn output<S: Store>(rec: &mut Recorder<S>, at: u64, bytes: &[u8]) -> Result<Output> {
        let mut out = Output::default();
        rec.output(at, bytes, &mut out).map(|()| out)
    }

    #[test]
    fn output_replaces_what_the_buffer_held() {
        let mut rec = Recorder::create(
            MemStore::default(),
            LOG,
            dims(80, 24),
            1,
            Options::default(),
        )
        .unwrap();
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 0, Options::default()).unwrap();
        for n in 1..=1000 {
            output(&mut rec, n, b"x").unwrap();
        }
        let size = store.size(&replay_path(0)).unwrap().unwrap();
        let (_, raw_at) = read_key_head(&store, 0).unwrap();
        let raw = size - raw_at;
        assert!(raw <= 3 * 1000 + 16, "{raw} bytes");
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
        let mut rec = Recorder::create(store.clone(), LOG, dims(80, 24), 0, options).unwrap();
        let keys = || store.list("replay").unwrap().len();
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

        fn sync(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn steady_recording_does_not_allocate() {
        let mut input = Vec::new();
        for n in 0..2_000 {
            crate::testgen::numbered_line(n, true, &mut input);
        }
        let mut rec = Recorder::create(Discard, LOG, dims(80, 24), 0, Options::default()).unwrap();
        let mut out = Output::default();
        // One timestamp throughout: no keyframe after the first.
        let mut pass = || {
            for chunk in input.chunks(4 << 10) {
                rec.output(1, chunk, &mut out).unwrap();
            }
        };
        // Until every buffer, the compressor's included, has seen the
        // largest block a pass seals.
        for _ in 0..3 {
            pass();
        }
        let ((), n) = crate::testalloc::allocations(|| {
            pass();
            pass();
        });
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), clock.tick(), options).unwrap();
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
            block_bytes: 4_096,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), clock.tick(), options).unwrap();
        for start in (1..=60_000).step_by(1_000) {
            output(&mut rec, clock.tick(), &lines(start..=start + 999)).unwrap();
        }
        let reader = Reader::open(store.clone()).unwrap();
        assert_eq!(rec.row_count(), 59_977);
        assert_eq!(reader.row_count().unwrap(), 59_977);
        assert!(History::load(&store).unwrap().entries.len() > 10);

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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 0, Options::default()).unwrap();
        let mut input = b"plain\r\n\x1b[31mred\x1b[0m plain\r\n".to_vec();
        input.extend(lines(1..=30));
        output(&mut rec, 1, &input).unwrap();
        let reader = Reader::open(store).unwrap();
        assert_eq!(
            String::from_utf8(reader.rows(0..2, &Target::FULL).unwrap()).unwrap(),
            "\x1b[0mplain\r\n\x1b[0;38;5;1mred\x1b[0m plain\r\n"
        );
    }

    /// The bytes of the history files.
    fn history_size(store: &MemStore) -> u64 {
        [history::HISTORY, history::INDEX, history::TAIL]
            .iter()
            .map(|path| store.size(path).unwrap().unwrap())
            .sum()
    }

    #[test]
    fn plain_rows_cost_little() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        // Blocks small enough that the open one, uncompressed, is no more
        // than a part of the history.
        let options = Options {
            block_bytes: 4_096,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), clock.tick(), options).unwrap();
        for chunk in lines(1..=10_000).chunks(4_096) {
            output(&mut rec, clock.tick(), chunk).unwrap();
        }
        let size = history_size(&store);
        assert!(
            size <= 3 * rec.row_count(),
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
            block_bytes: 1_024,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec = Recorder::create(
            store.clone(),
            LOG,
            dims(80, 24),
            clock.tick(),
            options.clone(),
        )
        .unwrap();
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
        store.remove(history::INDEX).unwrap();
        assert_eq!(read(&reader), before, "readers complete the index");
        let _rec = Recorder::open(store.clone(), options).unwrap();
        assert!(store.size(history::INDEX).unwrap().unwrap() > 8 * 32);
        assert_eq!(read(&reader), before);
    }

    #[test]
    fn reopen_after_a_torn_tail() {
        let store = MemStore::default();
        let mut clock = Clock::default();
        let mut rec = Recorder::create(
            store.clone(),
            LOG,
            dims(80, 24),
            clock.tick(),
            no_interval(),
        )
        .unwrap();
        for start in (1..=3_000).step_by(7) {
            output(&mut rec, clock.tick(), &lines(start..=start + 6)).unwrap();
        }
        drop(rec);
        let replay = replay_path(*log::numbers(&store, "replay", "").unwrap().last().unwrap());
        store
            .truncate(&replay, store.size(&replay).unwrap().unwrap() - 5)
            .unwrap();
        let tail = history::TAIL;
        store
            .truncate(tail, store.size(tail).unwrap().unwrap() - 3)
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), clock.tick(), options).unwrap();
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

    /// The bytes of the replay files: keyframes and their raw logs.
    fn replay_size(store: &MemStore) -> u64 {
        store
            .list("replay")
            .unwrap()
            .iter()
            .map(|name| store.size(&format!("replay/{name}")).unwrap().unwrap())
            .sum()
    }

    #[test]
    fn raw_output_without_rows_is_bounded_by_bytes() {
        let store = MemStore::default();
        let options = Options {
            raw_bytes: 8 << 20,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 0, options.clone()).unwrap();
        // A full-screen program redraws 100 MiB and makes no row.
        let mut frames = Vec::new();
        while frames.len() < 64 << 10 {
            frames.extend_from_slice(b"\x1b[H");
            for y in 0..24 {
                let line = format!("{:079}", frames.len() * y);
                frames.extend_from_slice(line.as_bytes());
                if y < 23 {
                    frames.extend_from_slice(b"\r\n");
                }
            }
        }
        output(&mut rec, 1, b"\x1b[?1049h").unwrap();
        let (mut at, mut most) = (1, 0);
        while rec.position() < 100 << 20 {
            at += 1;
            output(&mut rec, at, &frames).unwrap();
            most = most.max(replay_size(&store));
        }
        assert_eq!(rec.row_count(), 0);
        // Raw output goes a keyframe at a time: right after a keyframe it
        // reaches back at most a keyframe interval past `raw_bytes`, and it
        // grows by up to another interval until the next one. Keyframe
        // states and record heads take a few KiB more.
        let slack = 64 << 10;
        let (raw, interval) = (options.raw_bytes, options.keyframe_bytes);
        assert!(most <= raw + 2 * interval + slack, "{most} bytes");
        rec.checkpoint(at + 1).unwrap();
        let reader = Reader::open(store.clone()).unwrap();
        let kept = rec.position() - reader.oldest().unwrap();
        assert!(
            raw <= kept && kept <= raw + interval + slack,
            "{kept} bytes"
        );
        assert!(replay_size(&store) <= raw + interval + slack);
        assert_restores(&reader, rec.state());
    }

    /// A recorder that printed rows 1 to 100, then ran `clear`; the row
    /// count at the clear.
    fn cleared(store: &MemStore, options: Options, clock: &mut Clock) -> (Recorder<MemStore>, u64) {
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), clock.tick(), options).unwrap();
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
            block_bytes: 64,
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
        let history = History::load(&store).unwrap();
        assert_eq!(
            history.origin.row, cleared,
            "the history starts at the clear"
        );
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
            block_bytes: 64,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), clock.tick(), options).unwrap();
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
        assert!(rows.contains("\x1b_kraxn;i;"), "{rows:?}");
        assert_restores(&reader, rec.state());
    }

    #[test]
    fn side_effects_are_logged_but_never_restored() {
        let store = MemStore::default();
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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
    fn a_log_of_another_engine_is_taken_up_when_its_state_decodes() {
        let other = |garble: bool| {
            let store = MemStore::default();
            let mut rec =
                Recorder::create(store.clone(), LOG, dims(20, 5), 1, Options::default()).unwrap();
            output(&mut rec, 2, &lines(1..=10)).unwrap();
            let path = replay_path(0);
            let mut bytes = store.read_at(&path, 0, u64::MAX).unwrap();
            log::mark_other_engine(&mut bytes, garble);
            store.put(&path, &bytes).unwrap();
            store
        };
        let found = ENGINE_VERSION + 1;

        let store = other(true);
        let reader = Reader::open(store.clone()).unwrap();
        assert!(matches!(
            reader.restore(&Target::FULL, 10),
            Err(Error::OtherEngine { found: f }) if f == found
        ));
        assert_eq!(
            row_numbers(&reader),
            (1..=6).collect::<Vec<u64>>(),
            "pages need no engine"
        );
        assert!(matches!(
            Recorder::open(store, Options::default()),
            Err(Error::OtherEngine { found: f }) if f == found
        ));

        let store = other(false);
        let mut rec = Recorder::open(store.clone(), Options::default()).unwrap();
        output(&mut rec, 3, b"after\r\n").unwrap();
        let reader = Reader::open(store).unwrap();
        assert_eq!(
            reader.restore(&Target::FULL, 10).unwrap(),
            rec.restore(&Target::FULL, 10).unwrap(),
            "a keyframe of this engine followed"
        );
    }

    #[test]
    fn a_finished_log_releases_its_whole_history() {
        let store = MemStore::default();
        let options = Options {
            block_bytes: 256,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(20, 5), 1, options.clone()).unwrap();
        for start in (1..=200).step_by(10) {
            output(&mut rec, 2, &lines(start..=start + 9)).unwrap();
        }
        assert_eq!(rec.release(0).unwrap(), 0, "nothing before row 0");
        rec.finish(3).unwrap();
        let rows = rec.row_count();
        assert_eq!(rec.release(rows).unwrap(), rows, "finish sealed every row");
        let reader = Reader::open(store.clone()).unwrap();
        assert_eq!(reader.history_start().unwrap(), rows);
        assert!(reader.row_records(0..rows).unwrap().is_empty());
        assert_eq!(
            reader.restore(&Target::FULL, 100).unwrap(),
            rec.restore(&Target::FULL, 100).unwrap()
        );
        let reopened = Recorder::open(store, options).unwrap();
        assert_eq!(reopened.history_start(), rows);
        assert_eq!(reopened.row_count(), rows);
    }

    #[test]
    fn annotations_outlive_compaction_and_the_end_is_final() {
        let store = MemStore::default();
        let options = Options {
            raw_rows: 10,
            keyframe_rows: 5,
            keyframe_micros: 0,
            ..Options::default()
        };
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(20, 5), 1, options.clone()).unwrap();
        rec.annotate(2, "command", "seq 1 200").unwrap();
        rec.annotate(3, "host", "atik").unwrap();
        for start in (1..=200).step_by(5) {
            output(&mut rec, 4, &lines(start..=start + 4)).unwrap();
        }
        rec.annotate(5, "host", "").unwrap();
        rec.annotate(6, "exit", "0").unwrap();
        assert!(matches!(
            rec.annotate(6, "", "x"),
            Err(Error::InvalidAnnotation)
        ));

        let reader = Reader::open(store.clone()).unwrap();
        assert!(
            reader.oldest().unwrap() > 0,
            "compaction took the first annotations' records"
        );
        let mut expected = Meta::default();
        expected.set(2, "command", "seq 1 200");
        expected.set(6, "exit", "0");
        assert_eq!(rec.annotations(), &expected.annotations);
        assert_eq!(reader.annotations().unwrap(), expected.annotations);
        assert_eq!(reader.finished().unwrap(), None);

        rec.finish(7).unwrap();
        assert!(matches!(output(&mut rec, 8, b"x"), Err(Error::Finished)));
        assert!(matches!(rec.annotate(8, "k", "v"), Err(Error::Finished)));
        assert!(matches!(rec.finish(8), Err(Error::Finished)));
        assert!(
            History::load(&store).unwrap().tail_records().is_empty(),
            "the open block was sealed"
        );
        assert_eq!(reader.finished().unwrap(), Some(7));
        let (events, _) = reader.events(reader.oldest().unwrap(), u64::MAX).unwrap();
        assert_eq!(events.last(), Some(&Event::End { at_micros: 7 }));
        assert!(events.contains(&Event::Annotation {
            at_micros: 5,
            key: "host".into(),
            value: String::new(),
        }));

        let mut reopened = Recorder::open(store, options).unwrap();
        assert_eq!(reopened.finished(), Some(7));
        assert_eq!(reopened.annotations(), &expected.annotations);
        assert!(matches!(
            reopened.resize(9, dims(30, 5)),
            Err(Error::Finished)
        ));
    }

    /// Applies what `rec` sends until `replica` lacks nothing.
    fn follow(rec: &Recorder<MemStore>, replica: &mut Replica<MemStore>) {
        loop {
            let (records, _) = rec.records_since(&replica.cursor(), 1 << 20).unwrap();
            if records.is_empty() {
                return;
            }
            replica.apply(&records, &mut Output::default()).unwrap();
        }
    }

    #[test]
    fn the_end_freezes_the_final_screen_into_the_history() {
        let store = MemStore::default();
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(20, 10), 1, Options::default()).unwrap();
        let mut replica = Replica::open(MemStore::default()).unwrap();
        output(&mut rec, 2, b"a\r\nb\r\nc").unwrap();
        follow(&rec, &mut replica);
        let rows = rec.row_count();
        rec.finish(3).unwrap();
        follow(&rec, &mut replica);
        assert_eq!(rec.row_count(), rows + 3);
        let reader = Reader::open(store.clone()).unwrap();
        let texts: Vec<String> = reader
            .row_records(rows..rows + 3)
            .unwrap()
            .iter()
            .map(|r| r.row.text())
            .collect();
        assert_eq!(texts, ["a", "b", "c"]);

        // Every copy replays the end record into the same screen and rows.
        let restore = rec.restore(&Target::FULL, 10).unwrap();
        assert_eq!(reader.row_count().unwrap(), rec.row_count());
        assert_eq!(reader.restore(&Target::FULL, 10).unwrap(), restore);
        assert_eq!(replica.row_count(), rec.row_count());
        assert_eq!(replica.restore(&Target::FULL, 10).unwrap(), restore);
        let reopened = Recorder::open(store, Options::default()).unwrap();
        assert_eq!(reopened.row_count(), rec.row_count());
        assert_eq!(reopened.restore(&Target::FULL, 10).unwrap(), restore);

        // The restore scrolls the rows off and leaves the screen empty.
        let mut term = Term::new(restore.dims);
        let mut scrolled = Vec::new();
        term.feed(
            &restore.bytes,
            &mut NoImageSource,
            &mut Output::default(),
            &mut |e| {
                if let Effect::Frozen { line, .. } = e {
                    scrolled.push(line.to_row().text());
                }
            },
        );
        assert_eq!(scrolled, ["a", "b", "c"]);
        assert!(term.state().primary.is_blank());
    }

    #[test]
    fn a_row_keeps_when_its_text_appeared() {
        let store = MemStore::default();
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(20, 1), 0, Options::default()).unwrap();
        output(&mut rec, 1_000_000, b"x").unwrap();
        // The keyframe holds the line as written so far.
        rec.checkpoint(2_000_000).unwrap();
        output(&mut rec, 5_000_000, b"yz\r\n").unwrap();
        output(&mut rec, 6_000_000, b"w").unwrap();
        output(&mut rec, 7_000_000, b"\r\n").unwrap();
        output(&mut rec, 8_000_000, b"\r\n").unwrap();
        let rows = |store: &MemStore| -> Vec<(String, u64, u64)> {
            let reader = Reader::open(store.clone()).unwrap();
            let count = reader.row_count().unwrap();
            reader
                .row_records(0..count)
                .unwrap()
                .iter()
                .map(|r| (r.row.text(), r.first_at_micros, r.at_micros))
                .collect()
        };
        let want = [
            ("xyz", 1_000_000, 5_000_000),
            ("w", 6_000_000, 7_000_000),
            ("", 8_000_000, 8_000_000),
        ]
        .map(|(text, first, at)| (text.to_owned(), first, at));
        assert_eq!(rows(&store), want);

        // Rows a crash took from the history come back from the replay of
        // the raw log, with the same times.
        drop(rec);
        store
            .truncate(history::TAIL, history::TAIL_HEAD_LEN)
            .unwrap();
        assert!(rows(&store).is_empty());
        let _rec = Recorder::open(store.clone(), Options::default()).unwrap();
        assert_eq!(rows(&store), want);
    }

    #[test]
    fn a_huge_line_is_kept_whole() {
        let store = MemStore::default();
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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
            .windows(10)
            .filter(|w| w == b"\x1b_kraxn;i;")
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
        let jpeg = crate::testgen::JPEG_4X4;
        let data = crate::image::base64_encode(jpeg);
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
        assert_eq!(Some(stored), crate::image::from_encoded(jpeg));
    }

    #[test]
    fn oversized_images_never_reach_the_store() {
        let store = MemStore::default();
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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
        let mut rec =
            Recorder::create(store.clone(), LOG, dims(80, 24), 1, Options::default()).unwrap();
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

        fn sync(&self) -> std::io::Result<()> {
            self.spend()?;
            self.inner.sync()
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
            block_bytes: 64,
            ..Options::default()
        };
        for k in 0.. {
            let inner = MemStore::default();
            let flaky = Flaky {
                inner: inner.clone(),
                budget: std::sync::Arc::new(k.into()),
            };
            let mut clock = Clock::default();
            match Recorder::create(flaky, LOG, d, clock.tick(), options.clone()) {
                Err(_) if inner.list("replay").unwrap().is_empty() => continue,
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
        let Err(Error::Store(e)) =
            Recorder::create(flaky(0), LOG, dims(8, 2), 1, Options::default())
        else {
            panic!("create spends the store's first write");
        };
        assert_eq!(
            (e.op(), e.path(), e.io().to_string().as_str()),
            (StoreOp::Put, history::HISTORY, "injected")
        );

        // The history's three files and the keyframe.
        let mut rec = Recorder::create(flaky(4), LOG, dims(8, 2), 1, Options::default()).unwrap();
        assert!(matches!(output(&mut rec, 2, b"x"), Err(Error::Store(_))));
        let err = output(&mut rec, 3, b"y").unwrap_err();
        let Error::Failed(e) = &err else {
            panic!("a poisoned recorder answers Failed, not {err:?}");
        };
        assert_eq!(e.op(), StoreOp::Append);
        assert!(e.path().starts_with("replay/"), "{}", e.path());
        let source = std::error::Error::source(&err).expect("Failed keeps the store error");
        assert!(
            source.to_string().starts_with("cannot append to replay/"),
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
        let mut rec = Recorder::create(store, LOG, dims(80, 24), 0, Options::default()).unwrap();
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
