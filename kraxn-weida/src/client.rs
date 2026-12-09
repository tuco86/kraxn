//! Clients of a server: a viewer of a session, a replica that follows one
//! and serves it on to its own viewers and replicas, and a catalog.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kraxn::{Dimensions, Output, Replica, Signal, SizePolicy, Store, Target, TerminalInfo};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use weida::Runtime;

use crate::duplex::{Dial, Duplex};
use crate::hub::{Event, Hub};
use crate::server::{Server, Session, Shared, lock};
use crate::wire::{
    self, Access, Ask, DOWN_LIMIT, Down, HELLO_LIMIT, Hello, PROTOCOL_VERSION, Refusal, Relay, Up,
    Welcome,
};

/// Why a client ended.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Weida(weida::Error),
    Kraxn(kraxn::Error),
    /// A frame that does not decode or is too long.
    Io(std::io::Error),
    /// The server did not take the hello: it speaks protocol versions up to
    /// `server` only, older than any this client speaks.
    Protocol {
        server: u32,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Weida(e) => e.fmt(f),
            Error::Kraxn(e) => e.fmt(f),
            Error::Io(e) => e.fmt(f),
            Error::Protocol { server } => write!(
                f,
                "the server speaks protocol version {server}, this client {PROTOCOL_VERSION}"
            ),
        }
    }
}

/// Reads the server's welcome, the first frame of every stream it accepted.
async fn welcome(from: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<(), Error> {
    let frame = wire::read_frame(from, HELLO_LIMIT)
        .await
        .map_err(Error::Io)?
        .ok_or_else(|| Error::Io(std::io::ErrorKind::UnexpectedEof.into()))?;
    let welcome: Welcome =
        wire::decode(&frame).ok_or_else(|| Error::Io(std::io::ErrorKind::InvalidData.into()))?;
    if welcome.accepted {
        Ok(())
    } else {
        Err(Error::Protocol {
            server: welcome.version,
        })
    }
}

impl std::error::Error for Error {}

/// A viewer of one session: it gets a restore, then live output, and sends
/// input, its size and requests for rows. Frames go and come through tasks on
/// the runtime, so both halves work at once.
pub struct View {
    up: mpsc::UnboundedSender<Up>,
    downs: mpsc::UnboundedReceiver<Down>,
    /// The frame that ended the last merge of live output; it comes next.
    held: Option<Down>,
}

impl View {
    /// Joins `session` through `dial`, which opens streams to a server's
    /// [`VIEW_PATH`](crate::VIEW_PATH). `size` attaches the viewer as a
    /// participant whose size counts. It gets the lower of `access` and
    /// what the server grants: a viewer that asks for `Access::View` never
    /// holds the lease. The first frame is `Down::Restore`.
    pub async fn join(
        runtime: &Runtime,
        dial: &(impl Dial + ?Sized),
        session: &str,
        target: Target,
        history_rows: u64,
        size: Option<(Dimensions, TerminalInfo)>,
        access: Access,
    ) -> Result<View, Error> {
        let Duplex { mut to, mut from } = dial.open().await?;
        let hello = Hello {
            version: PROTOCOL_VERSION,
            ask: Ask::View {
                session: session.to_owned(),
                target,
                history_rows,
                size,
                access,
            },
        };
        wire::write(&mut to, &hello).await.map_err(Error::Io)?;
        welcome(&mut from).await?;
        let (up, mut ups) = mpsc::unbounded_channel::<Up>();
        let (downs_tx, downs) = mpsc::unbounded_channel();
        runtime.exec().spawn(async move {
            let writer = async {
                while let Some(up) = ups.recv().await {
                    if wire::write(&mut to, &up).await.is_err() {
                        return;
                    }
                }
                let _ = to.shutdown().await;
            };
            let reader = async {
                while let Ok(Some(down)) = wire::read::<Down>(&mut from, DOWN_LIMIT).await {
                    if downs_tx.send(down).is_err() {
                        return;
                    }
                }
            };
            tokio::select! {
                () = writer => {}
                () = reader => {}
            }
        });
        Ok(View {
            up,
            downs,
            held: None,
        })
    }

    /// The next frame from the server; `None` once the stream ended. Live
    /// output that already arrived after it comes merged into one frame.
    pub async fn next(&mut self) -> Option<Down> {
        let first = match self.held.take() {
            Some(down) => down,
            None => self.downs.recv().await?,
        };
        Some(self.merged(first))
    }

    /// As [`View::next`], without waiting: `None` when nothing arrived.
    pub fn try_next(&mut self) -> Option<Down> {
        let first = match self.held.take() {
            Some(down) => down,
            None => self.downs.try_recv().ok()?,
        };
        Some(self.merged(first))
    }

    fn merged(&mut self, first: Down) -> Down {
        let (down, rest) = wire::merge_live(first, || self.downs.try_recv().ok());
        self.held = rest;
        down
    }

    /// Sends a frame; false once the stream ended.
    pub fn send(&self, up: Up) -> bool {
        self.up.send(up).is_ok()
    }

    /// A sender of frames for another task.
    pub fn sender(&self) -> mpsc::UnboundedSender<Up> {
        self.up.clone()
    }
}

/// The catalog of a server: every session this peer may list, then their
/// changes. Frames are `Down::Session` for a session that is new or
/// changed, `Down::Listed` once after the first listing, and
/// `Down::Withdrawn`.
pub struct Catalog {
    downs: mpsc::UnboundedReceiver<Down>,
}

impl Catalog {
    /// Opens the catalog through `dial`, which opens streams to a server's
    /// [`CATALOG_PATH`](crate::CATALOG_PATH).
    pub async fn open(runtime: &Runtime, dial: &(impl Dial + ?Sized)) -> Result<Catalog, Error> {
        let Duplex { mut to, mut from } = dial.open().await?;
        let hello = Hello {
            version: PROTOCOL_VERSION,
            ask: Ask::Catalog,
        };
        wire::write(&mut to, &hello).await.map_err(Error::Io)?;
        welcome(&mut from).await?;
        let (downs_tx, downs) = mpsc::unbounded_channel();
        runtime.exec().spawn(async move {
            let reader = async {
                while let Ok(Some(down)) = wire::read::<Down>(&mut from, DOWN_LIMIT).await {
                    if downs_tx.send(down).is_err() {
                        return;
                    }
                }
            };
            // Dropping the catalog ends the stream: the server stops at
            // the end of what this side sends.
            tokio::select! {
                () = reader => {}
                () = downs_tx.closed() => {}
            }
            let _ = to.shutdown().await;
        });
        Ok(Catalog { downs })
    }

    /// The next frame; `None` once the stream ended.
    pub async fn next(&mut self) -> Option<Down> {
        self.downs.recv().await
    }

    pub fn try_next(&mut self) -> Option<Down> {
        self.downs.try_recv().ok()
    }
}

/// A replica kept current from an upstream session and published on this
/// node's server; its participants reach the upstream session through it.
/// Dropping it stops following and withdraws the session.
pub struct Following {
    session: Session,
    task: tokio::task::JoinHandle<()>,
    ended: Option<oneshot::Receiver<Error>>,
    error: Option<Error>,
}

impl Following {
    /// The next event of the published replica: `Event::Replicated` from
    /// replicas of it (its participants' input and sizes go upstream).
    /// They queue until taken. `None` once following ended; `ended` says
    /// why.
    pub async fn event(&mut self) -> Option<Event> {
        let ended = self.ended.as_mut()?;
        let result = tokio::select! {
            event = self.session.event() => return event,
            result = ended => result,
        };
        self.ended = None;
        self.error = result.ok();
        None
    }

    /// Why following ended: the replica refused the upstream's records, the
    /// upstream refused the replica (`kraxn::Error::OtherLog` when the
    /// session's name now names a new log, `kraxn::Error::Diverged`), or the
    /// store failed. A lost connection is retried and never ends it.
    pub async fn ended(&mut self) -> Option<Error> {
        match self.ended.take() {
            Some(ended) => ended.await.ok(),
            None => self.error.take(),
        }
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Follows `upstream_session` through `upstream`, which opens streams to a
/// server's [`REPLICATE_PATH`](crate::REPLICATE_PATH), into `replica`, and
/// publishes the replica on `server` as `name`. Every participant of `name`
/// joins the upstream session through this replica, with at most `access`.
/// A lost stream is opened again.
pub fn follow<S: Store + Send + 'static>(
    server: &Server,
    name: &str,
    replica: Arc<Mutex<Replica<S>>>,
    upstream: impl Dial,
    upstream_session: &str,
    policy: SizePolicy,
) -> Following {
    let (relay, relays) = mpsc::unbounded_channel();
    let session = server.offer(name, replica.clone(), Hub::new(policy, Some(relay)));
    let shared = session.shared();
    let (end, ended) = oneshot::channel();
    let runtime = server.runtime().clone();
    let task = runtime.exec().spawn(run(
        runtime.clone(),
        shared,
        replica,
        Arc::new(upstream),
        upstream_session.to_owned(),
        relays,
        end,
    ));
    Following {
        session,
        task,
        ended: Some(ended),
        error: None,
    }
}

/// Upstream joins of the replica's participants, kept to join them again
/// after a reconnect.
type Joined = BTreeMap<u64, (Access, Option<(Dimensions, TerminalInfo)>)>;

async fn run<S: Store + Send + 'static>(
    runtime: Runtime,
    shared: Arc<Shared>,
    replica: Arc<Mutex<Replica<S>>>,
    upstream: Arc<dyn Dial>,
    session: String,
    mut relays: mpsc::UnboundedReceiver<Relay>,
    end: oneshot::Sender<Error>,
) {
    let mut joined = Joined::new();
    let mut delay = Duration::from_millis(100);
    loop {
        match connection(
            &shared,
            &replica,
            &*upstream,
            &session,
            &mut relays,
            &mut joined,
        )
        .await
        {
            // A stream that ended without records, as one refused for a
            // reason this version cannot read, waits longer each time.
            Ok(true) => delay = Duration::from_millis(100),
            Ok(false) => {}
            Err(Error::Weida(_) | Error::Io(_)) => {}
            Err(fatal) => {
                let _ = end.send(fatal);
                return;
            }
        }
        runtime.exec().sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(10));
    }
}

/// One upstream stream, until it ends: `Ok` with whether records came when
/// it ran, an error when it failed.
async fn connection<S: Store + Send + 'static>(
    shared: &Arc<Shared>,
    replica: &Arc<Mutex<Replica<S>>>,
    upstream: &dyn Dial,
    session: &str,
    relays: &mut mpsc::UnboundedReceiver<Relay>,
    joined: &mut Joined,
) -> Result<bool, Error> {
    let cursor = lock(replica).cursor();
    let Duplex { mut to, mut from } = upstream.open().await?;
    let hello = Hello {
        version: PROTOCOL_VERSION,
        ask: Ask::Replicate {
            session: session.to_owned(),
            cursor,
        },
    };
    wire::write(&mut to, &hello).await.map_err(Error::Io)?;
    for (&participant, (access, size)) in joined.iter() {
        let join = Relay::Join {
            participant,
            access: *access,
            size: size.clone(),
        };
        wire::write(&mut to, &join).await.map_err(Error::Io)?;
    }
    welcome(&mut from).await?;
    // Acknowledges what the store holds now, then whenever the sealed
    // history or the end grows: only those matter to a release.
    let mut acked = None;
    acknowledge(replica, &mut acked, &mut to).await?;
    let mut progress = false;
    loop {
        tokio::select! {
            down = wire::read::<Down>(&mut from, DOWN_LIMIT) => match down.map_err(Error::Io)? {
                None => return Ok(progress),
                Some(Down::Records { bytes, .. }) => {
                    apply(shared, replica, bytes).await?;
                    acknowledge(replica, &mut acked, &mut to).await?;
                    progress = true;
                }
                Some(Down::To { participant, down }) => {
                    if let Some(down) = wire::decode::<Down>(&down) {
                        let mut events = Vec::new();
                        lock(&shared.hub).send(participant, down, &mut events);
                        shared.emit(events);
                    }
                }
                Some(Down::Refused(refusal)) => {
                    return Err(Error::Kraxn(match refusal {
                        Refusal::OtherLog { log } => kraxn::Error::OtherLog { found: log },
                        Refusal::Diverged => kraxn::Error::Diverged,
                        Refusal::OtherEngine { engine } => kraxn::Error::OtherEngine { found: engine },
                        Refusal::Released { first_row } => kraxn::Error::Released { first_row },
                    }));
                }
                Some(_) => {}
            },
            Some(relay) = relays.recv() => {
                match &relay {
                    Relay::Join { participant, access, size } => {
                        joined.insert(*participant, (*access, size.clone()));
                    }
                    Relay::Up { participant, up } => {
                        if let (Some(entry), Some(Up::Size(dims, info))) =
                            (joined.get_mut(participant), wire::decode::<Up>(up))
                        {
                            entry.1 = Some((dims, info));
                        }
                    }
                    Relay::Leave { participant } => {
                        joined.remove(participant);
                    }
                    Relay::Acknowledge { .. } => {}
                }
                wire::write(&mut to, &relay).await.map_err(Error::Io)?;
            }
        }
    }
}

/// Tells the upstream the cursor the replica's store holds, made durable
/// first, unless its history offset and end are those last told.
async fn acknowledge<S: Store + Send + 'static>(
    replica: &Arc<Mutex<Replica<S>>>,
    acked: &mut Option<(u64, bool)>,
    to: &mut (impl AsyncWrite + Unpin),
) -> Result<(), Error> {
    let (cursor, ended) = {
        let replica = lock(replica);
        (replica.cursor(), replica.finished().is_some())
    };
    if cursor.log.is_none() || *acked == Some((cursor.history, ended)) {
        return Ok(());
    }
    let synced = {
        let replica = Arc::clone(replica);
        tokio::task::spawn_blocking(move || lock(&replica).sync()).await
    };
    synced
        .map_err(|e| Error::Io(std::io::Error::other(e)))?
        .map_err(Error::Kraxn)?;
    *acked = Some((cursor.history, ended));
    wire::write(to, &Relay::Acknowledge { cursor, ended })
        .await
        .map_err(Error::Io)
}

/// Applies records to the replica and hands their live output to its viewers.
async fn apply<S: Store + Send + 'static>(
    shared: &Arc<Shared>,
    replica: &Arc<Mutex<Replica<S>>>,
    bytes: Vec<u8>,
) -> Result<(), Error> {
    let (shared, replica) = (Arc::clone(shared), Arc::clone(replica));
    tokio::task::spawn_blocking(move || {
        let mut out = Output::default();
        let mut replica = lock(&replica);
        let (from, dims, replayed) = (replica.position(), replica.dims(), replica.replays());
        let listed = listed(&replica);
        replica.apply(&bytes, &mut out).map_err(Error::Kraxn)?;
        let rows = replica.history_start()..replica.row_count();
        let mut events = Vec::new();
        let mut hub = lock(&shared.hub);
        // The screen started anew: what viewers show does not lead there.
        if out.signals.contains(&Signal::Restarted) {
            hub.end_viewers(&Down::Lagged, &mut events);
        }
        // A batch's resize goes before all of its output: what a program
        // draws after a resize matters more than what it drew before.
        if let Some(now) = replica.dims().filter(|&now| Some(now) != dims) {
            hub.resized(now, &mut events);
        }
        hub.output(from, &out.shared, rows, &mut events);
        // A keyframe of another engine version: the output after it is
        // stored but not replayed, so the viewers cannot follow.
        if let Some(engine) = replica.engine().filter(|_| replayed && !replica.replays()) {
            let refusal = Refusal::OtherEngine { engine };
            hub.end_viewers(&Down::Refused(refusal), &mut events);
        }
        drop(hub);
        if listed != self::listed(&replica) {
            shared.touch();
        }
        drop(replica);
        shared.observe(&out.signals);
        shared.changed.send_modify(|n| *n += 1);
        Ok(())
    })
    .await
    .map_err(|e| Error::Io(std::io::Error::other(e)))?
}

/// What the catalog lists of a replica beyond its screen's status: its
/// log, size, replay, annotations (by count and newest time) and end.
type Listed = (
    Option<kraxn::LogId>,
    Option<Dimensions>,
    bool,
    usize,
    Option<u64>,
    Option<u64>,
);

fn listed<S: Store>(replica: &Replica<S>) -> Listed {
    let annotations = replica.annotations();
    (
        replica.log(),
        replica.dims(),
        replica.replays(),
        annotations.len(),
        annotations.values().map(|a| a.at_micros).max(),
        replica.finished(),
    )
}
