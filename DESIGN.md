# gmerkt design

gmerkt is a library for software that runs programs on a PTY in one place
and shows them elsewhere: a CI runner whose jobs are watched from an editor,
a multiplexer whose panes outlive their windows. It decouples the PTY from
its terminals in space (another process, another machine), in time (attach
late, page back through everything), and in number (zero, one or many
terminals). zeughaus is its first user; nothing in the library knows about
zeughaus. "gmerkt" is a working name.

## Roles

- **Recorder**: lives next to the PTY. It holds the only engine of truth. It
  turns PTY output into a live stream, a log and signals. It answers every
  query itself and turns the participants' input into PTY bytes.
- **Replica**: holds a copy of a recorder's log, received as log records,
  and serves pages, restores and a live stream to its viewers. It never
  produces rows or keyframes. To restore and to derive live bytes, it
  replays the recorder's raw records from the recorder's keyframes, with the
  same code a reader uses. A replica can feed another replica.
- **Viewer**: draws. It joins with a restore, follows the live stream, and
  pages history from the node it is attached to. It sends its input and its
  size back.

```mermaid
flowchart LR
  PTY <--> R[Recorder]
  R -- log records --> S[Replica]
  R -- live, pages, restore --> V1[Viewer]
  S -- live, pages, restore --> V2[Viewer]
  V1 -- input, size --> R
  V2 -- input, size --> S
  S -- input, size --> R
```

## Products of a session

### Live stream

VT bytes, mostly the PTY's own. Queries are answered and removed. The bell,
notifications and clipboard sequences become signals. Every image protocol
(kitty, iTerm2, sixel) is replaced by gmerkt's images. Each chunk carries
its output position. The library queues nothing for a slow viewer: the host
drops it, and it joins again with a restore at a newer position. UI state
(alternate screen, mouse and keyboard modes) exists only in the live stream
and in restores.

### Log

What an endless terminal would show. Every row that leaves the primary
screen is frozen and compacted, so overwritten content is gone (a progress
bar's redraws leave one row). Rows, placements and references to images
form one history, sealed into zstd-compressed blocks behind an index, so a
page of rows is one read. Keyframes, and the raw records since the oldest
kept keyframe, make an exact restore possible. The alternate screen never
enters the log.

Every coordinate only grows, so any node can say "from here on". A replica
says it with a `Cursor`: its oldest and newest keyframe, the bytes of the
newest keyframe's raw log, and the history's generation and the bytes of
its blocks and open tail. The log grows by appends; only a torn tail is cut
locally, old keyframes with their raw logs and images an erased history
leaves unused are removed whole, and ED 3 rewrites the history as a new
generation. The log travels as one stream of records: what a cursor lacks
of the history first, blocks byte for byte with the images they refer to,
then raw output and keyframes, and a trim record when compaction removed
what the replica still holds, or a reset record when ED 3 started a new
generation.

### Signals

Side effects that reach the host even when no terminal is shown: title,
working directory, user variables, progress, bell, notifications, and
clipboard writes and reads. A restore never replays them.

## Input and participants

Participants send semantic events: key (key, modifiers, text), paste, mouse,
focus, size and cell metrics. The recorder encodes them with the modes its
engine holds: cursor keys, keypad, kitty keyboard flags, mouse modes and
encodings, bracketed paste, focus reporting. A viewer never needs those
modes. Exactly one participant controls the session, the holder of the
lease, and only its keys, mouse and paste reach the PTY. Any number of
others view. Size and `TerminalInfo` follow the `SizePolicy` over the
attached participants. With no participant, the session runs headless: the
size from `SizePolicy::Manual` or the last effective size, the default
`TerminalInfo`, queries still answered. A clipboard read goes to the
controller only; without one it is answered with an empty clipboard.

## Images

Images are decoded from kitty graphics, iTerm2 inline files and sixels, and
stored once as lossless WebP under the hash of their pixels. Each placement
is stored once beside the rows, and rows carry only marks, so any block of
rows draws exactly its part of an image. How a viewer gets them depends on
its `Target`:

- **native**: gmerkt's own image records (images by hash, placements by id
  with the rows they show), as APC sequences other terminals ignore.
  `iced_gmerkt` draws them.
- **adapter**: re-encoded into a protocol the terminal understands: kitty
  today, others when needed.

Every stream, restore and page carries native records. An `Adapter` per
viewer, on the node that serves it, turns them into the viewer's form.

## Crates

| Crate | Holds | I/O |
|---|---|---|
| `gmerkt` | engine, compaction, log format, restore encoding, signals, size policy, replica, input encoding and lease, image records and adapters | none: no files, sockets, clocks, threads, processes or async runtime |
| `gmerkt-fs` | `DirStore`: a log in a directory | `std::fs` only |
| `iced_gmerkt` | iced widget: live screen on alacritty_terminal, paged history, images | none of its own; pages through a `History`: a `Reader`, or rows asked of a server |
| `gmerkt-weida` | transport between recorder, replica and viewers over weida (crates.io, `0.1.0-alpha.17`): sessions, participants and their lease, viewers' adapters, replication with relayed participants | network, opinionated |
| `examples/alacritty` | host: PTY, clock, window, in one process or as a runner, a replica server and viewers | everything |

## Boundary of the core

In: PTY bytes, time as `at_micros`, participant events, and records from
another node. Out: live bytes, log records, bytes for the PTY, and signals.
Not in the core: sockets, files beyond the `Store` trait, processes, clocks,
async runtimes, authentication, rendering. Retention is not in the core
either: deleting a whole log, for example after a replica has confirmed it,
is the host's decision. The library never removes rows.

## Roadmap

Each step is a plan of its own, in this order. The project is finished when
the five steps are done; adopting it in zeughaus is not part of it. Nothing
is published before then, and the name stays "gmerkt" until a better one
comes up.

1. **Log as records, Replica.** An append-only record stream: the recorder
   emits it, a replica applies it, serves the `Reader` API and a live
   stream, and resumes by position. A replica can feed a replica.
   - The new layout breaks the format: stores of the old layout are not
     read and not migrated.
   - Records carry the engine version. A replica with another version
     refuses them, because its restores would differ from the recorder's.
   - Dropping old raw output is a trim record ("raw output before position
     P is gone") that replicas apply too, so a replica stays an exact copy.
   - Images travel inside the stream, once per hash, so a replica is
     complete without a channel back to the recorder.
2. **Input and participants.** Semantic input types, encoding in the core,
   the lease, headless defaults. Key encoding moves out of the example.
   - The library offers grant, release and take-over of the lease; the host
     sets the policy. By default the first participant gets control, and
     others may take it explicitly.
   - Key events follow the full kitty keyboard model: press, repeat,
     release, alternate keys. Legacy encodings are derived from it.
3. **Native images.** The live stream and pages carry gmerkt's image
   records. `iced_gmerkt` draws them instead of kitty placeholders, and
   kitty becomes an adapter chosen per `Target`.
   - The stream is native everywhere. An adapter runs on the node that
     serves the viewer, never once per target on the recorder.
4. **`gmerkt-weida`.** Live stream, pages, restores, records and input over
   weida, in this repository.
   - It decides no access itself: it hands the peer's weida identity to a
     host callback, which says whether the peer may view or control.
5. **Decoupled example.** A runner, a server and a viewer as three
   processes.
