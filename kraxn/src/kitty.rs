//! The kitty graphics protocol, and placing and removing images for every
//! image protocol.
//!
//! Images and placements live beside the rows: a line carries only marks
//! `(placement, row k)`. Live terminals get kraxn's image records
//! (`native`), never the program's own sequences.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use crate::cell::{ImageMark, Placement};
use crate::grid::Line;
use crate::image::{
    self, ImageHash, ImageSource, KittyImage, MAX_RGBA, Medium, Pixels, Placed, Upload,
};
use crate::native;
use crate::term::{Engine, Signal};

const DECODE_FAILED: &str = "EINVAL:could not decode image";

/// Image marks a line keeps; a mark past it drops the line's oldest.
const MARKS_PER_LINE: usize = 64;

/// The most rows a placement covers; a taller one is drawn into these.
const MAX_PLACEMENT_ROWS: u16 = 1024;

/// Marks row `row` of `placement` on `line`.
fn mark(line: &mut Line, placement: u64, row: u16) {
    if line.images.len() >= MARKS_PER_LINE {
        line.images.remove(0);
    }
    line.images.push(ImageMark { placement, row });
}

/// The control keys of one command, before the first `;`.
#[derive(Clone, Debug)]
struct Command {
    action: u8,
    quiet: u8,
    id: Option<u32>,
    number: Option<u32>,
    placement: u32,
    format: u32,
    medium: u8,
    compressed: bool,
    width: u32,
    height: u32,
    /// `O`: where a file or shared-memory read starts.
    offset: u64,
    /// `S`: how many bytes it reads; all when absent.
    size: Option<u64>,
    more: bool,
    x: u32,
    y: u32,
    w: Option<u32>,
    h: Option<u32>,
    c: Option<u32>,
    r: Option<u32>,
    z: i32,
    stay: bool,
    unicode: bool,
    relative: bool,
    delete: u8,
    feature: Option<u8>,
    /// Every key with its value, in the order given.
    given: Vec<(u8, Vec<u8>)>,
}

impl Command {
    fn parse(keys: &[u8]) -> Command {
        let mut cmd = Command {
            action: b't',
            quiet: 0,
            id: None,
            number: None,
            placement: 0,
            format: 32,
            medium: b'd',
            compressed: false,
            width: 0,
            height: 0,
            offset: 0,
            size: None,
            more: false,
            x: 0,
            y: 0,
            w: None,
            h: None,
            c: None,
            r: None,
            z: 0,
            stay: false,
            unicode: false,
            relative: false,
            delete: b'a',
            feature: None,
            given: Vec::new(),
        };
        for kv in keys.split(|&b| b == b',') {
            let [key, b'=', value @ ..] = kv else {
                continue;
            };
            let num = || -> Option<u32> { std::str::from_utf8(value).ok()?.parse().ok() };
            let nonzero = || num().filter(|&n| n != 0);
            let byte = value.first().copied();
            match key {
                b'a' => cmd.action = byte.unwrap_or(b't'),
                b'q' => cmd.quiet = num().unwrap_or(0).min(2) as u8,
                b'i' => cmd.id = nonzero(),
                b'I' => cmd.number = nonzero(),
                b'p' => cmd.placement = num().unwrap_or(0),
                b'f' => cmd.format = num().unwrap_or(32),
                b't' => cmd.medium = byte.unwrap_or(b'd'),
                b'o' => cmd.compressed = value == b"z",
                b's' => cmd.width = num().unwrap_or(0),
                b'v' => cmd.height = num().unwrap_or(0),
                b'O' | b'S' => {
                    let n: Option<u64> =
                        std::str::from_utf8(value).ok().and_then(|v| v.parse().ok());
                    if *key == b'O' {
                        cmd.offset = n.unwrap_or(0);
                    } else {
                        cmd.size = n.filter(|&n| n != 0);
                    }
                }
                b'm' => cmd.more = value == b"1",
                b'x' => cmd.x = num().unwrap_or(0),
                b'y' => cmd.y = num().unwrap_or(0),
                b'w' => cmd.w = nonzero(),
                b'h' => cmd.h = nonzero(),
                b'c' => cmd.c = nonzero(),
                b'r' => cmd.r = nonzero(),
                b'z' => {
                    cmd.z = std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                }
                b'C' => cmd.stay = value == b"1",
                b'U' => cmd.unicode = value == b"1",
                b'P' | b'Q' => cmd.relative = true,
                b'd' => cmd.delete = byte.unwrap_or(b'a'),
                b'e' => cmd.feature = byte,
                _ => {}
            }
            cmd.given.push((*key, value.to_vec()));
        }
        cmd
    }
}

/// The source rectangle, columns and rows of an image of `width x height`
/// pixels shown per `cmd` with cells of `cw x ch` pixels. Images fill whole
/// cells, stretched by less than one cell.
fn geometry(
    cmd: &Command,
    width: u32,
    height: u32,
    cw: u32,
    ch: u32,
) -> Option<([u32; 4], u16, u16)> {
    let (x, y) = (cmd.x.min(width), cmd.y.min(height));
    let w = cmd.w.unwrap_or(width - x).min(width - x);
    let h = cmd.h.unwrap_or(height - y).min(height - y);
    if w == 0 || h == 0 {
        return None;
    }
    let (cw, ch) = (cw.max(1) as u64, ch.max(1) as u64);
    let round = |a: u64, b: u64| (2 * a + b) / (2 * b);
    let (dw, dh) = match (cmd.c, cmd.r) {
        (Some(c), Some(r)) => (c as u64 * cw, r as u64 * ch),
        (Some(c), None) => (c as u64 * cw, round(h as u64 * c as u64 * cw, w as u64)),
        (None, Some(r)) => (round(w as u64 * r as u64 * ch, h as u64), r as u64 * ch),
        (None, None) => (w as u64, h as u64),
    };
    let cells = |given: Option<u32>, px: u64, cell: u64| {
        given
            .map_or(px.div_ceil(cell), u64::from)
            .clamp(1, u16::MAX as u64) as u16
    };
    Some(([x, y, w, h], cells(cmd.c, dw, cw), cells(cmd.r, dh, ch)))
}

/// What a new placement shows and how the cursor moves.
pub(crate) struct Place {
    pub image: ImageHash,
    pub width: u32,
    pub height: u32,
    pub source: [u32; 4],
    pub cols: u16,
    pub rows: u16,
    /// The cells the cursor moves over: `(cols, rows)`, or the box of an
    /// iTerm2 image that fits into it at its own aspect ratio.
    pub area: (u16, u16),
    pub z: i32,
    pub layer: bool,
    pub kitty: Option<(u32, u32)>,
    pub advance: Advance,
}

/// How placing moves the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Advance {
    /// Kitty `C=1`: marks the rows that fit below the cursor, which stays.
    Stay,
    /// A line feed between rows, then the cursor moves right by the columns.
    Forward,
    /// A line feed between rows; the column stays (sixel).
    Down,
}

impl Engine {
    /// An APC `G` sequence; `body` follows the `G`.
    pub(crate) fn kitty(&mut self, body: &[u8], source: &mut dyn ImageSource) {
        let (keys, payload) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &[][..]),
        };
        // Program sequences never reach terminals; what does is set below.
        self.drop_sequence();
        self.graphics = true;
        if let Some(upload) = self.state.images.upload.as_mut() {
            if upload.oversized || upload.data.len() + payload.len() > self.max_sequence {
                upload.data = Vec::new();
                upload.oversized = true;
            } else {
                upload.data.extend_from_slice(payload);
            }
            if Command::parse(keys).more {
                return;
            }
            let Upload {
                keys,
                data,
                oversized,
            } = self.state.images.upload.take().expect("open upload");
            let cmd = Command::parse(&keys);
            if oversized {
                return self.kitty_reply(&cmd, None, DECODE_FAILED);
            }
            return self.kitty_command(cmd, &data, source);
        }
        let cmd = Command::parse(keys);
        if cmd.more && matches!(cmd.action, b't' | b'T' | b'q') {
            self.state.images.upload = Some(Upload {
                keys: keys.to_vec(),
                data: payload.to_vec(),
                oversized: false,
            });
            return;
        }
        self.kitty_command(cmd, payload, source);
    }

    fn kitty_command(&mut self, cmd: Command, payload: &[u8], source: &mut dyn ImageSource) {
        if cmd.unicode {
            return self.kitty_reply(&cmd, None, "EINVAL:unicode placeholders are not supported");
        }
        if cmd.relative {
            return self.kitty_reply(&cmd, None, "EINVAL:relative placements are not supported");
        }
        match cmd.action {
            b't' | b'T' => self.kitty_transmit(&cmd, payload, source),
            b'q' => self.kitty_query(&cmd, payload, source),
            b'p' => self.kitty_put(&cmd),
            b'd' => self.kitty_delete(&cmd),
            b'f' | b'a' | b'c' => self.kitty_reply(&cmd, None, "EINVAL:animation is not supported"),
            _ => {}
        }
    }

    /// A reply when the command named an image, unless `q` suppresses it.
    fn kitty_reply(&mut self, cmd: &Command, id: Option<u32>, msg: &str) {
        if (cmd.id.is_none() && cmd.number.is_none()) || cmd.quiet >= 2 {
            return;
        }
        if msg == "OK" && cmd.quiet >= 1 {
            return;
        }
        let mut keys = Vec::new();
        if let Some(i) = id.or(cmd.id) {
            keys.push(format!("i={i}"));
        }
        if let Some(n) = cmd.number {
            keys.push(format!("I={n}"));
        }
        if cmd.placement != 0 {
            keys.push(format!("p={}", cmd.placement));
        }
        let _ = write!(self.reply, "\x1b_G{};{msg}\x1b\\", keys.join(","));
    }

    /// The image a transmission carries: in the payload (`t=d`) or named by
    /// it and read from `source`, which every read is logged from.
    fn kitty_pixels(
        &mut self,
        cmd: &Command,
        payload: &[u8],
        source: &mut dyn ImageSource,
    ) -> Result<Pixels, &'static str> {
        const UNREADABLE: &str = "EBADF:Failed to read image file";
        let medium = match cmd.medium {
            b'd' => None,
            b'f' => Some(Medium::File),
            b't' => Some(Medium::TempFile),
            b's' => Some(Medium::SharedMemory),
            _ => return Err(UNREADABLE),
        };
        let data = image::base64_decode(payload).ok_or(DECODE_FAILED)?;
        let data = match medium {
            None => data,
            Some(medium) => {
                let name = String::from_utf8(data).map_err(|_| UNREADABLE)?;
                let read = source.read(medium, &name, cmd.offset, cmd.size).ok();
                self.resolved.push(read.clone());
                read.ok_or(UNREADABLE)?
            }
        };
        let data = if cmd.compressed {
            image::inflate(&data, MAX_RGBA).ok_or(DECODE_FAILED)?
        } else {
            data
        };
        match cmd.format {
            100 => image::from_encoded(&data),
            24 => image::from_raw(&data, cmd.width, cmd.height, 3),
            32 => image::from_raw(&data, cmd.width, cmd.height, 4),
            _ => None,
        }
        .ok_or(DECODE_FAILED)
    }

    fn kitty_query(&mut self, cmd: &Command, payload: &[u8], source: &mut dyn ImageSource) {
        let Some(e) = cmd.feature else {
            let msg = match self.kitty_pixels(cmd, payload, source) {
                Ok(_) => "OK",
                Err(msg) => msg,
            };
            return self.kitty_reply(cmd, None, msg);
        };
        if cmd.id.is_none() || cmd.quiet >= 1 {
            return;
        }
        let i = cmd.id.expect("checked");
        if !matches!(e, b't' | b'T' | b'p' | b'd') {
            let _ = write!(self.reply, "\x1b_Gi={i};OK\x1b\\");
            return;
        }
        let mut keys = vec![format!("i={i}"), format!("e={}", e as char)];
        for (key, value) in &cmd.given {
            let value = match key {
                b't' if matches!(&value[..], b"d" | b"f" | b"t" | b"s") => {
                    char::from(value[0]).to_string()
                }
                b'f' if matches!(&value[..], b"24" | b"32" | b"100") => {
                    String::from_utf8_lossy(value).into_owned()
                }
                b'o' if value == b"z" => "z".to_owned(),
                b'C' if value == b"1" => "1".to_owned(),
                // Echoed as the number it parses to, never as received.
                b'c' | b'r' | b'x' | b'y' | b'w' | b'h' | b'z' => {
                    match std::str::from_utf8(value)
                        .ok()
                        .and_then(|v| v.parse::<i32>().ok())
                    {
                        Some(n) => n.to_string(),
                        None => continue,
                    }
                }
                _ => continue,
            };
            keys.push(format!("{}={value}", *key as char));
        }
        let _ = write!(self.reply, "\x1b_G{};OK\x1b\\", keys.join(","));
    }

    fn kitty_transmit(&mut self, cmd: &Command, payload: &[u8], source: &mut dyn ImageSource) {
        let pixels = match self.kitty_pixels(cmd, payload, source) {
            Ok(p) => p,
            Err(msg) => return self.kitty_reply(cmd, None, msg),
        };
        let mut out = Vec::new();
        let images = &mut self.state.images;
        let id = match (cmd.id, cmd.number) {
            (Some(i), _) => Some(i),
            (None, Some(n)) => {
                let i = images.next_auto_id;
                images.next_auto_id = images.next_auto_id.wrapping_add(1).max(1);
                images.by_number.insert(n, i);
                Some(i)
            }
            (None, None) => None,
        };
        if let Some(i) = id
            && images.by_kitty_id.contains_key(&i)
        {
            let ids = self.screen_placements(|p| p.kitty.is_some_and(|(img, _)| img == i));
            self.remove_placements(&ids, &mut out);
        }
        let (width, height) = (pixels.width, pixels.height);
        let hash = self.transfer(pixels, &mut out);
        let image = KittyImage {
            hash,
            width,
            height,
        };
        if let Some(i) = id {
            let images = &mut self.state.images;
            images.by_kitty_id.insert(i, image);
            if images.by_kitty_id.len() > image::KITTY_IDS {
                let marked = self.state.marked();
                self.state.images.evict_ids(&marked);
            }
        }
        if cmd.action == b'T' {
            let msg = match self.kitty_place(cmd, image, id.unwrap_or(0), &mut out) {
                Ok(()) => "OK",
                Err(msg) => msg,
            };
            self.kitty_reply(cmd, id, msg);
        } else {
            self.kitty_reply(cmd, id, "OK");
        }
        self.out_override = Some(out);
    }

    /// `a=p`: places an image transmitted earlier with an id or number.
    fn kitty_put(&mut self, cmd: &Command) {
        let images = &self.state.images;
        let id = cmd
            .id
            .or_else(|| cmd.number.and_then(|n| images.by_number.get(&n).copied()));
        let Some((id, image)) = id.and_then(|i| Some((i, *images.by_kitty_id.get(&i)?))) else {
            return self.kitty_reply(cmd, None, "ENOENT:image not found");
        };
        let mut out = Vec::new();
        let msg = match self.kitty_place(cmd, image, id, &mut out) {
            Ok(()) => "OK",
            Err(msg) => msg,
        };
        self.kitty_reply(cmd, Some(id), msg);
        self.out_override = Some(out);
    }

    fn kitty_place(
        &mut self,
        cmd: &Command,
        image: KittyImage,
        id: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), &'static str> {
        if id != 0 && cmd.placement != 0 {
            let key = (id, cmd.placement);
            let ids = self.screen_placements(|p| p.kitty == Some(key));
            self.remove_placements(&ids, out);
        }
        let t = &self.state.terminal;
        let (source, cols, rows) = geometry(
            cmd,
            image.width,
            image.height,
            t.cell_width as u32,
            t.cell_height as u32,
        )
        .ok_or("EINVAL:empty source rectangle")?;
        self.place(
            Place {
                image: image.hash,
                width: image.width,
                height: image.height,
                source,
                cols,
                rows,
                area: (cols, rows),
                z: cmd.z,
                layer: true,
                kitty: Some((id, cmd.placement)),
                advance: if cmd.stay {
                    Advance::Stay
                } else {
                    Advance::Forward
                },
            },
            out,
        );
        Ok(())
    }

    /// Sends the image to live terminals unless every one of them holds it
    /// already: a terminal that attached since got it with its restore while
    /// a placement or program id refers to it.
    pub(crate) fn transfer(&mut self, pixels: Pixels, out: &mut Vec<u8>) -> ImageHash {
        let hash = pixels.hash();
        let s = &self.state;
        let in_use = s.images.by_kitty_id.values().any(|k| k.hash == hash)
            || s.marked().iter().any(|id| {
                s.images
                    .placed
                    .get(id)
                    .is_some_and(|p| p.public.image == hash)
            });
        self.prune_images();
        let new = !self.emitted.contains(&hash);
        if in_use && !new {
            return hash;
        }
        let webp = pixels.to_webp();
        if !in_use {
            native::image(&hash, &webp, out);
        }
        if new {
            self.emitted.insert(hash);
            self.new_images.push((hash, webp));
        }
        hash
    }

    /// Creates a placement at the cursor, marks its lines and moves the
    /// cursor; the bytes that do the same in a live terminal go to `out`.
    pub(crate) fn place(&mut self, place: Place, out: &mut Vec<u8>) -> u64 {
        let images = &mut self.state.images;
        let id = images.next_placement;
        images.next_placement += 1;
        let rows = place.rows.min(MAX_PLACEMENT_ROWS);
        let placement = Placement {
            id,
            image: place.image,
            width: place.width,
            height: place.height,
            source: place.source,
            col: self.state.x,
            cols: place.cols,
            rows,
            z: place.z,
            layer: place.layer,
        };
        let s = &mut self.state;
        s.pending_wrap = false;
        let bound = if s.y < s.bottom { s.bottom } else { s.rows };
        // Rows that fit below the cursor go out as one record.
        let fit = rows.min(bound - s.y);
        let run = |k0: u16, k1: u16, out: &mut Vec<u8>| native::place(&placement, k0, k1 - k0, out);
        match place.advance {
            Advance::Stay => {
                let y = s.y as usize;
                for k in 0..fit {
                    mark(&mut s.grid_mut().lines[y + k as usize], id, k);
                }
                run(0, fit, out);
            }
            Advance::Forward | Advance::Down => {
                run(0, fit, out);
                let (area_cols, area_rows) = place.area;
                let area_rows = area_rows.min(MAX_PLACEMENT_ROWS);
                for k in 0..area_rows {
                    if k < rows {
                        mark(self.state.line_mut(), id, k);
                    }
                    if k + 1 < area_rows {
                        // On the last line below the scroll region a line
                        // feed goes nowhere: the rest of the image is cut.
                        let s = &self.state;
                        if s.y + 1 == s.rows && s.y + 1 != s.bottom {
                            break;
                        }
                        self.linefeed();
                        out.extend_from_slice(b"\x1bD");
                        // A row below the screen's end comes after a scroll:
                        // a placement of its own, as the model has it.
                        if k + 1 >= fit && k + 1 < rows {
                            run(k + 1, k + 2, out);
                        }
                    }
                }
                if place.advance == Advance::Forward {
                    let max = self.right_bound() - 1;
                    let s = &mut self.state;
                    s.x = s.x.saturating_add(area_cols).min(max);
                    s.pending_wrap = false;
                    let _ = write!(out, "\x1b[{area_cols}C");
                }
            }
        }
        let (line, row) = self
            .lowest_mark(id, self.state.alt_active)
            .unwrap_or((self.state.y, 0));
        let images = &mut self.state.images;
        images.placed.insert(
            id,
            Placed {
                public: placement.clone(),
                kitty: place.kitty,
            },
        );
        self.prune_images();
        self.signals.push(Signal::ImagePlaced {
            placement: placement.clone(),
            line,
            row,
            alternate: self.state.alt_active,
        });
        self.new_placements.push(placement);
        id
    }

    /// Prunes placements and wire image ids once they grew past the bound
    /// the last prune left.
    fn prune_images(&mut self) {
        if self.state.images.needs_prune() {
            let marked = self.state.marked();
            self.state.images.prune(&marked);
        }
    }

    /// `(line, row)` of the lowest marked row of placement `id` on the
    /// alternate screen or the primary one; `None` when no line carries a
    /// mark of it.
    fn lowest_mark(&self, id: u64, alternate: bool) -> Option<(u16, u16)> {
        let s = &self.state;
        let grid = if alternate { &s.alternate } else { &s.primary };
        grid.lines
            .iter()
            .enumerate()
            .filter_map(|(y, l)| {
                let k = l
                    .images
                    .iter()
                    .filter(|m| m.placement == id)
                    .map(|m| m.row)
                    .min()?;
                Some((k, y as u16))
            })
            .min()
            .map(|(k, y)| (y, k))
    }

    /// Rewrites the `ImagePlaced` signals in `signals[from..]` to where the
    /// output call left their placements, and drops those of placements
    /// that left their screen within the call, with their removals.
    pub(crate) fn settle_placements(&self, signals: &mut Vec<Signal>, from: usize) {
        let mut gone = BTreeSet::new();
        for signal in &mut signals[from..] {
            if let Signal::ImagePlaced {
                placement,
                line,
                row,
                alternate,
            } = signal
            {
                match self.lowest_mark(placement.id, *alternate) {
                    Some((y, k)) => (*line, *row) = (y, k),
                    None => {
                        gone.insert(placement.id);
                    }
                }
            }
        }
        if gone.is_empty() {
            return;
        }
        let mut i = 0;
        signals.retain(|signal| {
            i += 1;
            i <= from
                || !match signal {
                    Signal::ImagePlaced { placement, .. } => gone.contains(&placement.id),
                    Signal::ImageRemoved { placement } => gone.contains(placement),
                    _ => false,
                }
        });
    }

    /// Placements with marks on the active screen that `pick` selects.
    fn screen_placements(&self, pick: impl Fn(&Placed) -> bool) -> Vec<u64> {
        let s = &self.state;
        let on_screen: BTreeSet<u64> = s
            .grid()
            .lines
            .iter()
            .flat_map(|l| l.images.iter().map(|m| m.placement))
            .collect();
        on_screen
            .into_iter()
            .filter(|id| s.images.placed.get(id).is_some_and(&pick))
            .collect()
    }

    /// Removes placements with every mark on both screens; live terminals
    /// get a delete record for each.
    pub(crate) fn remove_placements(&mut self, ids: &[u64], out: &mut Vec<u8>) {
        for &id in ids {
            if self.state.images.placed.remove(&id).is_none() {
                continue;
            }
            native::delete(id, out);
            let s = &mut self.state;
            for line in s.primary.lines.iter_mut().chain(&mut s.alternate.lines) {
                line.images.retain(|m| m.placement != id);
            }
            self.signals.push(Signal::ImageRemoved { placement: id });
        }
    }

    fn kitty_delete(&mut self, cmd: &Command) {
        let s = &self.state;
        let images = &s.images;
        let (cx, cy) = (s.x, s.y);
        let lines = |id: u64| -> BTreeSet<u16> {
            s.grid()
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| l.images.iter().any(|m| m.placement == id))
                .map(|(y, _)| y as u16)
                .collect()
        };
        let covers = |p: &Placed, y: u32, x: u32| {
            let q = &p.public;
            y <= u16::MAX as u32
                && (q.col as u32..q.col as u32 + q.cols as u32).contains(&x)
                && lines(q.id).contains(&(y as u16))
        };
        let numbered = cmd.number.and_then(|n| images.by_number.get(&n).copied());
        let selector = cmd.delete.to_ascii_lowercase();
        let pick = |p: &Placed| {
            let Some((img, pl)) = p.kitty else {
                return false;
            };
            let at = |x: u32, y: u32| x.checked_sub(1).zip(y.checked_sub(1));
            match selector {
                b'a' => true,
                b'i' => Some(img) == cmd.id && (cmd.placement == 0 || pl == cmd.placement),
                b'n' => Some(img) == numbered && (cmd.placement == 0 || pl == cmd.placement),
                b'c' => covers(p, cy as u32, cx as u32),
                b'p' => at(cmd.x, cmd.y).is_some_and(|(x, y)| covers(p, y, x)),
                b'q' => {
                    at(cmd.x, cmd.y).is_some_and(|(x, y)| covers(p, y, x) && p.public.z == cmd.z)
                }
                b'x' => cmd.x.checked_sub(1).is_some_and(|x| {
                    (p.public.col as u32..p.public.col as u32 + p.public.cols as u32).contains(&x)
                }),
                b'y' => cmd.y.checked_sub(1).is_some_and(|y| {
                    y <= u16::MAX as u32 && lines(p.public.id).contains(&(y as u16))
                }),
                b'z' => p.public.z == cmd.z,
                b'r' => (cmd.x..=cmd.y).contains(&img),
                _ => false,
            }
        };
        let ids = self.screen_placements(pick);
        let mut freed: BTreeSet<u32> = ids
            .iter()
            .filter_map(|id| self.state.images.placed[id].kitty.map(|(img, _)| img))
            .collect();
        match selector {
            b'i' => freed.extend(cmd.id),
            b'n' => freed.extend(numbered),
            b'r' => freed.extend(
                self.state
                    .images
                    .by_kitty_id
                    .range(cmd.x..=cmd.y.max(cmd.x))
                    .map(|(i, _)| *i),
            ),
            _ => {}
        }
        let mut out = Vec::new();
        self.remove_placements(&ids, &mut out);
        if cmd.delete.is_ascii_uppercase() {
            let s = &self.state;
            let in_use: BTreeSet<u32> = s
                .marked()
                .iter()
                .filter_map(|id| s.images.placed.get(id)?.kitty.map(|(img, _)| img))
                .collect();
            let images = &mut self.state.images;
            for img in freed.difference(&in_use) {
                images.by_kitty_id.remove(img);
            }
        }
        self.out_override = Some(out);
    }
}

/// An iTerm2 `width` or `height`: `N` cells, `Npx`, `N%` of the screen, or
/// `auto` (`None`), in pixels.
fn iterm_size(value: Option<&str>, cell: u32, cells: u16) -> Option<f64> {
    let value = value.filter(|v| *v != "auto")?;
    let num = |s: &str| s.parse::<i64>().ok().map(|n| n.max(0) as f64);
    if let Some(px) = value.strip_suffix("px") {
        num(px)
    } else if let Some(pct) = value.strip_suffix('%') {
        num(pct).map(|p| p.min(100.0) / 100.0 * cells as f64 * cell as f64)
    } else {
        num(value).map(|n| n * cell as f64)
    }
}

impl Engine {
    /// OSC 1337 `File=`: `rest` is everything after `1337;`. Only inline
    /// images are shown; downloads and undecodable data are dropped.
    pub(crate) fn iterm_file(&mut self, rest: &str) {
        self.drop_sequence();
        let Some((args, data)) = rest.trim_start_matches("File=").split_once(':') else {
            return;
        };
        let args: BTreeMap<&str, &str> = args
            .split(';')
            .filter_map(|kv| kv.split_once('='))
            .collect();
        if args.get("inline") != Some(&"1") {
            return;
        }
        let Some(pixels) =
            image::base64_decode(data.as_bytes()).and_then(|b| image::from_encoded(&b))
        else {
            return;
        };
        let s = &self.state;
        let (cw, ch) = (s.terminal.cell_width as u32, s.terminal.cell_height as u32);
        let (sw, sh) = (s.cols as f64 * cw as f64, s.rows as f64 * ch as f64);
        let (iw, ih) = (pixels.width as f64, pixels.height as f64);
        let width = iterm_size(args.get("width").copied(), cw, s.cols);
        let height = iterm_size(args.get("height").copied(), ch, s.rows);
        let preserve = args.get("preserveAspectRatio").is_none_or(|v| *v == "1");
        // As wezterm, a missing side follows the aspect ratio, and without
        // either the native size is scaled down to fit the screen. As
        // iTerm2, both sides make a box the cursor moves over: the image
        // fills it, or with its aspect ratio kept fits into its top left.
        let (drawn, area) = match (width, height) {
            (Some(w), Some(h)) => {
                let fitted = if !preserve {
                    (w, h)
                } else if iw * h <= ih * w {
                    ((iw * h / ih).floor(), h)
                } else {
                    (w, (ih * w / iw).floor())
                };
                (fitted, (w, h))
            }
            (None, None) if iw > sw || ih > sh => {
                let by_width = (sw, (ih * sw / iw).floor());
                let by_height = ((iw * sh / ih).floor(), sh);
                let fits = |(w, h): (f64, f64)| w <= sw && h <= sh;
                let size = [by_width, by_height]
                    .into_iter()
                    .filter(|c| fits(*c))
                    .max_by(|a, b| (a.0 * a.1).total_cmp(&(b.0 * b.1)))
                    .unwrap_or(by_width);
                (size, size)
            }
            (None, None) => ((iw, ih), (iw, ih)),
            (Some(w), None) => ((w, (w * ih / iw).floor()), (w, (w * ih / iw).floor())),
            (None, Some(h)) => (((h * iw / ih).floor(), h), ((h * iw / ih).floor(), h)),
        };
        let cells =
            |px: f64, cell: u32| (px / cell as f64).ceil().clamp(1.0, u16::MAX as f64) as u16;
        let (cols, rows) = (cells(drawn.0, cw), cells(drawn.1, ch));
        let area = (cells(area.0, cw), cells(area.1, ch));
        let stay = args.get("doNotMoveCursor") == Some(&"1");
        let mut out = Vec::new();
        let (width, height) = (pixels.width, pixels.height);
        let hash = self.transfer(pixels, &mut out);
        self.place(
            Place {
                image: hash,
                width,
                height,
                source: [0, 0, width, height],
                cols,
                rows,
                area,
                z: 0,
                layer: false,
                kitty: None,
                advance: if stay {
                    Advance::Stay
                } else {
                    Advance::Forward
                },
            },
            &mut out,
        );
        self.out_override = Some(out);
    }

    /// A sixel image at its natural size. Under DECSDM (mode 80) it goes to
    /// the screen's origin and the cursor stays; otherwise line feeds follow
    /// its rows and the column stays.
    pub(crate) fn sixel_image(&mut self, params: &[i64], data: &[u8]) {
        self.drop_sequence();
        let Some(pixels) = image::sixel(params, data) else {
            return;
        };
        let t = &self.state.terminal;
        let (cw, ch) = (t.cell_width.max(1) as u32, t.cell_height.max(1) as u32);
        let (width, height) = (pixels.width, pixels.height);
        let cells = |px: u32, cell: u32| px.div_ceil(cell).clamp(1, u16::MAX as u32) as u16;
        let mut out = Vec::new();
        let hash = self.transfer(pixels, &mut out);
        let display = self.state.mode(80);
        let (cols, rows) = (cells(width, cw), cells(height, ch));
        let place = Place {
            image: hash,
            width,
            height,
            source: [0, 0, width, height],
            cols,
            rows,
            area: (cols, rows),
            z: 0,
            layer: false,
            kitty: None,
            advance: if display {
                Advance::Stay
            } else {
                Advance::Down
            },
        };
        if !display {
            self.place(place, &mut out);
            self.out_override = Some(out);
            return;
        }
        // Live terminals go to the origin and back; a pending wrap is lost there.
        let s = &mut self.state;
        let (x, y, wrap, origin) = (s.x, s.y, s.pending_wrap, s.mode(6));
        let left = if s.lr_mode() { s.left } else { 0 };
        let top = s.top;
        out.extend_from_slice(if origin { b"\x1b[?6l" } else { b"\x1b[H" });
        (self.state.x, self.state.y) = (0, 0);
        self.place(place, &mut out);
        let s = &mut self.state;
        (s.x, s.y, s.pending_wrap) = (x, y, wrap);
        let at = if origin {
            out.extend_from_slice(b"\x1b[?6h");
            (y.saturating_sub(top), x.saturating_sub(left))
        } else {
            (y, x)
        };
        let _ = write!(out, "\x1b[{};{}H", at.0 + 1, at.1 + 1);
        self.out_override = Some(out);
    }

    /// Cells `from..to` of line `y` were written or erased: iTerm2 and sixel
    /// images there are cell content and go, with every mark on both
    /// screens. Live terminals get their deletes before the sequence. Kitty
    /// layers stay, and are restated before the next control or sequence.
    pub(crate) fn cells_changed(&mut self, y: u16, from: u16, to: u16) {
        let s = &self.state;
        let Some(line) = s.grid().lines.get(y as usize) else {
            return;
        };
        if line.images.is_empty() {
            return;
        }
        let (from, to) = (from as u32, to as u32);
        let (mut ids, mut layers) = (Vec::new(), false);
        for m in &line.images {
            let Some(p) = s.images.placed.get(&m.placement) else {
                continue;
            };
            let p = &p.public;
            if (p.col as u32) < to && from < p.col as u32 + p.cols as u32 {
                if p.layer {
                    layers = true;
                } else {
                    ids.push(m.placement);
                }
            }
        }
        if layers {
            self.state.touched_layers.insert(y);
        }
        if ids.is_empty() {
            return;
        }
        ids.sort_unstable();
        ids.dedup();
        let mut inject = std::mem::take(&mut self.inject);
        self.remove_placements(&ids, &mut inject);
        self.inject = inject;
    }

    /// When text was written or erased over a kitty layer, restates its
    /// rows on the lines that changed, for viewers that keep images in
    /// their cells. The rows go out before what is processed next.
    pub(crate) fn restate_layers(&mut self) {
        if self.state.touched_layers.is_empty() {
            return;
        }
        let touched = std::mem::take(&mut self.state.touched_layers);
        let s = &self.state;
        for y in touched {
            let Some(line) = s.grid().lines.get(y as usize) else {
                continue;
            };
            for m in &line.images {
                if let Some(p) = s.images.placed.get(&m.placement)
                    && p.public.layer
                {
                    native::place_at(&p.public, m.row, y, &mut self.inject);
                }
            }
        }
    }
}

impl crate::term::State {
    /// Placements with a mark on either screen.
    pub(crate) fn marked(&self) -> BTreeSet<u64> {
        self.primary
            .lines
            .iter()
            .chain(&self.alternate.lines)
            .flat_map(|l| l.images.iter().map(|m| m.placement))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::tests::{dims, run};
    use crate::term::{Output, Term};
    use crate::testgen::png;

    /// A PNG of `w x h` pixels in base64.
    fn png64(w: u32, h: u32) -> String {
        let rgba: Vec<u8> = (0..w * h * 4).map(|i| (i * 5) as u8).collect();
        image::base64_encode(&png(w, h, &rgba))
    }

    fn marks(t: &Term, y: usize) -> Vec<ImageMark> {
        t.state().grid().lines[y].images.clone()
    }

    fn count(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|w| *w == needle)
            .count()
    }

    fn placed(out: &Output) -> Vec<Placement> {
        out.signals
            .iter()
            .filter_map(|s| match s {
                Signal::ImagePlaced { placement, .. } => Some(placement.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_placement_reports_where_the_call_left_it() {
        for (feeds, expected) in [(2, Some((0, 0))), (3, Some((0, 1))), (5, None)] {
            let mut t = Term::new(dims(80, 5));
            run(&mut t, b"\x1b[5;1H");
            // 3x3 cells: placed on the last line, its rows end on lines 2..=4.
            let input = format!(
                "\x1b_Ga=T,f=100;{}\x1b\\{}",
                png64(25, 45),
                "\r\n".repeat(feeds)
            );
            let (out, frozen) = run(&mut t, input.as_bytes());
            let reported: Vec<(u16, u16)> = out
                .signals
                .iter()
                .filter_map(|s| match s {
                    Signal::ImagePlaced { line, row, .. } => Some((*line, *row)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                reported,
                expected.into_iter().collect::<Vec<_>>(),
                "{feeds} line feeds"
            );
            if expected.is_none() {
                assert!(out.signals.is_empty());
                assert_eq!(frozen.iter().filter(|r| !r.images.is_empty()).count(), 3);
            }
        }
    }

    #[test]
    fn a_kitty_image_marks_its_rows() {
        let mut t = Term::new(dims(80, 24));
        let (out, _) = run(
            &mut t,
            format!("\x1b_Ga=T,f=100;{}\x1b\\", png64(25, 45)).as_bytes(),
        );
        let p = &placed(&out)[0];
        assert_eq!((p.cols, p.rows, p.source), (3, 3, [0, 0, 25, 45]));
        for k in 0..3 {
            let mark = ImageMark {
                placement: p.id,
                row: k,
            };
            assert_eq!(marks(&t, k as usize), [mark]);
        }
        assert_eq!(p.source_rows(1, 2), [0, 15, 25, 15]);
        assert_eq!((t.state().y, t.state().x), (2, 3));
        assert_eq!(count(&out.shared, b"\x1b_kraxn;i;"), 1);
        assert_eq!(count(&out.shared, b"\x1b_kraxn;p;"), 1);
        let place = format!(
            "\x1b_kraxn;p;id={},i={},s=25,v=45,x=0,y=0,w=25,h=45,c=3,r=3,k=0,n=3,z=0,l=1\x1b\\\x1bD\x1bD\x1b[3C",
            p.id, p.image
        );
        assert!(out.shared.ends_with(place.as_bytes()));
    }

    #[test]
    fn text_over_a_layer_restates_its_rows_at_their_lines() {
        let mut t = Term::new(dims(80, 24));
        run(&mut t, b"\x1b[3;5H");
        let (out, _) = run(
            &mut t,
            format!("\x1b_Ga=T,C=1,f=100;{}\x1b\\", png64(25, 45)).as_bytes(),
        );
        let p = &placed(&out)[0];
        // Erasing beside the image restates nothing.
        let (out, _) = run(&mut t, b"\x1b[10;1H\x1b[2K");
        assert_eq!(count(&out.shared, b"\x1b_kraxn;p;"), 0);
        // Text over its middle row: before the next sequence, that row where
        // it is then; the scroll after it moves it in the viewer.
        let (out, _) = run(&mut t, b"\x1b[4;1Hhello\x1b[24;1H\n");
        let row = |k: u16| {
            format!(
                "\x1b_kraxn;p;id={},i={},s=25,v=45,x=0,y=0,w=25,h=45,c=3,r=3,k={k},n=1,z=0,l=1,line={},col=4\x1b\\",
                p.id,
                p.image,
                k + 2
            )
        };
        let mut expected = b"\x1b[4;1Hhello".to_vec();
        expected.extend(row(1).into_bytes());
        expected.extend_from_slice(b"\x1b[24;1H\n");
        assert_eq!(
            String::from_utf8_lossy(&out.shared),
            String::from_utf8_lossy(&expected)
        );
        assert_eq!(marks(&t, 1)[0].row, 0);
    }

    #[test]
    fn c1_keeps_the_cursor() {
        let mut t = Term::new(dims(80, 24));
        run(&mut t, b"\x1b[23;5H");
        let (out, _) = run(
            &mut t,
            format!("\x1b_Ga=T,C=1,f=100;{}\x1b\\", png64(25, 45)).as_bytes(),
        );
        assert_eq!((t.state().y, t.state().x), (22, 4));
        let p = &placed(&out)[0];
        // Two of the three rows fit above the screen's end.
        assert_eq!(
            marks(&t, 22),
            [ImageMark {
                placement: p.id,
                row: 0
            }]
        );
        assert_eq!(
            marks(&t, 23),
            [ImageMark {
                placement: p.id,
                row: 1
            }]
        );
        assert_eq!(count(&out.shared, b"k=0,n=2,"), 1);
    }

    #[test]
    fn a_query_is_answered_before_da1() {
        let mut t = Term::new(dims(80, 24));
        let (out, _) = run(&mut t, b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
        assert_eq!(out.reply, b"\x1b_Gi=31;OK\x1b\\\x1b[?62;4;22;52c");
        assert_eq!(out.shared, b"");
        assert!(t.state().images.by_kitty_id.is_empty());
    }

    #[test]
    fn text_does_not_erase_kitty_images() {
        let mut t = Term::new(dims(80, 24));
        run(
            &mut t,
            format!("\x1b_Ga=T,f=100;{}\x1b\\", png64(25, 45)).as_bytes(),
        );
        let before: Vec<_> = (0..3).map(|y| marks(&t, y)).collect();
        run(&mut t, b"\x1b[1;1H\x1b[2Kabcdef\r\nxyz\x1b[J");
        let after: Vec<_> = (0..3).map(|y| marks(&t, y)).collect();
        assert_eq!(after, before);
    }

    #[test]
    fn deleting_by_id_deletes_every_run_a_terminal_got() {
        let mut t = Term::new(dims(80, 24));
        let (placed_out, _) = run(
            &mut t,
            format!("\x1b_Ga=T,i=1,f=100;{}\x1b\\", png64(25, 45)).as_bytes(),
        );
        let p = placed(&placed_out)[0].clone();
        // Deleting line 1 inside the region 2..3 drops the image's row 1.
        run(&mut t, b"\x1b[2;3r\x1b[2;1H\x1b[M\x1b[r");
        assert_eq!(
            marks(&t, 1),
            [ImageMark {
                placement: p.id,
                row: 2
            }]
        );
        let (out, _) = run(&mut t, b"\x1b_Ga=d,d=i,i=1\x1b\\");
        assert_eq!(
            out.shared,
            format!("\x1b_kraxn;d;{}\x1b\\", p.id).into_bytes()
        );
        // A kitty terminal got the image as one run, and loses it.
        let mut adapter = crate::Adapter::new(&crate::Target::FULL);
        let mut kitty = Vec::new();
        adapter.adapt(&placed_out.shared, &mut kitty);
        let before = kitty.len();
        adapter.adapt(&out.shared, &mut kitty);
        assert_eq!(&kitty[before..], b"\x1b_Ga=d,d=i,i=1,p=1,q=2\x1b\\");
        assert_eq!(out.signals, [Signal::ImageRemoved { placement: p.id }]);
        assert!((0..3).all(|y| marks(&t, y).is_empty()));
    }

    #[test]
    fn a_chunked_upload_is_one_image() {
        let data = png64(25, 45);
        let (a, b) = data.split_at(data.len() / 2);
        let mut t = Term::new(dims(80, 24));
        let (first, _) = run(
            &mut t,
            format!("\x1b_Ga=T,i=4,f=100,m=1;{a}\x1b\\").as_bytes(),
        );
        assert_eq!(first, Output::default());
        let (out, _) = run(&mut t, format!("\x1b_Gm=0;{b}\x1b\\").as_bytes());
        assert_eq!(placed(&out).len(), 1);
        assert_eq!(out.reply, b"\x1b_Gi=4;OK\x1b\\");
        assert!(t.state().images.upload.is_none());
    }

    #[test]
    fn retransmitting_an_id_replaces_its_placements() {
        let mut t = Term::new(dims(80, 24));
        let send = |w| format!("\x1b_Ga=t,i=2,f=100;{}\x1b\\", png64(w, 45));
        run(&mut t, send(25).as_bytes());
        let (out, _) = run(&mut t, b"\x1b_Ga=p,i=2\x1b\\");
        let first = placed(&out)[0].id;
        let (out, _) = run(&mut t, send(30).as_bytes());
        assert_eq!(out.signals, [Signal::ImageRemoved { placement: first }]);
        assert!(t.state().marked().is_empty());
        assert_eq!(count(&out.shared, b"\x1b_kraxn;d;"), 1);
        assert_eq!(count(&out.shared, b"\x1b_kraxn;i;"), 1);
        let (out, _) = run(&mut t, b"\x1b_Ga=p,i=2\x1b\\");
        assert_eq!(placed(&out)[0].width, 30);
    }

    #[test]
    fn a_viewer_without_images_gets_only_the_cursor_bytes() {
        let mut t = Term::new(dims(80, 24));
        let (out, _) = run(
            &mut t,
            format!("\x1b_Ga=T,i=3,f=100;{}\x1b\\", png64(25, 45)).as_bytes(),
        );
        let mut plain = Vec::new();
        crate::Adapter::new(&crate::Target::BASIC).adapt(&out.shared, &mut plain);
        assert_eq!(plain, b"\x1bD\x1bD\x1b[3C");
        assert_eq!(placed(&out).len(), 1);
        let (out, _) = run(&mut t, b"\x1b_Ga=d,d=I,i=3\x1b\\");
        assert_eq!(count(&out.shared, b"\x1b_kraxn;d;"), 1);
        assert!(matches!(&out.signals[..], [Signal::ImageRemoved { .. }]));
        assert!(t.state().images.by_kitty_id.is_empty());
    }

    #[test]
    fn an_oversized_image_is_refused_not_a_panic() {
        let mut t = Term::new(dims(80, 24));
        let data = image::base64_encode(&vec![0; 16385 * 4]);
        let (out, _) = run(
            &mut t,
            format!("\x1b_Ga=T,f=32,s=16385,v=1,i=9;{data}\x1b\\").as_bytes(),
        );
        assert_eq!(out.reply, b"\x1b_Gi=9;EINVAL:could not decode image\x1b\\");
        assert!(placed(&out).is_empty());
        let (out, _) = run(&mut t, b"\x1bPq!16385~\x1b\\");
        assert!(placed(&out).is_empty());
        assert!(t.state().images.by_kitty_id.is_empty());
    }

    #[test]
    fn program_image_ids_are_capped() {
        let mut t = Term::new(dims(80, 24));
        for n in 1..=4100u32 {
            let data = image::base64_encode(&[n as u8, (n >> 8) as u8, 0]);
            run(
                &mut t,
                format!("\x1b_Ga=t,f=24,s=1,v=1,i={n};{data}\x1b\\").as_bytes(),
            );
        }
        let ids = &t.state().images.by_kitty_id;
        assert_eq!(ids.len(), image::KITTY_IDS);
        assert!((1..=4).all(|i| !ids.contains_key(&i)));
        assert!(ids.contains_key(&5) && ids.contains_key(&4100));
    }
}

#[cfg(test)]
mod graphics {
    use super::*;
    use crate::term::Term;
    use crate::term::tests::{dims, run};
    use crate::testgen::png;

    fn placed(signals: &[Signal]) -> Vec<Placement> {
        signals
            .iter()
            .filter_map(|s| match s {
                Signal::ImagePlaced { placement, .. } => Some(placement.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn an_iterm2_png_with_a_cell_width_keeps_its_aspect() {
        let mut t = Term::new(dims(80, 24));
        let rgba = vec![200; 20 * 40 * 4];
        let data = image::base64_encode(&png(20, 40, &rgba));
        let input = format!("\x1b]1337;File=inline=1;width=3:{data}\x07");
        let (out, _) = run(&mut t, input.as_bytes());
        let p = &placed(&out.signals)[0];
        // 3 cells are 30 pixels wide, so 60 high: 3 rows of 20.
        assert_eq!((p.cols, p.rows, p.layer), (3, 3, false));
        assert_eq!((t.state().y, t.state().x), (2, 3));
    }

    /// Both sides make a box, as in iTerm2: the image keeps its aspect ratio
    /// in the box's top left unless told not to, and the cursor moves past
    /// the whole box.
    #[test]
    fn an_iterm2_box_fits_the_image_into_its_top_left() {
        // Cells are 10 x 20 pixels.
        let cases = [
            ((20, 40), "width=6;height=2", (2, 2), (1, 6)),
            (
                (20, 40),
                "width=6;height=2;preserveAspectRatio=0",
                (6, 2),
                (1, 6),
            ),
            ((40, 20), "width=2;height=4", (2, 1), (3, 2)),
        ];
        for ((w, h), args, cells, cursor) in cases {
            let mut t = Term::new(dims(80, 24));
            let data = image::base64_encode(&png(w, h, &vec![200; (w * h * 4) as usize]));
            let input = format!("\x1b]1337;File=inline=1;{args}:{data}\x07");
            let (out, _) = run(&mut t, input.as_bytes());
            let p = &placed(&out.signals)[0];
            assert_eq!((p.cols, p.rows), cells, "{args}");
            assert_eq!((t.state().y, t.state().x), cursor, "{args}");
            let marked = (0..=cursor.0 as usize)
                .filter(|&y| !t.state().grid().lines[y].images.is_empty())
                .count();
            assert_eq!(marked, cells.1 as usize, "{args}");
        }
    }

    #[test]
    fn a_sixel_decodes_to_its_drawn_extent() {
        let px = image::sixel(&[], b"#1;2;100;0;0#1~~-~~").unwrap();
        assert_eq!((px.width, px.height), (2, 12));
        let at = |x: usize, y: usize| &px.rgba[(y * 2 + x) * 4..][..4];
        assert_eq!(
            (at(0, 0), at(1, 11)),
            (&[255, 0, 0, 255][..], &[255, 0, 0, 255][..])
        );
        let mut t = Term::new(dims(80, 24));
        let (out, _) = run(&mut t, b"\x1bPq#1;2;100;0;0#1~~-~~\x1b\\");
        let p = &placed(&out.signals)[0];
        assert_eq!((p.cols, p.rows), (1, 1));
    }

    #[test]
    fn printing_over_a_sixel_removes_it_everywhere() {
        let mut t = Term::new(dims(80, 24));
        let (out, _) = run(&mut t, b"\x1bPq#1;2;100;0;0#1!12~-!12~-!12~-!12~\x1b\\");
        let p = placed(&out.signals)[0].clone();
        assert_eq!((p.cols, p.rows), (2, 2));
        assert_eq!((t.state().y, t.state().x), (1, 0));
        let (out, _) = run(&mut t, b"\x1b[1;2Hx");
        assert!(t.state().marked().is_empty());
        let delete = format!("\x1b_kraxn;d;{}\x1b\\", p.id);
        assert!(String::from_utf8(out.shared).unwrap().contains(&delete));
        assert_eq!(out.signals, [Signal::ImageRemoved { placement: p.id }]);
    }

    #[test]
    fn sixel_display_mode_draws_at_the_origin() {
        let mut t = Term::new(dims(80, 24));
        run(&mut t, b"\x1b[?80h\x1b[5;7H");
        let (out, _) = run(&mut t, b"\x1bPq#1~~-~~-~~-~~\x1b\\");
        let p = &placed(&out.signals)[0];
        assert_eq!((p.col, p.rows), (0, 2));
        assert_eq!(t.state().grid().lines[1].images[0].row, 1);
        assert_eq!((t.state().y, t.state().x), (4, 6));
        assert!(out.shared.ends_with(b"\x1b[5;7H"));
    }
}

#[cfg(test)]
mod media {
    use super::*;
    use crate::term::Term;
    use crate::term::tests::{dims, run};

    #[test]
    fn file_medium_without_a_source_is_refused() {
        let mut t = Term::new(dims(80, 24));
        let name = image::base64_encode(b"/tmp/tty-graphics-protocol-x.png");
        let (out, _) = run(&mut t, format!("\x1b_Ga=t,t=f,i=5;{name}\x1b\\").as_bytes());
        assert_eq!(
            out.reply,
            b"\x1b_Gi=5;EBADF:Failed to read image file\x1b\\"
        );
        assert!(t.state().images.by_kitty_id.is_empty());
    }
}
