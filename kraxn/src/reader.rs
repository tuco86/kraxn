//! Reads a log, also next to a live recorder in another process.

use std::ops::Range;

use crate::encode::{self, Target};
use crate::error::{Corruption, Error, Result, StoreContext, StoreOp, corrupt};
use crate::history::History;
use crate::image::{ImageHash, Replay};
use crate::log::{
    self, ANNOTATION, END, FOCUS, KeyHead, LogId, MAX_HEAD, OUTPUT, PlacementRecord, RESIZE,
    RESOLVED, RowRecord, TERMINAL, decode_dims, decode_resolved, decode_terminal,
    read_key_annotations, read_key_head, read_keyframe, read_records, record_head, replay_path,
};
use crate::meta::{self, LogAnnotations, Meta};
use crate::recorder::check;
use crate::replica::{Cursor, records_since};
use crate::store::Store;
use crate::term::{Dimensions, ENGINE_VERSION, Effect, Output, Term, TerminalInfo};

/// One record of the raw log. New variants may come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    Output {
        at_micros: u64,
        bytes: Vec<u8>,
    },
    Resize {
        at_micros: u64,
        dims: Dimensions,
    },
    Focus {
        at_micros: u64,
        focused: bool,
    },
    Terminal {
        at_micros: u64,
        info: TerminalInfo,
    },
    /// What the image source read for a kitty transfer, `None` when it failed.
    Resolved {
        at_micros: u64,
        data: Option<Vec<u8>>,
    },
    /// The host set annotation `key` to `value`; an empty value removed it.
    Annotation {
        at_micros: u64,
        key: String,
        value: String,
    },
    /// The host ended the log: nothing follows.
    End {
        at_micros: u64,
    },
}

/// What a new terminal needs: `bytes` for a terminal of `dims`, after which
/// the raw output of log `log` continues at `position`. New fields may come
/// in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Restore {
    pub bytes: Vec<u8>,
    pub dims: Dimensions,
    pub position: u64,
    pub log: LogId,
}

/// Reads a log. It lists the store on every call and reads complete records
/// only. Calls block on the store and replay the newest raw log; async hosts
/// call them through `spawn_blocking`. A reader is `Send + Sync` and serves
/// any number of callers.
pub struct Reader<S: Store> {
    store: S,
}

impl<S: Store> Reader<S> {
    pub fn open(store: S) -> Result<Self> {
        if log::numbers(&store, "replay", "")?.is_empty() {
            return Err(Error::Missing);
        }
        Ok(Reader { store })
    }

    /// The output positions of the keyframes, whose raw logs start there.
    fn starts(&self) -> Result<Vec<u64>> {
        let starts = log::numbers(&self.store, "replay", "")?;
        if starts.is_empty() {
            return Err(Error::Missing);
        }
        Ok(starts)
    }

    /// The oldest output position the raw log still holds.
    pub fn oldest(&self) -> Result<u64> {
        Ok(self.starts()?[0])
    }

    /// The output position after the last complete record.
    pub fn end(&self) -> Result<u64> {
        let start = *self.starts()?.last().expect("not empty");
        let (_, raw_at) = read_key_head(&self.store, start)?;
        let (records, _) = read_records(&self.store, &replay_path(start), raw_at)?;
        let output: u64 = records
            .iter()
            .filter(|r| r.kind == OUTPUT)
            .map(|r| r.payload.len() as u64)
            .sum();
        Ok(start + output)
    }

    /// Records from output position `from` on, until at least `page_bytes` of
    /// output were collected or the log ends, and the position to continue
    /// at. An output record spanning `from` is cut there; a resize or focus
    /// record at position `p` comes with the page that starts at `p`.
    pub fn events(&self, from: u64, page_bytes: u64) -> Result<(Vec<Event>, u64)> {
        let starts = self.starts()?;
        if from < starts[0] {
            return Err(Error::Compacted { oldest: starts[0] });
        }
        // Records at `from` may close the file before the one starting there.
        let mut first = starts.partition_point(|&s| s <= from) - 1;
        if starts[first] == from && first > 0 {
            first -= 1;
        }
        let mut events = Vec::new();
        let mut collected = 0;
        let mut position = starts[first];
        for &start in &starts[first..] {
            let path = replay_path(start);
            let Some(size) = self.store.size(&path).at(StoreOp::Size, &path)? else {
                continue;
            };
            position = start;
            let (_, mut offset) = read_key_head(&self.store, start)?;
            let mut prev_at = None;
            while offset < size {
                let head = self
                    .store
                    .read_at(&path, offset, MAX_HEAD.min(size - offset))
                    .at(StoreOp::Read, &path)?;
                let Some((kind, at_micros, len, head_len)) = record_head(&head, prev_at) else {
                    break;
                };
                let payload_at = offset + head_len;
                let Some(end) = payload_at.checked_add(len).filter(|&e| e <= size) else {
                    break;
                };
                offset = end;
                prev_at = Some(at_micros);
                match kind {
                    OUTPUT => {
                        let (from_here, until) = (from.max(position), position + len);
                        position = until;
                        if until <= from {
                            continue;
                        }
                        let skip = from_here - (until - len);
                        let bytes = self
                            .store
                            .read_at(&path, payload_at + skip, len - skip)
                            .at(StoreOp::Read, &path)?;
                        collected += bytes.len() as u64;
                        events.push(Event::Output { at_micros, bytes });
                        if collected >= page_bytes {
                            return Ok((events, position));
                        }
                    }
                    RESIZE | TERMINAL | RESOLVED if position >= from => {
                        let payload = self
                            .store
                            .read_at(&path, payload_at, len)
                            .at(StoreOp::Read, &path)?;
                        events.push(match kind {
                            RESIZE => Event::Resize {
                                at_micros,
                                dims: decode_dims(&path, &payload)?,
                            },
                            TERMINAL => Event::Terminal {
                                at_micros,
                                info: decode_terminal(&path, &payload)?,
                            },
                            _ => Event::Resolved {
                                at_micros,
                                data: decode_resolved(&path, &payload)?,
                            },
                        });
                    }
                    FOCUS if position >= from => {
                        let payload = self
                            .store
                            .read_at(&path, payload_at, len)
                            .at(StoreOp::Read, &path)?;
                        let focused = payload.first().is_some_and(|&b| b != 0);
                        events.push(Event::Focus { at_micros, focused });
                    }
                    ANNOTATION if position >= from => {
                        let payload = self
                            .store
                            .read_at(&path, payload_at, len)
                            .at(StoreOp::Read, &path)?;
                        let (key, value) = meta::decode(&payload, &path)?;
                        events.push(Event::Annotation {
                            at_micros,
                            key: key.to_owned(),
                            value: value.to_owned(),
                        });
                    }
                    END if position >= from => events.push(Event::End { at_micros }),
                    RESIZE | FOCUS | TERMINAL | RESOLVED | ANNOTATION | END => {}
                    kind if log::raw_optional(kind) => {}
                    kind => return Err(corrupt(&path, Corruption::UnknownKind { kind })),
                }
            }
        }
        Ok((events, position.max(from)))
    }

    /// The log the store holds, as its newest keyframe names it.
    pub fn log(&self) -> Result<LogId> {
        let newest = *self.starts()?.last().expect("not empty");
        Ok(read_key_head(&self.store, newest)?.0.log)
    }

    /// The log's annotations as they stand.
    pub fn annotations(&self) -> Result<LogAnnotations> {
        Ok(self.meta()?.annotations)
    }

    /// The `at_micros` of `Recorder::finish`, once the log ended.
    pub fn finished(&self) -> Result<Option<u64>> {
        Ok(self.meta()?.finished)
    }

    /// The newest keyframe's annotations with the raw records after it
    /// applied, without replaying the output.
    fn meta(&self) -> Result<Meta> {
        let newest = *self.starts()?.last().expect("not empty");
        let (annotations, raw_at) = read_key_annotations(&self.store, newest)?;
        let mut meta = Meta {
            annotations,
            finished: None,
        };
        let path = replay_path(newest);
        for r in read_records(&self.store, &path, raw_at)?.0 {
            meta.apply(r.kind, r.at_micros, &r.payload, &path)?;
        }
        Ok(meta)
    }

    /// The newest keyframe with the raw output after it replayed, encoded for
    /// `target` with the last `history_rows` rows as scrollback.
    /// `Error::OtherEngine` when another engine version took the keyframe:
    /// replaying the output after it could give another screen.
    pub fn restore(&self, target: &Target, history_rows: u64) -> Result<Restore> {
        let newest = *self.starts()?.last().expect("not empty");
        let r = replay_newest(&self.store, newest)?;
        let term = r.term.as_ref().ok_or(Error::OtherEngine {
            found: r.head.engine,
        })?;
        // Rows the recorder has not stored yet are left out of the history.
        let end = r.next_row.min(self.row_count()?);
        restore_term(
            &self.store,
            r.head.log,
            term,
            r.position,
            r.history_start..end,
            target,
            history_rows,
        )
    }

    /// The records a replica at `cursor` lacks, as `Recorder::records_since`
    /// gives them. Next to a recorder in another process, the raw output may
    /// be ahead of the rows, placements and images: the next call sends them.
    pub fn records_since(&self, cursor: &Cursor, max_bytes: u64) -> Result<(Vec<u8>, Cursor)> {
        records_since(&self.store, cursor, max_bytes)
    }

    pub fn row_count(&self) -> Result<u64> {
        Ok(History::load(&self.store)?.row_count())
    }

    /// The first row of the history the store holds: ED 3 (as `clear`
    /// sends) erased the rows before it, or a release dropped them. Rows
    /// before it are not readable.
    pub fn history_start(&self) -> Result<u64> {
        let newest = *self.starts()?.last().expect("not empty");
        let erased = read_key_head(&self.store, newest)?.0.history_start;
        Ok(erased.max(History::load(&self.store)?.origin.row))
    }

    /// Rows `range` (clamped to the history and the row count) as VT bytes:
    /// the images they show first, then the rows with `\r\n` after every row
    /// that is not wrapped. An image cut by the range shows exactly its rows
    /// inside it.
    pub fn rows(&self, range: Range<u64>, target: &Target) -> Result<Vec<u8>> {
        let bounds = self.history_start()?..self.row_count()?;
        rows_bytes(&self.store, range, bounds, target)
    }

    /// Rows `range`, clamped to the history and the row count.
    pub fn row_records(&self, range: Range<u64>) -> Result<Vec<RowRecord>> {
        let start = self.history_start()?;
        History::load(&self.store)?.rows(&self.store, range.start.max(start)..range.end)
    }

    /// The first row of the history frozen at or after `at_micros`, or the
    /// row count.
    pub fn row_at_time(&self, at_micros: u64) -> Result<u64> {
        let start = self.history_start()?;
        let history = History::load(&self.store)?;
        Ok(history.row_at_time(&self.store, at_micros)?.max(start))
    }

    /// An image's lossless WebP bytes.
    pub fn image(&self, hash: &ImageHash) -> Result<Vec<u8>> {
        log::read_image(&self.store, hash)
    }

    pub fn placement_count(&self) -> Result<u64> {
        Ok(History::load(&self.store)?.placement_count())
    }

    /// Placements `range`, clamped to the placements the history may still
    /// show and the placement count.
    pub fn placements(&self, range: Range<u64>) -> Result<Vec<PlacementRecord>> {
        let newest = *self.starts()?.last().expect("not empty");
        let first = read_key_head(&self.store, newest)?.0.placement_start;
        History::load(&self.store)?.placements(&self.store, range.start.max(first)..range.end)
    }
}

/// The newest keyframe with the raw output after it replayed.
pub(crate) struct Replayed {
    pub head: KeyHead,
    /// The screen; `None` when another engine version took the keyframe,
    /// which is not replayed.
    pub term: Option<Term>,
    /// The output position after the replayed output.
    pub position: u64,
    /// The row the next frozen line becomes; without a replay, the
    /// keyframe's.
    pub next_row: u64,
    /// The first row of the history: ED 3 erased the rows before it.
    pub history_start: u64,
    /// Logged reads of the image source that no output has used yet.
    pub replay: Replay,
    /// Where the raw log starts in its replay file, and the length of its
    /// complete records.
    pub raw_at: u64,
    pub raw_len: u64,
    /// The annotations and the end, as of the replayed records.
    pub meta: Meta,
    /// The `at_micros` of the last complete raw record, `None` without one.
    pub out_at: Option<u64>,
}

/// Loads keyframe `newest` and replays the raw output after it when this
/// engine version took the keyframe. Another engine's keyframe is not
/// decoded: its records are only read.
pub(crate) fn replay_newest(store: &impl Store, newest: u64) -> Result<Replayed> {
    let (head, _) = read_key_head(store, newest)?;
    let (mut term, annotations, raw_at) = if head.engine == ENGINE_VERSION {
        let key = read_keyframe(store, newest)?;
        (Some(Term::from_state(key.state)), key.annotations, key.len)
    } else {
        let (annotations, raw_at) = read_key_annotations(store, newest)?;
        (None, annotations, raw_at)
    };
    let mut meta = Meta {
        annotations,
        finished: None,
    };
    let mut position = newest;
    let mut next_row = head.next_row;
    let mut history_start = head.history_start;
    let path = replay_path(newest);
    let mut sink = |e: Effect<'_>| match e {
        Effect::Frozen { .. } => next_row += 1,
        Effect::HistoryErased { .. } => history_start = next_row,
        _ => {}
    };
    let mut scratch = Output::default();
    let mut replay = Replay::default();
    let (records, end) = read_records(store, &path, raw_at)?;
    let out_at = records.last().map(|r| r.at_micros);
    for record in records {
        match (record.kind, &mut term) {
            (OUTPUT, term) => {
                if let Some(term) = term {
                    term.set_now(record.at_micros);
                    term.feed(&record.payload, &mut replay, &mut scratch, &mut sink);
                    scratch.clear();
                }
                position += record.payload.len() as u64;
            }
            (RESIZE, Some(term)) => {
                term.resize(check(decode_dims(&path, &record.payload)?)?, &mut sink)
            }
            (TERMINAL, Some(term)) => term.set_terminal(decode_terminal(&path, &record.payload)?),
            (RESOLVED, Some(_)) => replay.0.push_back(decode_resolved(&path, &record.payload)?),
            (RESIZE | TERMINAL | RESOLVED | FOCUS, _) => {}
            // The end freezes the final screen, as `Recorder::finish` did.
            (END, term) => {
                if let Some(term) = term {
                    term.finish(&mut sink);
                }
                meta.apply(END, record.at_micros, &record.payload, &path)?;
            }
            (ANNOTATION, _) => {
                meta.apply(ANNOTATION, record.at_micros, &record.payload, &path)?;
            }
            (kind, _) if log::raw_optional(kind) => {}
            (kind, _) => return Err(corrupt(&path, Corruption::UnknownKind { kind })),
        }
    }
    Ok(Replayed {
        head,
        term,
        position,
        next_row,
        history_start,
        replay,
        raw_at,
        raw_len: end - raw_at,
        meta,
        out_at,
    })
}

/// Rows `range`, clamped to `bounds`, as `Reader::rows` gives them.
pub(crate) fn rows_bytes(
    store: &impl Store,
    range: Range<u64>,
    bounds: Range<u64>,
    target: &Target,
) -> Result<Vec<u8>> {
    let clamp = |n: u64| n.clamp(bounds.start.min(bounds.end), bounds.end);
    let range = clamp(range.start)..clamp(range.end);
    let rows: Vec<_> = History::load(store)?
        .rows(store, range)?
        .into_iter()
        .map(|r| r.row)
        .collect();
    let (placements, webps) = if target.has_images() {
        let ids = rows
            .iter()
            .flat_map(|r| r.images.iter().map(|m| m.placement))
            .collect();
        log::load_images(store, None, &ids)?
    } else {
        Default::default()
    };
    let mut out = Vec::new();
    encode::rows_bytes(&rows, target, &placements, &webps, &mut out);
    Ok(out)
}

/// What a new terminal needs to show `term`, after which the raw output
/// continues at `position`, with the last `history_rows` rows of `rows` as
/// scrollback.
pub(crate) fn restore_term(
    store: &impl Store,
    log: LogId,
    term: &Term,
    position: u64,
    rows: Range<u64>,
    target: &Target,
    history_rows: u64,
) -> Result<Restore> {
    let end = rows.end;
    let first = (end - history_rows.min(end)).max(rows.start.min(end));
    let rows = History::load(store)?.rows(store, first..end)?;
    let rows: Vec<_> = rows.into_iter().map(|r| r.row).collect();
    let state = term.state();
    let (placements, webps) = if target.has_images() {
        log::load_images(store, Some(state), &encode::placement_refs(state, &rows))?
    } else {
        Default::default()
    };
    Ok(Restore {
        bytes: encode::restore(state, target, &rows, &placements, &webps),
        dims: state.dims(),
        // An unfinished sequence is sent again from its start.
        position: position - term.carry_len() as u64,
        log,
    })
}
