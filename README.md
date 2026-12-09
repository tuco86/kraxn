# kraxn

Bavarian "Kraxn": the frame a load is carried on, on the back. A Rust library
that sits between a PTY and any number of terminals (Alacritty, an editor's
terminal pane, a network peer).

`DESIGN.md` describes the roles, products and crates this library is heading
for. Beside the core crate `kraxn`: `kraxn-fs` keeps a log in a directory,
`iced_kraxn` is an iced widget that draws a session with wgpu and reports
what the user does as actions for its host, `kraxn-weida` serves sessions
to viewers and replicas over weida, and `examples/alacritty` runs a shell
in one process or as a runner, a replica server and viewers.

Bytes from the PTY go in; the same bytes come out for live viewing. Along the
way the library

- logs the stream with timestamps, byte-exact;
- compacts it into rows: a progress bar's 10,000 redraws leave one row;
- keeps those rows endless, so a viewer scrolls back a million rows by asking
  for blocks such as rows 111,000 to 113,000;
- brings a newly attached terminal to the exact current state: both screens,
  cursor and saved cursors, margins, tab stops, every DEC private mode
  (including ones it does not know), kitty keyboard flags, bracketed paste,
  mouse modes, titles, working directory, user variables, palette and images;
- stores images once, as lossless WebP under a hash of their pixels, and each
  placement once beside the rows, so any block of rows draws exactly its part
  of an image.

kraxn behaves like the terminal itself, as tmux and screen do. It answers
every query (DA, CPR, DECRQM, DECRQSS, XTGETTCAP, XTVERSION, window and cell
size including iTerm2's `ReportCellSize`, colours, the kitty graphics query)
from its own model, so no query reaches an attached terminal;
the host supplies cell size and colours as `TerminalInfo`. Side effects reach
the host as structured signals, so a host that shows no terminal (an inactive
tab) still learns about them: title, working directory, user variables,
progress, bell, notifications, clipboard. A restore never replays them.
Keystrokes and pastes are not recorded. What participants send (keys, mouse,
pastes, focus) the recorder encodes with the modes the program set, so a
terminal never needs to know them.

The VT engine is its own, on [`vtparse`](https://crates.io/crates/vtparse)
(wezterm's tokenizer). Semantics follow xterm's ctlseqs; wezterm, tmux and
screen are references for edge cases. The library does no I/O of its own: a
log lives in a `Store`, in memory or in a directory. Time comes in as
`at_micros`.

## Use

```rust
use kraxn::{Adapter, Dimensions, LogId, Options, Output, Reader, Recorder, Signal, Target, TerminalInfo};
use kraxn_fs::DirStore;

let dims = Dimensions { cols: 80, rows: 24 };
// A log id the host never used before names this log on every node that copies it.
let log = LogId(random_bytes());
let mut recorder = Recorder::create(DirStore::new("/var/lib/host/pane-7"), log, dims, now(), Options::default())?;
let mut info = TerminalInfo::default();
(info.cell_width, info.cell_height) = (9, 18);
recorder.set_terminal(now(), info)?;

// PTY output: shared bytes to every attached terminal, replies to the PTY, signals to the host.
// One `Output` serves every call; each call clears it first.
let mut out = Output::default();
recorder.output(now(), &bytes_from_pty, &mut out)?;
send_to_all(&out.shared); // each terminal through its adapter, as below
pty.write_all(&out.reply)?;
for signal in out.signals.drain(..) {
    match signal {
        Signal::Title { window, .. } => set_tab_title(&window),
        Signal::ClipboardRead { bytes } => send_to_focused(&bytes), // its answer goes to the PTY
        other => handle(other),
    }
}
recorder.resize(now(), Dimensions { cols: 120, rows: 40 })?;
recorder.focus(now(), true)?;

// A terminal attaches: bring it to the current screen with 1,000 rows of scrollback.
// Its adapter turns kraxn's image records into what it understands; every byte for it goes through it.
let mut adapter = Adapter::new(&Target::FULL);
let restore = recorder.restore(&Target::FULL, 1_000)?; // bytes, dims, position
adapter.adapt(&restore.bytes, &mut to_terminal);
adapter.adapt(&out.shared, &mut to_terminal); // and every later output

// Another process reads next to the recorder.
let reader = Reader::open(DirStore::new("/var/lib/host/pane-7"))?;
let restore = reader.restore(&Target::BASIC, 0)?; // bytes, dims, position to continue at
let (events, next) = reader.events(restore.position, 64 << 10)?;
let block = reader.rows(111_000..113_000, &Target::FULL)?;
let row = reader.row_at_time(yesterday)?;
```

### Recorder

| Method | Does |
|---|---|
| `create(store, log, dims, at_micros, options)` | starts log `log`, a `LogId` the host picks and never reuses (16 random bytes, say): it names the log on every node that holds a copy; `Error::Exists` when the store has one |
| `open(store, options)` | continues a log: cuts torn tails, replays the raw output after the newest keyframe. A keyframe of another engine version is taken up when its state decodes, and one of this engine follows at the next chance; `Error::OtherEngine` when it does not |
| `output(at_micros, bytes, out)` | records PTY output; clears `out` and fills it with `Output { shared, reply, signals }`; an unfinished sequence is held for the next call |
| `resize(at_micros, dims)` | records and applies a window size (no reflow); takes a keyframe |
| `set_terminal(at_micros, info)` | records and applies cell size and colours for query answers; takes a keyframe when they changed; `Error::InvalidCellSize` for a 0 side |
| `set_image_source(source)` | the host's `ImageSource` for kitty file (`t=f`), temporary-file (`t=t`) and shared-memory (`t=s`) transfers; the default `NoImageSource` refuses them with `EBADF` |
| `focus(at_micros, focused)` | records a focus change |
| `checkpoint(at_micros)` | takes a keyframe now, or at the end of an unfinished sequence or chunked kitty upload |
| `annotate(at_micros, key, value)` | sets annotation `key` of the log to `value`, or removes it for an empty value (see Annotations) |
| `finish(at_micros)` | ends the log: a keyframe unless the screen is in an unfinished sequence, the primary screen's lines from the top down to the last non-blank line or the cursor line frozen into rows as if they scrolled off (the alternate screen never freezes), the history's open block sealed, an end record; every later call that records answers `Error::Finished`, also after `open` |
| `annotations()`, `finished()` | the annotations as they stand, and the time of `finish` once the log ended |
| `restore(target, history_rows)` | `Restore { bytes, dims, position, log }` for a new terminal, as the reader's |
| `records_since(cursor, max_bytes)` | the records a replica at `cursor` lacks, and the cursor after them (see Replica) |
| `position()`, `row_count()`, `dims()`, `log()` | output bytes so far, rows so far, the current size, the log's id |
| `rows(range, target)` | rows as `Reader::rows` gives them, from the recorder's own store |
| `history_start()` | the first row of the history the store holds: ED 3 (as `clear` sends) erased the rows before it, or `release` dropped them |
| `release(before_row)` | drops the sealed history blocks wholly before the row from this store (see Release); allowed after `finish`; returns the first row the history holds |
| `rows_held(cursor)` | the rows a replica at `cursor` holds in sealed blocks: a release before them drops nothing it lacks |
| `status()` | `Status { title, icon, cwd, user_vars }`: what the program said about itself, as the screen holds it |

`shared` is the input minus queries, the bell, notifications and clipboard
sequences, and minus an unfinished sequence held for the next call; fed to
another terminal, it brings that terminal to the recorder's state. A title pop
(`CSI 23 t`) goes out as the OSC 2 and OSC 1 it restores. One recorder works
on a store at a time; the host guarantees that. After a store error the
recorder answers `Error::Failed` to every call: open the store again.

Recorder and reader calls are synchronous and block on the store. A recorder
is `Send`: run one per session on its own thread, or through
`spawn_blocking` in an async host. A reader is `Send + Sync` and serves any
number of callers. `Signal`, `Event` and `Error` are `#[non_exhaustive]`.

### Annotations

What the host knows about a log travels in it: the command, the directory
it started in, the host, an exit status, labels. An annotation is a UTF-8
key of 1 to 256 bytes (`MAX_ANNOTATION_KEY`) and a UTF-8 value of at most
64 KiB (`MAX_ANNOTATION_VALUE`); a log holds at most 1,024 keys
(`MAX_ANNOTATIONS`), and `annotate` answers `Error::InvalidAnnotation` past
these limits. An empty value removes the key; a call that changes nothing
records nothing. kraxn reserves no key: `command`, `cwd`, `host` and `exit`
are suggestions, and a host prefixes its own (`zeughaus.job`).

Annotations are not signals: only the host sets them, never the program, and
a restore never sends them. Every keyframe carries them as they stand, so
compaction keeps the latest value of every key with the time it was set;
earlier values last as long as the raw output around them
(`Event::Annotation`). `Recorder`, `Reader` and `Replica` answer
`annotations()` and `finished()`; a replica that applied the end record
holds the whole log.

### Output and signals

| Signal | From | In `shared` |
|---|---|---|
| `Title { window, icon }` | OSC 0, 1, 2, `CSI 23 t` | yes |
| `Cwd` | OSC 7 | yes |
| `UserVar { name, value }` | OSC 1337 SetUserVar, value as received (base64) | yes |
| `Progress { bytes }` | OSC 9;4 | yes |
| `Bell` | BEL | no |
| `Notification { title, body }` | OSC 9 (not ConEmu's commands), OSC 777 `notify`, OSC 99 (kitty; chunks collected, `p=?` answered); `title` is never empty | no |
| `ClipboardWrite { bytes }` | OSC 52 with data | no |
| `ClipboardRead { bytes }` | OSC 52 with `?` | no: the host forwards it to the terminal the user is at, whose answer goes to the PTY. That lets the program read the user's clipboard: gate it per session or ask the user |
| `ImagePlaced { placement, line, row, alternate }` | a new image placement, where the end of the output call left it: `line` shows its lowest row `row` still on the screen; a placement that left its screen within the call is not reported | as an image record (see Images) |
| `ImageRemoved { placement }` | a placement deleted, replaced, or overwritten by text | as a delete record |

`Options`: `raw_rows` (1,000) and `raw_bytes` (64 MiB: raw output is kept for
the last `raw_rows` rows or the last `raw_bytes` bytes, whichever is less,
from the keyframe before them on; `u64::MAX` lifts a bound), `keyframe_rows`
(500), `keyframe_bytes` (4 MiB), `keyframe_micros` (250 ms: keyframes the
rows or bytes ask for are at least that far apart in `at_micros`;
`checkpoint`, `resize` and `set_terminal` take theirs at once), `block_bytes`
(32 KiB: the history compresses its rows and placements in blocks of about
that much; larger blocks compress better, smaller ones read a page of rows
faster).

### Images

Kitty graphics (PNG, JPEG, GIF and WebP, of an animation the first frame;
raw RGB and RGBA, zlib-compressed, in chunks), iTerm2 inline files (OSC 1337
`File=` with `inline=1`, the same formats) and sixel graphics are decoded and
never reach a terminal as the program sent them. A
row carries only marks: row `k` of placement `p`. The live output, restores
and pages carry kraxn's own image records, APC sequences that a terminal
without an adapter ignores:

| Record | Means |
|---|---|
| `ESC _ kraxn;i;<hash>;<base64 WebP> ESC \` | an image, sent before its first placement in a stream, restore or page |
| `ESC _ kraxn;p;id=..,i=..,s=..,v=..,x=..,y=..,w=..,h=..,c=..,r=..,k=..,n=..,z=..,l=.. ESC \` | rows `k..k+n` of placement `id` (image `i` of `s x v` pixels, source rectangle `x,y,w,h`, `c x r` cells, `z`, `l` 1 for a kitty layer) at the cursor, which stays |
| `ESC _ kraxn;p;...,line=..,col=.. ESC \` | the same, at screen line `line` and column `col`: after text was written or erased over a kitty layer, every layer row of the screen is restated where it is, before the next control or sequence, for a renderer that keeps images in its cells. Kitty adapters drop it |
| `ESC _ kraxn;d;<id> ESC \` | placement `id` left the screens |

A program cannot send them: the engine drops them from its output.
`kraxn::native::Parser` splits a stream into bytes and records for a
renderer that draws images itself, as `iced_kraxn` does. An `Adapter`, one
per viewer, turns them into the viewer's `Target::images`: `Native` passes
them, `None` drops them and keeps the cursor movement an image causes, and
`Kitty` sends each image once as a chunked direct transfer of deflated RGBA
and each run of rows as a placement with `C=1`, under ids it assigns, and
deletes every run of a placement that leaves. A page of rows or a restore
that begins inside an image places exactly the image rows it contains.
kraxn answers kitty queries itself and resolves image ids, numbers and
chunked uploads. Whitespace inside base64 data is skipped, so wrapped output
of `base64` decodes.

File and shared-memory transfers are read through the host's `ImageSource`,
which enforces kitty's rules (regular files only, no sensitive paths, deleting
temporary files, unlinking shared memory). Every result is logged, so opening
a log again or restoring from it never reads anything twice.

Kitty images are a layer that text does not touch. iTerm2 and sixel images
are cell content, as in xterm and iTerm2: text written or erased over any of
their cells removes the whole image, and live terminals get its deletes.
iTerm2 sizes follow wezterm (`N` cells, `Npx`, `N%`, `auto`, `doNotMoveCursor`),
but a width and a height together make a box as in iTerm2: the cursor moves
past it, and the image keeps its aspect ratio in its top left unless
`preserveAspectRatio=0` stretches it to fill the box. A sixel is as large as
what it draws, with its own VT340 colour registers; after it the cursor stays
in its column on the image's last row, and under DECSDM (mode 80) it is placed
at the screen's origin and the cursor does not move.

### Reader

| Method | Does |
|---|---|
| `open(store)` | `Error::Missing` without a log |
| `oldest()`, `end()` | the output positions the raw log spans |
| `events(from, page_bytes)` | raw records from `from` on (`Output`, `Resize`, `Focus`, `Terminal`, `Resolved`, `Annotation`, `End`), at least `page_bytes` of output or to the end, and where to continue; `Error::Compacted` before `oldest()` |
| `restore(target, history_rows)` | `Restore { bytes, dims, position, log }`: the raw output of log `log` continues at `position`; `Error::OtherEngine` when another engine version took the newest keyframe |
| `log()`, `annotations()`, `finished()` | the log's id, its annotations, the time it ended |
| `row_count()`, `rows(range, target)`, `row_records(range)` | rows as VT bytes (the images they show, then `\r\n` after every row that is not wrapped) or as `RowRecord`s, clamped to `history_start()..row_count()`. A `RowRecord` carries when the row froze (`at_micros`) and when its text appeared (`first_at_micros`: the output that first wrote to its line since the line was blank, new or scrolled in; a row that never got text has its `at_micros`) |
| `row_at_time(at_micros)` | the first row of the history frozen at or after a time, or the row count |
| `history_start()` | the first row of the history the store holds: the ED 3 boundary of the newest keyframe, or where a release left it |
| `placement_count()`, `placements(range)` | placements as `PlacementRecord`s, clamped to those the history may still show (from the newest keyframe's `placement_start`) |
| `image(hash)` | an image's lossless WebP bytes |
| `records_since(cursor, max_bytes)` | as the recorder's; next to a recorder in another process the raw output may be ahead of rows, placements and images, which the next call sends |

The reader lists the store on every call and reads complete records only, so
it works next to a live recorder in another process.

### Replica

A replica keeps a copy of a recorder's log in a store of its own, on another
node. It never produces rows or keyframes: it stores the recorder's and
replays the recorder's raw output with its engine, so it serves restores and
a live stream itself, and pages through a `Reader` on its store.

| Method | Does |
|---|---|
| `open(store)` | continues the copy in `store`, which may be empty |
| `cursor()` | how far it holds the log: its id, oldest and newest keyframe, bytes of the newest raw log, the history's generation and the bytes of its blocks and open tail |
| `sync()` | makes everything applied so far durable; a host acknowledges a cursor to the replica's source only after it |
| `apply(records, out)` | stores whole records and replays their raw output; clears `out` and fills `shared` and `signals` as the recorder did, `reply` stays empty |
| `restore(target, history_rows)` | as the recorder's; `Error::OtherEngine` while it does not replay |
| `engine()`, `replays()` | the engine version that took the newest keyframe, and whether that is this one, so the replica replays the log |
| `release(before_row)` | as the recorder's, on the replica's own store; it goes on following |
| `rows_held(cursor)`, `status()` | as the recorder's; `status()` is `None` while it does not replay |
| `records_since(cursor, max_bytes)` | feeds a replica of this replica |
| `position()`, `row_count()`, `history_start()`, `dims()`, `rows(range, target)`, `log()` | output bytes applied so far, rows held, the first history row, the size once a keyframe came, rows as `Reader::rows` gives them, the id of the log it holds |
| `annotations()`, `finished()` | the annotations as far as it holds the log, and the time the log ended once it holds the end |

The host asks the node the replica follows for `records_since(replica.cursor(),
max_bytes)` and applies the answer, until it is empty, after every call that
records something and whenever the replica connects again. The answer holds
at least one record and stops after about `max_bytes`; `Cursor` is
serializable. The history the replica lacks comes first, as the recorder
stores it: sealed blocks as they are, the open tail from where the replica's
ends, every image before the first block or tail that refers to it; then the
raw output and its keyframes. A replica's history is a byte copy of its
source's. When the log was compacted past the replica's newest keyframe, a
trim record drops the replica's old raw output and the copy continues at the
oldest keyframe left; when ED 3 started a new generation of the history, a
reset record starts the replica's anew and the generation's blocks follow.
The replica keeps the images. A cursor ahead of the log (`Error::Diverged`)
means the log lost records the replica holds, for example a torn tail after a
power loss.

A replica stores a log of any engine version. History, images and
annotations do not depend on the engine, so pages, annotations and further
replicas work all the same. It replays the raw output only from a keyframe
of its own engine version on, because another engine could make another
screen of it, and another engine's keyframe state may not even decode:
while the newest keyframe is of another engine, `apply` stores what comes
without live output, and `restore` answers `Error::OtherEngine`. A viewer
then attaches to the node that records the session. A recorder outlives
updates (a shell in a shim, a laptop that updates later than its hub), so a
hub always holds such logs.

A log keeps its id on every copy, so its rows and output positions mean the
same everywhere: a viewer may follow the live output of one node and page
the history of another that holds the same log. A replica holds one log. A
node asked for records by a cursor of another log, and a replica sent
records of another log, refuse them with `Error::OtherLog`, which names the
sender's log: the session's name was reused, as by a recorder that keeps its
log in memory and started anew. The host decides what follows, for example
a new replica in a new store.

### Attachments

Several participants can share one session. `Attachments` picks the
effective size and `TerminalInfo` among them, and holds the lease of the one
participant in control; any number of others only view. The host applies
`effective()` through `Recorder::resize` and `Recorder::set_terminal`, and
writes the input of `controller()` alone.

| `SizePolicy` | Size | `TerminalInfo` |
|---|---|---|
| `FirstAttached` (default, like screen) | the first attached terminal | the same terminal |
| `Latest` (like tmux) | the terminal active last (`attach`, `activity`) | the same terminal |
| `Smallest`, `Largest` | per-axis minimum or maximum over all terminals | the terminal active last |
| `Manual(dims)` | `dims`, also without terminals | the terminal active last, else the default |

`Manual` suits a host whose panes keep their size independent of attached
terminals, such as many tabs of one size of which only the active ones render.
Without participants the session runs headless: `effective()` gives the
`Manual` size or `None` (keep the last one), and the default `TerminalInfo`;
queries are still answered, and a clipboard read gets an empty clipboard
(`clipboard_reply(query, b"")`).

Control follows `ControlPolicy`: `FirstAttached` (default) gives it to a
participant that attaches while nobody controls, and to the participant
attached first when the controller detaches; `Granted` only through
`grant(id)`. `grant(id)` also takes control away from another participant,
which is the host's policy to allow; `release(id)` gives it up.

### Input

`Input` is what a participant sends: `Key(KeyEvent)`, `Mouse(MouseEvent)`,
`Paste(String)` or `Focus(bool)`, serializable for a transport.
`Recorder::encode_input(input, out)` appends the bytes the program expects
under its current modes, nothing when they give the input no encoding;
`Recorder::mouse_tracking()` says whether the program reports the mouse.

- Keys follow the kitty keyboard protocol: a `KeyEvent` holds the key (the
  character without shift, or a named key), the modifiers and locks, press,
  repeat or release, the text it types, and the shifted and US-layout keys
  for alternate key reports. All five progressive enhancement flags are
  honoured, per screen. Without them keys get kitty's legacy encoding,
  xterm's bytes with cursor key mode and newline mode, and kitty escape codes
  for combinations xterm cannot express. modifyOtherKeys is not encoded.
- Mouse events report presses, releases and motion as modes 9, 1000, 1002
  and 1003 ask, in the X10, UTF-8 (1005), urxvt (1015), SGR (1006) or
  SGR-pixel (1016) encoding. Without tracking, the wheel on the alternate
  screen becomes cursor keys under mode 1007.
- Pastes are bracketed under mode 2004, with any end marker in the text
  removed; otherwise newlines become carriage returns.
- Focus changes are reported under mode 1004. `Recorder::focus` records
  them.

### Target

What the receiving terminal understands. `Target::FULL` sends everything,
with images for kitty; `Target::NATIVE` is the same with kraxn's own image
records; `Target::BASIC` sends RGB as the nearest 256-colour index, every
underline as SGR 4, and no hyperlinks, kitty keyboard flags, titles, working
directory, user variables, palette or images.

Structs that may grow are `#[non_exhaustive]`: start from `Default` (or
`Target::FULL`/`Target::NATIVE`/`Target::BASIC`) and set fields.

### Store

`Store` is eight calls (`list`, `size`, `read_at`, `append`, `put`,
`truncate`, `remove`, `sync`) on `/`-separated names. `MemStore` keeps a log
in memory (clones share it); `DirStore`, in the crate `kraxn-fs`, keeps it
in a directory and is the only I/O of the library crates.

## Store layout

Positions are 20-digit zero-padded decimals; varints are LEB128, and signed
deltas zigzag-encoded, since host clocks may step back. Sealed history blocks
and keyframe states are zstd frames; raw output and images are stored as they
are.

| Object | Holds |
|---|---|
| `replay/<position>` | a keyframe, then the raw log from output position `position` on. The keyframe is `u32 LE` version (4) and engine (the recorder's engine version), the 16-byte log id, `u64 LE` position, `at_micros`, `next_row`, `history_start`, `placement_start`, the length of the annotations, the compressed and the plain length of the state, then the annotations (postcard: per key its value and `at_micros`), then the postcard engine state as one zstd frame. The raw log is records of `head: varint` (`payload len << 4 \| kind`; for a kind from 15 on, 15 in the head and the kind as a byte after it), `at: varint` (the absolute `at_micros` in the file's first record, the zigzag delta to the previous record's after it) and a payload; kind 1 output, 2 resize (`u16 LE cols, u16 LE rows`), 3 focus (`u8`), 4 image source read (`u8` 1 and the bytes, or `u8` 0 when it failed; before the output that read it), 5 terminal info (postcard `TerminalInfo`), 6 end (empty; the log's last record), 128 annotation (postcard key and value; optional) |
| `history` | `kraxn-h` and a 0 byte, `u32 LE` version (4), the 16-byte log id, then each `u64 LE` the base (the generation), where the first stored block starts in the history's offsets (the header's length unless a release dropped the blocks before it) and the origin (where that block starts: first row, first placement, `at_micros`, output position), then the sealed blocks. A block's offset is where it was written: the `history` object holds it at that offset less what a release dropped |
| `history.idx` | the base, then per block its offset in `history`, first row, first placement and `at_micros`, each `u64 LE` |
| `history.tail` | the open block: the base and its start, then its records, uncompressed |
| `images/<hash>.webp` | an image as lossless WebP, under the BLAKE3 hash of its width, height and RGBA pixels |

Stores of an older layout are not read.

The history holds rows, placements and image references in one stream of
records, in the order the engine produced them. A record is a varint length,
a kind byte and by kind: for a row (1) the signed `at_micros` delta to the
record before it, the signed delta of the time its text appeared to its own
`at_micros`, the delta of the output position it froze at to the row before
it, and its body; for a placement (2) the `at_micros` delta and the postcard
`Placement`; for an image reference (3) the 32-byte hash of an image the
store got, before the placements that show it. Row and placement ids count
up from the start of their block. A row body is a flags byte (bits 0-1 line
kind, 2 wrapped, 3 plain, 4 annotations, 5 image marks), then for a plain row
(no runs, or one run with default attributes) its text as varint length and
UTF-8, otherwise a run count and per run its attributes (a mask of the set
fields, the colours that are not default, the hyperlink) and its text, then
the annotations and image marks when flagged. Before compression a plain row
of 5 digits takes 7 bytes and its record 5 more.

Once the tail holds `block_bytes` it is sealed: appended to `history` as a
block (`u8` 0xb1, then as varints its start, the `at_micros` and position
after its records, its row and placement counts, its plain and compressed
length, then the tail's records as one zstd frame), its index entry appended,
and the tail started anew. The index repeats what the block headers hold: a
reader completes it from them, and opening writes it anew when it differs. A
page of rows is a binary search in the index, one read and one
decompression.

A raw record or history record whose length runs past the end of its object
is a torn tail, and so are the zeros a power loss can leave (a record or
block that starts with a 0 byte): readers stop there and the recorder cuts
it on open. A tail a crash in a seal left behind, which the new block holds,
is started anew. `DirStore` syncs a replaced object (`put`: keyframes, the
history when ED 3 rewrites it, images) before renaming it into place, so a
power loss never leaves one empty. Appends and truncates are durable after
`sync`, which the recorder and the replica call before every keyframe (so
a durable keyframe never counts rows a power loss took), `finish` calls,
and a replica's host before it acknowledges a cursor. Opening a log starts
a new raw log with a keyframe, and a new generation of the history when it
cut rows a crash left without their output, so a replica never takes what
follows for the continuation of what the crash lost. A resolution that no
output read yet is not sent to replicas: opening cuts it. Nothing else
limits a length, so records, rows and dimensions have no upper bound;
images do (see Limits).

Record kinds, of the raw log, the record stream and the history alike, fall
into classes by their number, so newer versions add kinds that older ones
pass on. Kinds 1 to 127 are required: a node that does not know one refuses
it (`Error::UnknownRecord` from a replica, `Corruption::UnknownKind` from a
store). Kinds 128 to 191 are optional: a reader skips one, and a replica
stores one of the raw log byte for byte, so it forwards it too; in the
history it travels inside its block or tail. Kinds 192 to 255 are optional
kinds of the record stream alone, which a replica skips.

Compaction runs after every keyframe: the replay files before the newest
keyframe that is at least `raw_rows` rows or `raw_bytes` bytes of output old
are removed.

ED 3 (`CSI 3 J`, which `clear` sends after ED 2) erases the history, as every
common terminal erases its scrollback: rows before the boundary are no longer
readable and restores never send them. The next keyframe records the
boundary; compaction then rewrites the history as a new generation under a
larger base: the rows from the boundary on, the placements from the lowest
one a screen still showed at the ED 3 on, and references to the images they
and the program's image ids need, which are the only images kept. The raw
output before the boundary goes as `raw_rows` and `raw_bytes` say, like any
raw output: replicas follow the log by it. Otherwise rows, placements and
images are removed only by a release.

### Release

`release(before_row)` drops the sealed history blocks wholly before the row
from the store it is called on, for example on a node that keeps its logs
in memory, once a replica elsewhere holds them. The open block is never
dropped, and neither is a block with a placement that a row from the first
kept block on shows, or that a screen still shows, so every kept row and
every row yet to freeze draws its images. A recorder also removes the
images only the dropped blocks referred to, unless the screen still shows
them or a program may place them by id; sent again, such an image is
stored again. A replica keeps its images, since its source may place one
again without sending it; one that does not replay keeps every block with
a placement, as it cannot know what its screen shows. Raw output and
keyframes keep following `raw_rows` and `raw_bytes`.

A release is local: no record tells the other copies, which keep what they
hold. The `history` object is written anew without the dropped blocks, but
every offset stays what it was, so cursors and the index stay valid and a
replica whose cursor lies past the dropped blocks goes on following. A
replica whose cursor lies before them gets `Error::Released { first_row }`
and catches up from another copy; an empty replica gets what is left, with
every image the store holds. `history_start()` reports the
first row a store holds. `rows_held(cursor)` says up to which row a release
leaves a replica at `cursor` following: `kraxn-weida` reports it with every
acknowledgement of a replica.

### Record stream

What `records_since` sends: records framed as in the raw log. The raw kinds
1 to 5 travel as their file holds them, so their `at` is relative to the
record before them in that file; the others have `at` 0:

| Kind | Payload |
|---|---|
| 8 keyframe | a keyframe as stored; its raw log follows |
| 9 block | a sealed history block as stored |
| 10 tail | `u64 LE` offset in the history's tail, then the tail from there: whole records, after its header when the offset is 0 |
| 11 image | the 32-byte hash, then the WebP bytes, of an image the next block or tail refers to; an image compaction removed is left out |
| 12 trim | `u64 LE` output position: keyframes and raw output before it are gone |
| 13 reset | the header of a new generation of the history; its blocks and tail follow |
| 192 from | the postcard `Cursor` the page continues, first in every page: a replica at another cursor refuses it with `Error::InvalidRecords`, unless the page starts from nothing; optional, so an older replica skips it |

## Limits

- iTerm2 file downloads (without `inline=1`) are dropped. Sixel raster
  attributes are ignored. A sixel under DECSDM clears a live terminal's
  pending wrap.
- Kitty animation, Unicode placeholders and relative placements are refused
  with `EINVAL`; sub-cell offsets (`X`, `Y`) are dropped. An image placed
  with `a=T` but no id cannot be referred to later.
- A chunked kitty upload ends at any output that is not one of its chunks:
  a later chunk starts nothing.
- REP repeats the last printed character, which no sequence restores: in a
  terminal restored right before it, a REP repeats nothing. Keyframes keep
  it, so replicas replay it as the recorder did.
- Rows are not reflowed. A resize cuts or pads them; history rows from a wider
  screen wrap again in a narrower terminal.
- Raw output is counted against rows and bytes: a full-screen program that
  produces no rows keeps the last `raw_bytes` of it, and a keyframe interval
  or two more.
- XTSAVE and XTRESTORE skip the screen modes 6, 47, 69, 1047, 1048 and 1049.
- The wrap flag of the last row of a screen with fewer than 3 rows is not
  restored: producing it would need a scroll.
- Sequences the engine does not model pass through live and are absent after
  a restore.
- PTY output cannot make the engine grow without bound. Over a limit it
  degrades the way it treats input it does not understand, without an error:
  - An image has at most 16,384 pixels on a side and 64 Mi pixels (8192 x
    8192). A larger one, or zlib data that inflates past that, is an image
    that does not decode: kitty answers `EINVAL`, iTerm2 files and sixels are
    dropped.
  - A sequence longer than the base64 of the largest image (about 342 MiB) is
    dropped from there up to its terminator; a chunked kitty upload past that
    size fails with `EINVAL` when it ends.
  - The title stack keeps 10 entries, the kitty keyboard stack 128 per
    screen, a line 64 OSC 133 marks and 64 image rows; a push past it drops
    the oldest.
  - An OSC that sets a title, the working directory, a hyperlink, a colour
    or a user variable carries at most 4 KiB; a longer one is dropped whole.
  - A cell holds at most 128 bytes of text; combining marks past it are
    dropped.
  - A placement covers at most 1,024 rows, and its rows stop at the last line
    below a scroll region, where a line feed goes nowhere.
  - Sixel data that sets more than 4 times its image's pixels is dropped.
  - XTGETTCAP answers 64 names of at most 64 bytes; replies echo only what
    the engine parsed, never bytes of the query.
  - 1,024 user variable names are kept; a new name past that still signals.
  - 4,096 program image ids are kept; past that the smallest id that no
    placement on a screen shows is forgotten.
