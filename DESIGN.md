# kraxn design

kraxn is a library for software that runs programs on a PTY in one place
and shows them elsewhere: a CI runner whose jobs are watched from an editor,
a multiplexer whose panes outlive their windows. It decouples the PTY from
its terminals in space (another process, another machine), in time (attach
late, page back through everything), and in number (zero, one or many
terminals). zeughaus is its first user; nothing in the library knows about
zeughaus. The name is Bavarian: a Kraxn is the frame a load is carried on.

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
(kitty, iTerm2, sixel) is replaced by kraxn's images. Each chunk carries
its output position. The library queues nothing for a slow viewer: the host
drops it, and it joins again with a restore at a newer position. UI state
(alternate screen, mouse and keyboard modes) exists only in the live stream
and in restores.

### Log

What an endless terminal would show. Every row that leaves the primary
screen is frozen and compacted, so overwritten content is gone (a progress
bar's redraws leave one row); when the log ends, the lines left on the
primary screen freeze too, so a finished log reads whole from its rows.
Rows, placements and references to images form one history, sealed into
zstd-compressed blocks behind an index, so a page of rows is one read.
Keyframes, and the raw records since the oldest kept keyframe, make an
exact restore possible. The alternate screen never enters the log.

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

- **native**: kraxn's own image records (images by hash, placements by id
  with the rows they show), as APC sequences other terminals ignore.
  `iced_kraxn` draws them.
- **adapter**: re-encoded into a protocol the terminal understands: kitty
  today, others when needed.

Every stream, restore and page carries native records. An `Adapter` per
viewer, on the node that serves it, turns them into the viewer's form.

## Crates

| Crate | Holds | I/O |
|---|---|---|
| `kraxn` | engine, compaction, log format, restore encoding, signals, size policy, replica, input encoding and lease, image records and adapters | none: no files, sockets, clocks, threads, processes or async runtime |
| `kraxn-fs` | `DirStore`: a log in a directory | `std::fs` only |
| `iced_kraxn` | iced widget drawn as one wgpu primitive in the host's font: live screen on alacritty_terminal, paged history, finished logs, images; what the user does as actions for the host | none of its own; pages through a `History`: a `Reader`, or rows asked of a server |
| `kraxn-weida` | transport between recorder, replica and viewers over weida (crates.io, `0.1.0-alpha.21`): sessions, participants and their lease, viewers' adapters, replication with relayed participants; clients open streams through a `Dial`, and a host that routes streams itself hands them to a detached server | network, opinionated |
| `examples/alacritty` | host: PTY, clock, window, in one process or as a runner, a replica server and viewers | everything |

## Boundary of the core

In: PTY bytes, time as `at_micros`, participant events, and records from
another node. Out: live bytes, log records, bytes for the PTY, and signals.
Not in the core: sockets, files beyond the `Store` trait, processes, clocks,
async runtimes, authentication, rendering. Retention is not in the core
either: what to keep and for how long is the host's decision, which it
applies by deleting a whole log or by releasing the start of one. The
library never removes rows on its own.

## A network of nodes

The roles above are meant to carry a network in which every node may sit on
another machine, behind NAT, live only as long as its process, or be offline
for days, without the formats changing under it again. In roles rather than
products:

- A **dial-only node** (a laptop at work) runs programs. Its recorders keep
  their logs in memory. It reaches the others only by dialling out and
  serves its sessions over that connection: weida's relay for dial-only
  peers carries QUIC and TLS end to end and only forwards datagrams.
- A **hub** (a server) relays and keeps an **archive**: a replica of every
  session of the nodes it trusts, in a directory, for as long as its host
  wants. Once the archive has acknowledged part of a log, the dial-only
  node may release it.
- A **viewer** lists the sessions of every node it reaches, attaches live
  to the node that records a session, and pages its history from whichever
  copy holds it: rows and positions mean the same on every copy of a log.
- Nodes of different versions meet: a laptop updated on Monday replicates
  to a hub updated on Friday.

```mermaid
flowchart LR
  subgraph D[dial-only node]
    P[PTY] <--> R[Recorder in memory]
  end
  subgraph H[hub]
    A[Archive replica in a directory]
  end
  R -- log records --> A
  A -- acknowledged cursor --> R
  V[Viewer] -- live, input: end to end through the relay --> R
  V -- catalog, pages --> A
```

**Control does not hop by default.** Input reaches a recorder from a viewer
that the recorder's node authenticated itself, through the relay. A replica
relays its participants' input only when the recorder's node grants that
replica control explicitly, which hands the decision to the replica's host.

Left to the host and to weida: dialling and relaying, certificates and their
trust (pinned keys or chains to the host's anchors), which peer may do what,
which sessions to archive and for how long, what a dial-only node drops when
it is offline longer than its memory lasts, and everything that is no
terminal session (commands without a PTY, port forwarding, file transfer).

## Roadmap

Each step is a plan of its own, in this order. Nothing is published before
the second stage is done; zeughaus adopting kraxn is part of it.

### Stage 1: the roles (done)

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
3. **Native images.** The live stream and pages carry kraxn's image
   records. `iced_kraxn` draws them instead of kitty placeholders, and
   kitty becomes an adapter chosen per `Target`.
   - The stream is native everywhere. An adapter runs on the node that
     serves the viewer, never once per target on the recorder.
4. **`kraxn-weida`.** Live stream, pages, restores, records and input over
   weida, in this repository.
   - It decides no access itself: it hands the peer's weida identity to a
     host callback, which says whether the peer may view or control.
5. **Decoupled example.** A runner, a server and a viewer as three
   processes.

### Stage 2: ready for a network of nodes

Makes the network above possible. Every step that changes a format comes
before the freeze at its end.

1. **Formats that grow (done).** Every later step adds records or
   messages; after this one, adding them breaks no older node.
   - Record kinds fall into classes by their number: required kinds (1 to
     127), which a node that does not know one refuses; optional kinds of
     the raw log (128 to 191), which a replica stores and forwards byte for
     byte and a reader skips; optional kinds of the stream alone (192 to
     255), which a replica skips. The history's kinds follow the same split
     at 128 and travel inside their blocks.
   - `kraxn-weida` opens every stream with a hello naming its protocol
     version, answered with the server's, and goes on in the older one.
     A message's kind is its variant's index, kinds are only appended, and
     a receiver skips a frame it cannot decode; nested messages travel
     encoded, so the frame around one decodes even when it does not.
2. **Log identity (done).** `Recorder::create` takes a 128-bit log id from
   the host, as it takes time; the history header, every keyframe and the
   `Cursor` carry it, and restores name it.
   - A replica refuses another log's records (`Error::OtherLog`) instead of
     splicing them when a session name is reused, as on a node whose
     recorders live in memory and start again after a reboot. A
     `kraxn-weida` server tells such a replica why it stops
     (`Down::Refused`), and following ends with the error.
   - Positions and rows are those of a log id on every copy, so a viewer
     may be live on one node and page from another.
3. **Annotations and the end (done).** Host data travels with the log, and
   a copy describes itself without files beside it.
   - `Recorder::annotate(at_micros, key, value)` records an optional record:
     the command, the directory it started in, the host, labels, the exit
     status. UTF-8 keys and values, an empty value removes the key, no key
     is reserved. Every keyframe carries them as they stand, beside the
     state and readable without the engine, so readers and replicas give
     the latest value per key after any compaction. They are not signals,
     and a restore never replays them.
   - `Recorder::finish(at_micros)` ends the log: a last keyframe, the tail
     sealed, an end record. A replica that applied it knows nothing follows;
     a recorder refuses to record more, also after reopening.
4. **Copies across engine versions (done).** A replica stores records of
   any engine version: the history, images and annotations do not depend on
   the engine. Only replaying raw output, for restores and live output,
   needs the recorder's engine; a replica without it serves pages,
   annotations and further replicas, and its `restore` answers
   `Error::OtherEngine`. The rule that a replica refuses another engine
   becomes: it never replays one, and it replays from the next keyframe of
   its own engine on. Recorders outlive updates (a shell in a shim), so
   this is the normal case on a hub, not an exception.
   - A `kraxn-weida` server refuses a viewer it cannot replay for
     (`Refusal::OtherEngine`), and a replica that stops replaying ends its
     viewers the same way; they attach to the recording node instead.
   - Formats are not migrated yet: a store of an older format is not read.
     A migration that reads old stores and writes the current format comes
     when the first store must survive a format change.
5. **Release (done).** `release(before_row)` on a recorder or a replica
   drops the sealed history blocks wholly before the row; raw output keeps
   following `raw_rows`. A block with a placement a kept row or a screen
   shows stays, so kept rows draw their images. A recorder removes the
   images only the dropped blocks used; a replica keeps its images.
   - Release is local and never a record: other copies keep what they hold.
     Offsets stay what they were, so their cursors stay valid: the history
     header says where the stored blocks start.
   - Readers report the first row they still hold (`history_start`). A
     replica whose cursor lies before it gets `Error::Released`
     (`Refusal::Released` over `kraxn-weida`) and catches up from another
     copy; an empty replica gets what is left, with the images it needs.
6. **Catalog and acknowledgement (done).** In `kraxn-weida`:
   - `CATALOG_PATH` lists the sessions a peer may see, then their changes
     (`Down::Session`, `Down::Listed`, `Down::Withdrawn`): name, log id,
     annotations, size, title, working directory, user variables, progress,
     whether someone controls it, whether it ended. Replicas serve it too,
     from their replay; a replica that does not replay lists no status.
   - `Authorize` learns what is asked (`Asked::List`, `View`, `Replicate`).
   - A replica acknowledges the cursor its store holds when it connects and
     whenever its sealed history or end grows. The session reports it to
     the host as `Event::Replicated` with `rows_held`, the row before which
     a release leaves that replica following, and whether the replica holds
     the end; the host's policy calls `release`.
7. **zeughaus adopts kraxn.** The network above is zeughaus's to build, not
   the example's: a persisted, relayed session is what a CI job needs, and
   a desktop terminal gains little from it. The example stays a terminal in
   one process or three. zeughaus is the stage's acceptance test: runners
   record job PTYs in memory and dial out, the hub follows them into a
   directory and acknowledges, and the runners release what it holds.
   What zeughaus finds missing comes back here before the freeze:
   - Streams through the host's own routes: a client opens them through a
     `Dial`, which a weida `Requester` implements, and a server without a
     listener (`Server::detached`) serves a stream the host hands over
     (`Server::serve_stream`) with the access the host decided.
   - Viewers ask for their access: one that only watches never holds the
     lease, even where the server would grant control.
   - The end freezes the final screen: `Recorder::finish` turns the lines
     of the primary screen from the top down to the last non-blank line or
     the cursor line into rows, as if they scrolled off, and every copy
     does the same when it replays the end record. A finished log reads
     whole from its history, without a screen.
   - Rows know when their text appeared: a row record carries the time
     output first wrote to its line (`RowRecord::first_at_micros`) beside
     the time it froze, so a job's log lines get the time they were
     printed, not the time they scrolled off.
   - Raw output has a byte bound beside its row bound
     (`Options::raw_bytes`, 64 MiB by default), so a full-screen program
     that makes no rows cannot grow a recorder that keeps its log in
     memory without end.
   - `iced_kraxn` is a widget drawn by a wgpu pipeline, in the host's font:
     what the user does leaves as actions the host routes (input for the
     recorder, scrolling, the size the pane wants with its cell size,
     copying, links, taking and giving up the lease), and a finished log
     shows from its history alone, following its last row.
8. **Freeze and publish.** Format and protocol version 1, on crates.io,
   once zeughaus runs on them. Later changes follow step 1's rules, or bump
   a version that older nodes refuse by name. From here on a format bump
   brings a migration that reads the previous format and writes the current
   one, so the stores of running shims survive an update.
