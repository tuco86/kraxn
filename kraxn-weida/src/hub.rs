//! A session's participants: who controls it, which size it has, and what
//! each viewer is owed. No I/O: frames go into channels whose other ends the
//! connection tasks drain.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;

use kraxn::{
    Adapter, Attachments, Cursor, Dimensions, Input, LogId, SizePolicy, Target, TerminalInfo,
    clipboard_reply,
};
use tokio::sync::mpsc;
use weida::PeerIdentity;

use crate::wire::{self, Access, Down, Relay, Up};

/// Frames a viewer may lag behind before it is dropped.
pub(crate) const OUTBOX: usize = 1024;

/// Clipboard reads a participant may leave unanswered; past it the oldest
/// gets an empty clipboard.
const CLIPBOARD_READS: usize = 16;

/// Whether a participant's size may count: within `Dimensions::MAX`, with
/// cells of at least a pixel.
fn valid(dims: Dimensions, info: &TerminalInfo) -> bool {
    dims.is_valid() && info.cell_width > 0 && info.cell_height > 0
}

/// What the host of a session does for its participants. New variants may
/// come in minor versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// Input from the participant in control, for `Recorder::encode_input`.
    Input(Input),
    /// The size and terminal info the participants ask for; `None` keeps
    /// the size (the session runs headless).
    Size(Option<Dimensions>, TerminalInfo),
    /// Bytes for the PTY: the answer to a clipboard read.
    Reply(Vec<u8>),
    /// Replica `peer` (`None` for an anonymous or in-process one)
    /// acknowledged that its store holds the log up to `cursor`, made
    /// durable, and its end when `ended`: the rows before `rows` sit in
    /// sealed blocks it holds, so `release(rows)` drops nothing it lacks.
    /// Whether to release is the host's policy, and it rests on trust in
    /// `peer`: a peer may claim any cursor the log holds without holding
    /// it, so release only for peers that archive, never for any that may
    /// replicate.
    Replicated {
        peer: Option<PeerIdentity>,
        cursor: Cursor,
        rows: u64,
        ended: bool,
    },
}

/// Where a participant's frames go.
pub(crate) enum Route {
    /// A viewer's own stream.
    Viewer(mpsc::Sender<Down>),
    /// A replica relays the participant: frames go to it on the replica's
    /// stream, under the replica's id for it.
    Relay { to: mpsc::Sender<Down>, remote: u64 },
}

struct Participant {
    access: Access,
    route: Route,
    /// A viewer's adapter; `None` for a participant without output.
    adapter: Option<Adapter>,
    /// Live output from this output position on; `None` before its restore.
    since: Option<u64>,
}

pub(crate) struct Hub {
    participants: BTreeMap<u64, Participant>,
    next: u64,
    attachments: Attachments,
    /// A clock of its own for `Attachments`: only the order of events counts.
    tick: u64,
    size: Option<(Option<Dimensions>, TerminalInfo)>,
    controller: Option<u64>,
    /// Clipboard reads asked of a participant, oldest first.
    clipboard: VecDeque<(u64, Vec<u8>)>,
    /// On a replica's node, where its participants go upstream; the
    /// recorder's node decides control and size.
    upstream: Option<mpsc::UnboundedSender<Relay>>,
}

impl Hub {
    pub fn new(policy: SizePolicy, upstream: Option<mpsc::UnboundedSender<Relay>>) -> Hub {
        Hub {
            participants: BTreeMap::new(),
            next: 1,
            attachments: Attachments::new(policy),
            tick: 0,
            size: None,
            controller: None,
            clipboard: VecDeque::new(),
            upstream,
        }
    }

    fn tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Adds a participant; a viewer's `target` gives it an adapter. Returns
    /// its id.
    pub fn join(
        &mut self,
        access: Access,
        route: Route,
        target: Option<&Target>,
        size: Option<(Dimensions, TerminalInfo)>,
        events: &mut Vec<Event>,
    ) -> u64 {
        let size = size.filter(|(dims, info)| valid(*dims, info));
        let id = self.next;
        self.next += 1;
        self.participants.insert(
            id,
            Participant {
                access,
                route,
                adapter: target.map(Adapter::new),
                since: None,
            },
        );
        if let Some(upstream) = &self.upstream {
            let _ = upstream.send(Relay::Join {
                participant: id,
                access,
                size: size.clone(),
            });
            return id;
        }
        if let Some((dims, info)) = size {
            let at = self.tick();
            self.attachments.attach(id, dims, info, at);
        }
        if self.controller.is_none() && access == Access::Control {
            self.set_controller(Some(id), events);
        }
        self.sizes(events);
        id
    }

    /// Starts a viewer's output with its restore (`bytes` for `dims`, after
    /// which the raw output of `log` continues at `position`); live output
    /// follows from output position `since`, the log holding history `rows`.
    pub fn start(
        &mut self,
        id: u64,
        restore: (&[u8], Dimensions, u64, LogId),
        since: u64,
        rows: Range<u64>,
        events: &mut Vec<Event>,
    ) {
        let Some(p) = self.participants.get_mut(&id) else {
            return;
        };
        let (raw, dims, position, log) = restore;
        let mut bytes = Vec::new();
        if let Some(adapter) = &mut p.adapter {
            adapter.adapt(raw, &mut bytes);
        }
        p.since = Some(since);
        let down = Down::Restore {
            bytes,
            dims,
            position,
            rows,
            log,
        };
        let controls = self.controller == Some(id);
        self.send(id, down, events);
        if controls {
            self.send(id, Down::Control(true), events);
        }
    }

    /// Live output of the call that started at output position `from`, to
    /// every viewer whose restore came before it; the log holds history
    /// `rows` after it. A viewer whose outbox is full is dropped.
    pub fn output(&mut self, from: u64, shared: &[u8], rows: Range<u64>, events: &mut Vec<Event>) {
        let mut lagged = Vec::new();
        for (&id, p) in &mut self.participants {
            let (Some(since), Some(adapter), Route::Viewer(to)) =
                (p.since, &mut p.adapter, &p.route)
            else {
                continue;
            };
            if from < since {
                continue;
            }
            let mut bytes = Vec::new();
            adapter.adapt(shared, &mut bytes);
            let rows = rows.clone();
            if to.try_send(Down::Live { bytes, rows }).is_err() {
                lagged.push(id);
            }
        }
        for id in lagged {
            self.leave(id, events);
        }
    }

    /// The session's new size, to every started viewer.
    pub fn resized(&mut self, dims: Dimensions, events: &mut Vec<Event>) {
        let mut lagged = Vec::new();
        for (&id, p) in &self.participants {
            if let (Some(_), Route::Viewer(to)) = (p.since, &p.route)
                && to.try_send(Down::Resize(dims)).is_err()
            {
                lagged.push(id);
            }
        }
        for id in lagged {
            self.leave(id, events);
        }
    }

    /// A frame for one participant, wherever it is. A participant whose
    /// outbox is full leaves; a viewer joins again for a restore.
    pub fn send(&mut self, id: u64, down: Down, events: &mut Vec<Event>) {
        let Some(p) = self.participants.get(&id) else {
            return;
        };
        let sent = match &p.route {
            Route::Viewer(to) => to.try_send(down).is_ok(),
            Route::Relay { to, remote } => to
                .try_send(Down::To {
                    participant: *remote,
                    down: wire::body(&down),
                })
                .is_ok(),
        };
        if !sent {
            self.leave(id, events);
        }
    }

    /// Ends every viewer with `down`, a `Down::Refused`: what they show can
    /// no longer follow the session.
    pub fn end_viewers(&mut self, down: &Down, events: &mut Vec<Event>) {
        let viewers: Vec<u64> = self
            .participants
            .iter()
            .filter(|(_, p)| p.adapter.is_some())
            .map(|(&id, _)| id)
            .collect();
        for id in viewers {
            self.send(id, down.clone(), events);
            self.leave(id, events);
        }
    }

    pub fn up(&mut self, id: u64, up: Up, events: &mut Vec<Event>) {
        let Some(access) = self.participants.get(&id).map(|p| p.access) else {
            return;
        };
        if let Some(upstream) = &self.upstream {
            let _ = upstream.send(Relay::Up {
                participant: id,
                up: wire::body(&up),
            });
            return;
        }
        match up {
            Up::Input(input) => {
                if self.controller == Some(id) {
                    let at = self.tick();
                    self.attachments.activity(id, at);
                    events.push(Event::Input(input));
                    self.sizes(events);
                }
            }
            Up::Size(dims, info) => {
                if valid(dims, &info) {
                    let at = self.tick();
                    self.attachments.attach(id, dims, info, at);
                    self.sizes(events);
                }
            }
            Up::TakeControl => {
                if access == Access::Control {
                    self.set_controller(Some(id), events);
                }
            }
            Up::ReleaseControl => {
                if self.controller == Some(id) {
                    self.set_controller(None, events);
                }
            }
            Up::ClipboardReply(bytes) => {
                if let Some(k) = self.clipboard.iter().position(|(asked, _)| *asked == id) {
                    self.clipboard.remove(k);
                    events.push(Event::Reply(bytes));
                }
            }
            // Answered by the connection from the session's log.
            Up::Rows { .. } => {}
        }
    }

    pub fn leave(&mut self, id: u64, events: &mut Vec<Event>) {
        if self.participants.remove(&id).is_none() {
            return;
        }
        if let Some(upstream) = &self.upstream {
            let _ = upstream.send(Relay::Leave { participant: id });
            return;
        }
        self.attachments.detach(id);
        // Reads asked of it get an empty clipboard.
        let (asked, kept): (Vec<_>, Vec<_>) = self.clipboard.drain(..).partition(|(a, _)| *a == id);
        self.clipboard = kept.into();
        for (_, query) in asked {
            events.push(Event::Reply(clipboard_reply(&query, b"")));
        }
        if self.controller == Some(id) {
            // Back to the participant that joined first and may control.
            let next = self
                .participants
                .iter()
                .find(|(_, p)| p.access == Access::Control)
                .map(|(&id, _)| id);
            self.controller = None;
            self.set_controller(next, events);
        }
        self.sizes(events);
    }

    /// A program reads the clipboard: the participant in control answers,
    /// or an empty clipboard does. Past `CLIPBOARD_READS` unanswered reads
    /// the oldest gets an empty clipboard.
    pub fn clipboard_read(&mut self, query: &[u8], events: &mut Vec<Event>) {
        match self.controller {
            Some(id) => {
                if self.clipboard.len() >= CLIPBOARD_READS
                    && let Some((_, oldest)) = self.clipboard.pop_front()
                {
                    events.push(Event::Reply(clipboard_reply(&oldest, b"")));
                }
                self.clipboard.push_back((id, query.to_vec()));
                self.send(id, Down::ClipboardRead(query.to_vec()), events);
            }
            None => events.push(Event::Reply(clipboard_reply(query, b""))),
        }
    }

    /// A program wrote the clipboard: the participant in control gets the
    /// sequence; without one the write goes nowhere.
    pub fn clipboard_write(&mut self, sequence: &[u8], events: &mut Vec<Event>) {
        if let Some(id) = self.controller {
            self.send(id, Down::ClipboardWrite(sequence.to_vec()), events);
        }
    }

    /// A program asked for a desktop notification: every started viewer
    /// gets it, relayed ones included.
    pub fn notify(&mut self, title: &str, body: &str, events: &mut Vec<Event>) {
        // Sending may drop a participant: collect first.
        let started: Vec<u64> = self
            .participants
            .iter()
            .filter(|(_, p)| p.since.is_some() || p.adapter.is_none())
            .map(|(&id, _)| id)
            .collect();
        for id in started {
            let down = Down::Notification {
                title: title.to_owned(),
                body: body.to_owned(),
            };
            self.send(id, down, events);
        }
    }

    /// Whether a participant controls the session; a replica's node does
    /// not know.
    pub fn controlled(&self) -> bool {
        self.controller.is_some()
    }

    /// Hands control to `next`. The controller changes before anyone is
    /// told, so one that leaves on the way leaves as what it now is.
    fn set_controller(&mut self, next: Option<u64>, events: &mut Vec<Event>) {
        if next == self.controller {
            return;
        }
        let old = std::mem::replace(&mut self.controller, next);
        if let Some(old) = old {
            self.send(old, Down::Control(false), events);
        }
        if let Some(new) = next {
            // A viewer learns it after its restore.
            let started = self
                .participants
                .get(&new)
                .is_some_and(|p| p.since.is_some() || p.adapter.is_none());
            if started && self.controller == Some(new) {
                self.send(new, Down::Control(true), events);
            }
        }
    }

    /// Reports the size the participants ask for when it changed.
    fn sizes(&mut self, events: &mut Vec<Event>) {
        let now = self.attachments.effective();
        if self.size.as_ref() != Some(&now) {
            self.size = Some(now.clone());
            events.push(Event::Size(now.0, now.1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kraxn::{Key, KeyEvent, Modifiers};

    fn dims(cols: u16, rows: u16) -> Dimensions {
        Dimensions { cols, rows }
    }

    fn key() -> Up {
        Up::Input(Input::Key(KeyEvent::new(Key::Char('x'), Modifiers::NONE)))
    }

    /// A viewer joined and started; its outbox.
    fn viewer(
        hub: &mut Hub,
        access: Access,
        events: &mut Vec<Event>,
    ) -> (u64, mpsc::Receiver<Down>) {
        let (tx, rx) = mpsc::channel(4);
        let size = Some((dims(80, 24), TerminalInfo::default()));
        let id = hub.join(
            access,
            Route::Viewer(tx),
            Some(&Target::NATIVE),
            size,
            events,
        );
        hub.start(
            id,
            (b"screen", dims(80, 24), 10, LogId::default()),
            10,
            0..0,
            events,
        );
        (id, rx)
    }

    fn drain(rx: &mut mpsc::Receiver<Down>) -> Vec<Down> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[test]
    fn the_first_controller_types_and_others_only_watch() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let (a, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        let (b, mut rb) = viewer(&mut hub, Access::View, &mut events);
        let (c, mut rc) = viewer(&mut hub, Access::Control, &mut events);
        assert_eq!(
            events,
            [Event::Size(Some(dims(80, 24)), TerminalInfo::default())]
        );
        events.clear();
        assert!(matches!(
            &drain(&mut ra)[..],
            [Down::Restore { .. }, Down::Control(true)]
        ));
        assert!(matches!(&drain(&mut rb)[..], [Down::Restore { .. }]));
        hub.up(b, key(), &mut events);
        hub.up(b, Up::TakeControl, &mut events);
        assert!(
            events.is_empty(),
            "a viewer can neither type nor take control"
        );
        hub.up(a, key(), &mut events);
        assert_eq!(events.len(), 1);
        hub.up(c, Up::TakeControl, &mut events);
        assert_eq!(drain(&mut ra), [Down::Control(false)]);
        assert!(matches!(
            &drain(&mut rc)[..],
            [Down::Restore { .. }, Down::Control(true)]
        ));
        hub.leave(c, &mut events);
        assert_eq!(drain(&mut ra), [Down::Control(true)], "back to the first");
    }

    #[test]
    fn live_output_starts_after_the_restore_and_a_lagging_viewer_is_dropped() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let (_, mut ra) = viewer(&mut hub, Access::View, &mut events);
        drain(&mut ra);
        hub.output(4, b"old", 0..1, &mut events);
        hub.output(10, b"new", 0..2, &mut events);
        assert_eq!(
            drain(&mut ra),
            [Down::Live {
                bytes: b"new".to_vec(),
                rows: 0..2
            }]
        );
        for k in 0..5 {
            hub.output(20 + k, b"x", 0..2, &mut events);
        }
        assert_eq!(drain(&mut ra).len(), 4, "the outbox holds four");
        hub.output(30, b"y", 0..2, &mut events);
        assert!(ra.try_recv().is_err(), "the lagging viewer is gone");
        assert_eq!(
            events.last(),
            Some(&Event::Size(None, TerminalInfo::default()))
        );
    }

    #[test]
    fn a_clipboard_read_goes_to_the_controller_or_gets_nothing() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let query = b"\x1b]52;c;?\x07";
        hub.clipboard_read(query, &mut events);
        assert_eq!(events, [Event::Reply(b"\x1b]52;c;\x07".to_vec())]);
        events.clear();
        let (a, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        events.clear();
        drain(&mut ra);
        hub.clipboard_read(query, &mut events);
        assert_eq!(drain(&mut ra), [Down::ClipboardRead(query.to_vec())]);
        hub.up(a, Up::ClipboardReply(b"answer".to_vec()), &mut events);
        assert_eq!(events, [Event::Reply(b"answer".to_vec())]);
    }

    #[test]
    fn a_clipboard_write_goes_to_the_controller_only() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let write = b"\x1b]52;c;aGk=\x07";
        let (_, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        let (_, mut rb) = viewer(&mut hub, Access::Control, &mut events);
        drain(&mut ra);
        drain(&mut rb);
        hub.clipboard_write(write, &mut events);
        assert_eq!(drain(&mut ra), [Down::ClipboardWrite(write.to_vec())]);
        assert!(drain(&mut rb).is_empty());

        let mut alone = Hub::new(SizePolicy::default(), None);
        let (_, mut rv) = viewer(&mut alone, Access::View, &mut events);
        drain(&mut rv);
        alone.clipboard_write(write, &mut events);
        assert!(
            drain(&mut rv).is_empty(),
            "without a controller nothing is sent"
        );
    }

    #[test]
    fn a_notification_reaches_every_started_viewer() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let (_, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        let (_, mut rb) = viewer(&mut hub, Access::View, &mut events);
        let (tx, mut rc) = mpsc::channel(4);
        let route = Route::Viewer(tx);
        hub.join(
            Access::View,
            route,
            Some(&Target::NATIVE),
            None,
            &mut events,
        );
        drain(&mut ra);
        drain(&mut rb);
        hub.notify("T", "B", &mut events);
        let note = Down::Notification {
            title: "T".to_owned(),
            body: "B".to_owned(),
        };
        assert_eq!(drain(&mut ra), std::slice::from_ref(&note));
        assert_eq!(drain(&mut rb), [note]);
        assert!(drain(&mut rc).is_empty(), "not started yet");
    }

    #[test]
    fn a_controller_whose_outbox_is_full_leaves_and_control_moves_on() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let (a, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        let (b, mut rb) = viewer(&mut hub, Access::Control, &mut events);
        drain(&mut rb);
        // `a` reads nothing: its restore, its control and two clipboard
        // reads fill its outbox of four, and the third read finds it full.
        let query = b"\x1b]52;c;?\x07";
        for _ in 0..2 {
            hub.clipboard_read(query, &mut events);
        }
        events.clear();
        hub.clipboard_read(query, &mut events);
        let empty = Event::Reply(b"\x1b]52;c;\x07".to_vec());
        assert_eq!(
            events,
            [empty.clone(), empty.clone(), empty],
            "every read asked of `a` gets an empty clipboard"
        );
        assert_eq!(drain(&mut rb), [Down::Control(true)]);
        events.clear();
        hub.up(b, key(), &mut events);
        assert!(matches!(&events[..], [Event::Input(_)]), "{events:?}");
        hub.up(a, key(), &mut events);
        assert_eq!(events.len(), 1, "`a` is gone");
        assert_eq!(drain(&mut ra).len(), 4);
    }

    #[test]
    fn a_replica_node_relays_its_participants_upstream() {
        let (up, mut upstream) = mpsc::unbounded_channel();
        let mut hub = Hub::new(SizePolicy::default(), Some(up));
        let mut events = Vec::new();
        let (a, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        hub.up(a, key(), &mut events);
        hub.leave(a, &mut events);
        assert!(events.is_empty(), "the recorder's node decides");
        let relayed: Vec<Relay> = std::iter::from_fn(|| upstream.try_recv().ok()).collect();
        assert!(matches!(
            &relayed[..],
            [Relay::Join { participant, access: Access::Control, size: Some(_) }, Relay::Up { .. }, Relay::Leave { .. }]
                if *participant == a
        ));
        assert!(matches!(&drain(&mut ra)[..], [Down::Restore { .. }]));
    }

    #[test]
    fn ended_viewers_get_the_refusal_and_leave() {
        let (up, mut upstream) = mpsc::unbounded_channel();
        let mut hub = Hub::new(SizePolicy::default(), Some(up));
        let mut events = Vec::new();
        let (a, mut ra) = viewer(&mut hub, Access::Control, &mut events);
        let refused = Down::Refused(crate::wire::Refusal::OtherEngine { engine: 9 });
        hub.end_viewers(&refused, &mut events);
        assert!(matches!(
            &drain(&mut ra)[..],
            [Down::Restore { .. }, last] if *last == refused
        ));
        assert!(matches!(
            ra.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        let relayed: Vec<Relay> = std::iter::from_fn(|| upstream.try_recv().ok()).collect();
        assert!(matches!(relayed.last(), Some(Relay::Leave { participant }) if *participant == a));
    }

    #[test]
    fn a_size_no_screen_can_have_does_not_count() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let mut zero_cells = TerminalInfo::default();
        zero_cells.cell_width = 0;
        let (tx, _rx) = mpsc::channel(4);
        let id = hub.join(
            Access::View,
            Route::Viewer(tx),
            Some(&Target::NATIVE),
            Some((dims(0, 0), TerminalInfo::default())),
            &mut events,
        );
        hub.up(id, Up::Size(dims(80, 24), zero_cells), &mut events);
        hub.up(
            id,
            Up::Size(dims(65535, 65535), TerminalInfo::default()),
            &mut events,
        );
        assert!(
            events.iter().all(|e| matches!(e, Event::Size(None, _))),
            "{events:?}"
        );
        hub.up(
            id,
            Up::Size(dims(80, 24), TerminalInfo::default()),
            &mut events,
        );
        assert_eq!(
            events.last(),
            Some(&Event::Size(Some(dims(80, 24)), TerminalInfo::default()))
        );
    }

    #[test]
    fn unanswered_clipboard_reads_stay_bounded() {
        let mut hub = Hub::new(SizePolicy::default(), None);
        let mut events = Vec::new();
        let (tx, _rx) = mpsc::channel(1 << 10);
        hub.join(Access::Control, Route::Viewer(tx), None, None, &mut events);
        events.clear();
        for _ in 0..CLIPBOARD_READS + 3 {
            hub.clipboard_read(b"\x1b]52;c;?\x1b\\", &mut events);
        }
        assert_eq!(hub.clipboard.len(), CLIPBOARD_READS);
        let replies = events
            .iter()
            .filter(|e| matches!(e, Event::Reply(_)))
            .count();
        assert_eq!(replies, 3, "the oldest get an empty clipboard");
    }
}
