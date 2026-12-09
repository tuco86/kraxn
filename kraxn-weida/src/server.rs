//! Sessions offered on a weida listener: viewers at [`VIEW_PATH`], replicas
//! at [`REPLICATE_PATH`], the catalog at [`CATALOG_PATH`].

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use kraxn::{
    Cursor, Dimensions, LogAnnotations, LogId, Output, Recorder, Replica, Restore, Signal,
    SizePolicy, Status, Store, Target,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use weida::{ErrorCode, IncomingRequest, Listener, PeerIdentity, Replier, Runtime, TransferMeta};

use crate::catalog;
use crate::duplex::Finishing;
use crate::hub::{Event, Hub, OUTBOX, Route};
use crate::wire::{
    self, Access, Ask, Down, HELLO_LIMIT, MAX_ROWS, PROTOCOL_VERSION, Refusal, Relay, SessionInfo,
    UP_LIMIT, Up, Welcome,
};

/// What a stream's server half reads.
pub(crate) type Reader = Box<dyn AsyncRead + Send + Unpin>;
/// What a stream's server half writes; a shutdown ends it.
pub(crate) type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// The endpoint viewers join sessions at.
pub const VIEW_PATH: &str = "/kraxn/view";
/// The endpoint replicas follow sessions at.
pub const REPLICATE_PATH: &str = "/kraxn/replicate";
/// The endpoint that lists the sessions a peer may see, then their changes.
pub const CATALOG_PATH: &str = "/kraxn/catalog";

/// Records sent to a replica at once, about.
const RECORDS_BYTES: u64 = 1 << 20;
/// The longest run of records in one frame: a page whose images exceed it
/// goes out in several.
const RECORDS_FRAME: usize = 64 << 20;
/// The longest frame a server reads from a replica: an `Up` it relays and
/// the envelope around it.
const RELAY_LIMIT: u32 = UP_LIMIT + 64;
/// The participants one replica may relay.
const MAX_RELAYED: usize = 256;

/// What a session serves from: a recorder, or a replica of one.
pub trait Source: Send + 'static {
    fn restore(&self, target: &Target, history_rows: u64) -> kraxn::Result<Restore>;
    fn records_since(&self, cursor: &Cursor, max_bytes: u64) -> kraxn::Result<(Vec<u8>, Cursor)>;
    fn rows(&self, range: Range<u64>, target: &Target) -> kraxn::Result<Vec<u8>>;
    fn row_count(&self) -> u64;
    /// The first history row: ED 3 erased the rows before it.
    fn history_start(&self) -> u64;
    /// The output position the next output starts at.
    fn position(&self) -> u64;
    /// The log it holds; `None` before a copy holds any.
    fn log(&self) -> Option<LogId>;
    /// The screen size, once known.
    fn dims(&self) -> Option<Dimensions>;
    /// The screen's titles, directory and user variables; `None` without a
    /// replay.
    fn status(&self) -> Option<Status>;
    fn annotations(&self) -> &LogAnnotations;
    /// When the log ended.
    fn finished(&self) -> Option<u64>;
    /// The rows a replica at `cursor` holds in sealed history blocks.
    fn rows_held(&self, cursor: &Cursor) -> kraxn::Result<u64>;
}

impl<S: Store + Send + 'static> Source for Recorder<S> {
    fn restore(&self, target: &Target, history_rows: u64) -> kraxn::Result<Restore> {
        Recorder::restore(self, target, history_rows)
    }

    fn records_since(&self, cursor: &Cursor, max_bytes: u64) -> kraxn::Result<(Vec<u8>, Cursor)> {
        Recorder::records_since(self, cursor, max_bytes)
    }

    fn rows(&self, range: Range<u64>, target: &Target) -> kraxn::Result<Vec<u8>> {
        Recorder::rows(self, range, target)
    }

    fn row_count(&self) -> u64 {
        Recorder::row_count(self)
    }

    fn history_start(&self) -> u64 {
        Recorder::history_start(self)
    }

    fn position(&self) -> u64 {
        Recorder::position(self)
    }

    fn log(&self) -> Option<LogId> {
        Some(Recorder::log(self))
    }

    fn dims(&self) -> Option<Dimensions> {
        Some(Recorder::dims(self))
    }

    fn status(&self) -> Option<Status> {
        Some(Recorder::status(self))
    }

    fn annotations(&self) -> &LogAnnotations {
        Recorder::annotations(self)
    }

    fn finished(&self) -> Option<u64> {
        Recorder::finished(self)
    }

    fn rows_held(&self, cursor: &Cursor) -> kraxn::Result<u64> {
        Recorder::rows_held(self, cursor)
    }
}

impl<S: Store + Send + 'static> Source for Replica<S> {
    fn restore(&self, target: &Target, history_rows: u64) -> kraxn::Result<Restore> {
        Replica::restore(self, target, history_rows)
    }

    fn records_since(&self, cursor: &Cursor, max_bytes: u64) -> kraxn::Result<(Vec<u8>, Cursor)> {
        Replica::records_since(self, cursor, max_bytes)
    }

    fn rows(&self, range: Range<u64>, target: &Target) -> kraxn::Result<Vec<u8>> {
        Replica::rows(self, range, target)
    }

    fn row_count(&self) -> u64 {
        Replica::row_count(self)
    }

    fn history_start(&self) -> u64 {
        Replica::history_start(self)
    }

    fn position(&self) -> u64 {
        Replica::position(self)
    }

    fn log(&self) -> Option<LogId> {
        Replica::log(self)
    }

    fn dims(&self) -> Option<Dimensions> {
        Replica::dims(self)
    }

    fn status(&self) -> Option<Status> {
        Replica::status(self)
    }

    fn annotations(&self) -> &LogAnnotations {
        Replica::annotations(self)
    }

    fn finished(&self) -> Option<u64> {
        Replica::finished(self)
    }

    fn rows_held(&self, cursor: &Cursor) -> kraxn::Result<u64> {
        Replica::rows_held(self, cursor)
    }
}

/// What a peer asks of a session. New variants may come in minor versions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Asked {
    /// To open the catalog; the name is empty. Without it the peer lists
    /// nothing.
    Catalog,
    /// To see it in the catalog. Asked when the session appears or changes.
    List,
    /// To view it, or to control it with [`Access::Control`].
    View,
    /// To copy its log; its participants view or control with the access
    /// given.
    Replicate,
}

/// Who may do what in a session: the peer's identity (`None` for an
/// anonymous or in-process client), the session's name and what the peer
/// asks for, to `None` for no access. For [`Asked::Catalog`] and
/// [`Asked::List`] any `Some` admits.
pub type Authorize = dyn Fn(Option<&PeerIdentity>, &str, Asked) -> Option<Access> + Send + Sync;

/// Who decides what a stream may do: the server's [`Authorize`], or the
/// host that handed the stream over with the access it decided.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Gate {
    Authorize,
    Given(Access),
}

impl Gate {
    pub fn admit(
        self,
        context: &Context,
        peer: Option<&PeerIdentity>,
        name: &str,
        asked: Asked,
    ) -> Option<Access> {
        match self {
            Gate::Authorize => (context.authorize)(peer, name, asked),
            Gate::Given(access) => Some(access),
        }
    }
}

pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Shared {
    pub name: String,
    pub source: Arc<Mutex<dyn Source>>,
    pub hub: Mutex<Hub>,
    /// Counts what the log gained, for replicas waiting on it.
    pub changed: watch::Sender<u64>,
    pub events: mpsc::UnboundedSender<Event>,
    /// The last OSC 9;4 seen.
    progress: Mutex<Option<Vec<u8>>>,
    /// Whether someone controlled it when the catalog last heard.
    controlled: AtomicBool,
    /// Counts the changes the catalog shows, so it reads only changed
    /// sessions again.
    pub version: AtomicU64,
    /// The server's catalog counter.
    catalog: Arc<watch::Sender<u64>>,
    /// Set once the session is withdrawn: its streams end.
    withdrawn: watch::Sender<bool>,
}

impl Shared {
    /// Hands events to the host. Never called with the hub locked.
    pub fn emit(&self, events: Vec<Event>) {
        for event in events {
            let _ = self.events.send(event);
        }
        let controlled = lock(&self.hub).controlled();
        if self.controlled.swap(controlled, Ordering::Relaxed) != controlled {
            self.touch();
        }
    }

    /// The session may look different in the catalog.
    pub fn touch(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
        self.catalog.send_modify(|n| *n += 1);
    }

    /// Resolves once the session is withdrawn.
    pub async fn withdrawn(&self) {
        let _ = self.withdrawn.subscribe().wait_for(|w| *w).await;
    }

    /// Takes note of the output signals the catalog shows.
    pub fn observe(&self, signals: &[Signal]) {
        let mut changed = false;
        for signal in signals {
            match signal {
                Signal::Progress { bytes } => {
                    *lock(&self.progress) = Some(bytes.clone());
                    changed = true;
                }
                Signal::Title { .. } | Signal::Cwd(_) | Signal::UserVar { .. } => changed = true,
                _ => {}
            }
        }
        if changed {
            self.touch();
        }
    }

    /// The session as the catalog lists it.
    pub fn info(&self) -> SessionInfo {
        let mut info = {
            let source = lock(&self.source);
            let status = source.status();
            let replays = status.is_some();
            let status = status.unwrap_or_default();
            SessionInfo {
                name: self.name.clone(),
                log: source.log(),
                dims: source.dims(),
                replays,
                title: status.title,
                icon: status.icon,
                cwd: status.cwd,
                user_vars: status.user_vars,
                progress: None,
                controlled: false,
                annotations: source
                    .annotations()
                    .iter()
                    .map(|(key, a)| (key.clone(), a.value.clone()))
                    .collect(),
                finished: source.finished(),
            }
        };
        info.progress = lock(&self.progress).clone();
        info.controlled = lock(&self.hub).controlled();
        info
    }
}

pub(crate) type Sessions = Mutex<HashMap<String, Arc<Shared>>>;

/// What every stream of a server shares.
pub(crate) struct Context {
    pub sessions: Sessions,
    pub authorize: Box<Authorize>,
    /// Counts what may have changed in the catalog.
    pub catalog: Arc<watch::Sender<u64>>,
}

/// Serves the sessions published on it to viewers and replicas. Dropping it
/// leaves the endpoints registered on the listener; closing the listener's
/// bindings or the runtime ends them.
pub struct Server {
    runtime: Runtime,
    context: Arc<Context>,
}

impl Server {
    /// Registers [`VIEW_PATH`], [`REPLICATE_PATH`] and [`CATALOG_PATH`] on
    /// `listener` and serves them on `runtime`; `authorize` admits every
    /// stream and decides what the catalog lists.
    pub fn new(
        runtime: &Runtime,
        listener: &Listener,
        authorize: impl Fn(Option<&PeerIdentity>, &str, Asked) -> Option<Access> + Send + Sync + 'static,
    ) -> Result<Server, weida::Error> {
        let server = Server::detached(runtime, authorize);
        for path in [VIEW_PATH, REPLICATE_PATH, CATALOG_PATH] {
            accept(
                runtime,
                listener.replier(path)?,
                Arc::clone(&server.context),
            );
        }
        Ok(server)
    }

    /// A server on no listener: its streams come through
    /// [`Server::serve_stream`], and `authorize` decides what its catalog
    /// lists to the peers of streams admitted by it.
    pub fn detached(
        runtime: &Runtime,
        authorize: impl Fn(Option<&PeerIdentity>, &str, Asked) -> Option<Access> + Send + Sync + 'static,
    ) -> Server {
        Server {
            runtime: runtime.clone(),
            context: Arc::new(Context {
                sessions: Mutex::default(),
                authorize: Box::new(authorize),
                catalog: Arc::new(watch::Sender::new(0)),
            }),
        }
    }

    /// Serves one stream the host accepted elsewhere, as a stream of a
    /// listener's endpoint: a viewer, a replica or a catalog, by its hello.
    /// `access` is what the host decided for `peer`, in place of the
    /// authorize callback: a viewer gets the lower of it and what it asks
    /// for, and the catalog lists every session. A hello it refuses ends
    /// the stream without a welcome.
    pub async fn serve_stream(
        &self,
        from: impl AsyncRead + Send + Unpin + 'static,
        to: impl AsyncWrite + Send + Unpin + 'static,
        peer: Option<PeerIdentity>,
        access: Access,
    ) {
        serve(
            Arc::clone(&self.context),
            peer,
            Box::new(from),
            Reply::Stream(Box::new(to)),
            Gate::Given(access),
        )
        .await;
    }

    pub(crate) fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Offers `source` as session `name`, replacing one of that name, with
    /// sizes picked by `policy`. The host calls [`Session::output`] after
    /// every call that recorded something, and applies its events.
    pub fn publish<T: Source>(
        &self,
        name: &str,
        source: Arc<Mutex<T>>,
        policy: SizePolicy,
    ) -> Session {
        self.offer(name, source, Hub::new(policy, None))
    }

    pub(crate) fn offer(&self, name: &str, source: Arc<Mutex<dyn Source>>, hub: Hub) -> Session {
        let (events, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            name: name.to_owned(),
            source,
            hub: Mutex::new(hub),
            changed: watch::Sender::new(0),
            events,
            progress: Mutex::new(None),
            controlled: AtomicBool::new(false),
            version: AtomicU64::new(0),
            catalog: Arc::clone(&self.context.catalog),
            withdrawn: watch::Sender::new(false),
        });
        lock(&self.context.sessions).insert(name.to_owned(), Arc::clone(&shared));
        shared.touch();
        Session {
            name: name.to_owned(),
            shared,
            context: Arc::downgrade(&self.context),
            events: rx,
        }
    }
}

/// Serves the streams `replier` accepts.
fn accept(runtime: &Runtime, replier: Replier, context: Arc<Context>) {
    let exec = runtime.clone();
    runtime.exec().spawn(async move {
        while let Ok(mut request) = replier.accept().await {
            let peer = request.meta().peer.clone();
            let from = Box::new(request.take_body());
            let reply = Reply::Request(Box::new(request));
            exec.exec().spawn(serve(
                Arc::clone(&context),
                peer,
                from,
                reply,
                Gate::Authorize,
            ));
        }
    });
}

/// Where a stream's server half answers: the reply of a listener's
/// exchange, or a stream the host handed over.
enum Reply {
    Request(Box<IncomingRequest>),
    Stream(Writer),
}

impl Reply {
    /// Ends the stream without a welcome.
    async fn refuse(self) {
        match self {
            Reply::Request(request) => (*request).refuse(ErrorCode::Rejected).await,
            Reply::Stream(mut to) => {
                let _ = to.shutdown().await;
            }
        }
    }

    async fn open(self) -> Option<Writer> {
        match self {
            Reply::Request(request) => {
                let to = (*request).reply(TransferMeta::default()).await.ok()?;
                Some(Box::new(Finishing(Some(to))))
            }
            Reply::Stream(to) => Some(to),
        }
    }
}

/// The host's side of one published session. Dropping it withdraws the
/// session; its viewers and replicas end.
pub struct Session {
    name: String,
    shared: Arc<Shared>,
    context: Weak<Context>,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Session {
    /// After a call that recorded output: `out` is its output, which
    /// started at output position `from`, and the log holds history `rows`
    /// after it (from `history_start` to `row_count`). Viewers get
    /// `out.shared`, replicas learn that the log grew, and the catalog
    /// learns the titles, directory, user variables and progress among
    /// `out.signals`.
    pub fn output(&self, from: u64, out: &Output, rows: Range<u64>) {
        let mut events = Vec::new();
        lock(&self.shared.hub).output(from, &out.shared, rows, &mut events);
        self.shared.emit(events);
        self.shared.observe(&out.signals);
        self.shared.changed.send_modify(|n| *n += 1);
    }

    /// The recorder took a new size (`Recorder::resize`): viewers resize
    /// before the output that follows, and replicas and the catalog learn
    /// of it.
    pub fn resized(&self, dims: kraxn::Dimensions) {
        let mut events = Vec::new();
        lock(&self.shared.hub).resized(dims, &mut events);
        self.shared.emit(events);
        self.changed();
    }

    /// The log grew without output: new terminal info, an annotation or
    /// its end. Replicas and the catalog learn of it.
    pub fn changed(&self) {
        self.shared.changed.send_modify(|n| *n += 1);
        self.shared.touch();
    }

    /// A program reads the clipboard (`Signal::ClipboardRead`): the
    /// participant in control answers, or [`Event::Reply`] with an empty
    /// clipboard follows at once.
    pub fn clipboard_read(&self, query: &[u8]) {
        let mut events = Vec::new();
        lock(&self.shared.hub).clipboard_read(query, &mut events);
        self.shared.emit(events);
    }

    /// A program wrote the clipboard (`Signal::ClipboardWrite`): the
    /// participant in control gets the sequence.
    pub fn clipboard_write(&self, sequence: &[u8]) {
        let mut events = Vec::new();
        lock(&self.shared.hub).clipboard_write(sequence, &mut events);
        self.shared.emit(events);
    }

    /// A program asked for a desktop notification
    /// (`Signal::Notification`): every viewer gets it.
    pub fn notify(&self, title: &str, body: &str) {
        let mut events = Vec::new();
        lock(&self.shared.hub).notify(title, body, &mut events);
        self.shared.emit(events);
    }

    pub fn try_event(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// The next event; `None` never comes while the session is published.
    pub async fn event(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    pub(crate) fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Its streams end, and with them every reference to its source.
        self.shared.withdrawn.send_replace(true);
        if let Some(context) = self.context.upgrade() {
            let mut sessions = lock(&context.sessions);
            if sessions
                .get(&self.name)
                .is_some_and(|s| Arc::ptr_eq(s, &self.shared))
            {
                sessions.remove(&self.name);
                self.shared.touch();
            }
        }
    }
}

/// One stream from a client: a viewer, a replica or a catalog, by its hello.
async fn serve(
    context: Arc<Context>,
    peer: Option<PeerIdentity>,
    mut from: Reader,
    reply: Reply,
    gate: Gate,
) {
    let hello = match wire::read_frame(&mut from, HELLO_LIMIT).await {
        Ok(Some(frame)) => wire::hello(&frame),
        _ => None,
    };
    let ask = match hello {
        Some((version, Some(ask))) if version > 0 => ask,
        // A newer client's hello: it learns this version and may ask again
        // in it.
        Some((version, None)) if version > PROTOCOL_VERSION => {
            if let Some(mut to) = reply.open().await {
                let welcome = Welcome {
                    version: PROTOCOL_VERSION,
                    accepted: false,
                };
                let _ = wire::write(&mut to, &welcome).await;
                let _ = to.shutdown().await;
            }
            return;
        }
        _ => {
            reply.refuse().await;
            return;
        }
    };
    let (name, asked) = match &ask {
        Ask::View { session, .. } => (session.clone(), Asked::View),
        Ask::Replicate { session, .. } => (session.clone(), Asked::Replicate),
        Ask::Catalog => {
            if gate
                .admit(&context, peer.as_ref(), "", Asked::Catalog)
                .is_none()
            {
                reply.refuse().await;
                return;
            }
            if let Some(to) = accepted(reply).await {
                catalog::serve(context, peer, gate, from, to).await;
            }
            return;
        }
    };
    let shared = lock(&context.sessions).get(&name).cloned();
    let access = gate.admit(&context, peer.as_ref(), &name, asked);
    let (Some(shared), Some(access)) = (shared, access) else {
        reply.refuse().await;
        return;
    };
    let Some(to) = accepted(reply).await else {
        return;
    };
    match ask {
        Ask::View {
            target,
            history_rows,
            size,
            access: asked,
            ..
        } => {
            // A viewer gets no more than it asks for: one that only watches
            // never holds the lease.
            let access = access.min(asked);
            view(shared, access, target, history_rows, size, from, to).await;
        }
        Ask::Replicate { cursor, .. } => replicate(shared, access, peer, cursor, from, to).await,
        Ask::Catalog => {}
    }
}

/// Opens the reply with a welcome that takes the hello.
async fn accepted(reply: Reply) -> Option<Writer> {
    let mut to = reply.open().await?;
    let welcome = Welcome {
        version: PROTOCOL_VERSION,
        accepted: true,
    };
    wire::write(&mut to, &welcome).await.ok()?;
    Some(to)
}

async fn view(
    shared: Arc<Shared>,
    access: Access,
    target: Target,
    history_rows: u64,
    size: Option<(kraxn::Dimensions, kraxn::TerminalInfo)>,
    mut from: Reader,
    mut to: Writer,
) {
    let (outbox, mut frames) = mpsc::channel(OUTBOX);
    let mut events = Vec::new();
    let id = lock(&shared.hub).join(
        access,
        Route::Viewer(outbox),
        Some(&target),
        size,
        &mut events,
    );
    shared.emit(events);
    let started = {
        let (shared, target) = (Arc::clone(&shared), target.clone());
        tokio::task::spawn_blocking(move || {
            // The source's lock keeps output out until the hub knows where
            // the restore ends.
            let source = lock(&shared.source);
            // Further history comes in pages, bounded the same way.
            let restore = source.restore(&target, history_rows.min(MAX_ROWS))?;
            let mut events = Vec::new();
            lock(&shared.hub).start(
                id,
                (&restore.bytes, restore.dims, restore.position, restore.log),
                source.position(),
                source.history_start()..source.row_count(),
                &mut events,
            );
            shared.emit(events);
            Ok::<_, kraxn::Error>(())
        })
        .await
    };
    if let Ok(Err(kraxn::Error::OtherEngine { found })) = started {
        let refusal = Refusal::OtherEngine { engine: found };
        let _ = wire::write(&mut to, &Down::Refused(refusal)).await;
    }
    if matches!(started, Ok(Ok(()))) {
        let writer = async {
            // Live output that queued while the last frame was written goes
            // out as one frame.
            let mut held = None;
            loop {
                let down = match held.take() {
                    Some(down) => down,
                    None => match frames.recv().await {
                        Some(down) => down,
                        None => break,
                    },
                };
                let (down, rest) = wire::merge_live(down, || frames.try_recv().ok());
                held = rest;
                let refused = matches!(down, Down::Refused(_));
                if wire::write(&mut to, &down).await.is_err() || refused {
                    return;
                }
            }
            // The hub dropped the viewer for falling behind.
            let _ = wire::write(&mut to, &Down::Lagged).await;
        };
        let reader = async {
            while let Ok(Some(up)) = wire::read::<Up>(&mut from, UP_LIMIT).await {
                if let Up::Rows { id: request, range } = &up {
                    // A request holds the source lock while it reads: bounded,
                    // so the recorder never waits long.
                    let range = range.start..range.end.min(range.start.saturating_add(MAX_ROWS));
                    let (shared, target, request) = (Arc::clone(&shared), target.clone(), *request);
                    let rows = tokio::task::spawn_blocking(move || {
                        let first = range.start;
                        let bytes = lock(&shared.source).rows(range, &target)?;
                        let mut adapted = Vec::new();
                        kraxn::Adapter::new(&target).adapt(&bytes, &mut adapted);
                        let mut events = Vec::new();
                        lock(&shared.hub).send(
                            id,
                            Down::Rows {
                                id: request,
                                first,
                                bytes: adapted,
                            },
                            &mut events,
                        );
                        shared.emit(events);
                        Ok::<_, kraxn::Error>(())
                    })
                    .await;
                    if !matches!(rows, Ok(Ok(()))) {
                        return;
                    }
                    continue;
                }
                let mut events = Vec::new();
                lock(&shared.hub).up(id, up, &mut events);
                shared.emit(events);
            }
        };
        tokio::select! {
            () = writer => {}
            () = reader => {}
            () = shared.withdrawn() => {}
        }
    }
    let mut events = Vec::new();
    lock(&shared.hub).leave(id, &mut events);
    shared.emit(events);
    let _ = to.shutdown().await;
}

async fn replicate(
    shared: Arc<Shared>,
    access: Access,
    peer: Option<PeerIdentity>,
    mut cursor: Cursor,
    mut from: Reader,
    mut to: Writer,
) {
    let (relayed, mut downs) = mpsc::channel::<Down>(OUTBOX);
    // The replica's participant ids to ours.
    let mut participants: BTreeMap<u64, u64> = BTreeMap::new();
    let writer = async {
        let mut changed = shared.changed.subscribe();
        loop {
            // Marks what this fetch covers before it reads.
            changed.borrow_and_update();
            let fetched = {
                let shared = Arc::clone(&shared);
                tokio::task::spawn_blocking(move || {
                    lock(&shared.source).records_since(&cursor, RECORDS_BYTES)
                })
                .await
            };
            let (bytes, next) = match fetched {
                Ok(Ok(fetched)) => fetched,
                Ok(Err(e)) => {
                    // The replica can do nothing but stop: say why.
                    let refusal = match e {
                        kraxn::Error::OtherLog { found } => Some(Refusal::OtherLog { log: found }),
                        kraxn::Error::Diverged => Some(Refusal::Diverged),
                        kraxn::Error::Released { first_row } => {
                            Some(Refusal::Released { first_row })
                        }
                        _ => None,
                    };
                    if let Some(refusal) = refusal {
                        let _ = wire::write(&mut to, &Down::Refused(refusal)).await;
                    }
                    return;
                }
                Err(_) => return,
            };
            if !bytes.is_empty() {
                // Whole records in frames a client reads.
                for run in kraxn::split_records(&bytes, RECORDS_FRAME) {
                    let down = Down::Records {
                        bytes: run.to_vec(),
                        cursor: next,
                    };
                    if wire::write(&mut to, &down).await.is_err() {
                        return;
                    }
                }
                cursor = next;
                // Relayed frames go on while the replica catches up.
                while let Ok(down) = downs.try_recv() {
                    if wire::write(&mut to, &down).await.is_err() {
                        return;
                    }
                }
                continue;
            }
            tokio::select! {
                result = changed.changed() => if result.is_err() { return },
                Some(down) = downs.recv() => {
                    if wire::write(&mut to, &down).await.is_err() {
                        return;
                    }
                }
            }
        }
    };
    let reader = async {
        while let Ok(Some(relay)) = wire::read::<Relay>(&mut from, RELAY_LIMIT).await {
            let mut events = Vec::new();
            match relay {
                Relay::Join {
                    participant,
                    access: theirs,
                    size,
                } => {
                    if participants.len() >= MAX_RELAYED && !participants.contains_key(&participant)
                    {
                        continue;
                    }
                    let route = Route::Relay {
                        to: relayed.clone(),
                        remote: participant,
                    };
                    let ours =
                        lock(&shared.hub).join(theirs.min(access), route, None, size, &mut events);
                    // A join again under the same id replaces the first.
                    if let Some(old) = participants.insert(participant, ours) {
                        lock(&shared.hub).leave(old, &mut events);
                    }
                }
                Relay::Up { participant, up } => {
                    if let (Some(&ours), Some(up)) =
                        (participants.get(&participant), wire::decode::<Up>(&up))
                    {
                        lock(&shared.hub).up(ours, up, &mut events);
                    }
                }
                Relay::Leave { participant } => {
                    if let Some(ours) = participants.remove(&participant) {
                        lock(&shared.hub).leave(ours, &mut events);
                    }
                }
                Relay::Acknowledge { cursor, ended } => {
                    let held = {
                        let shared = Arc::clone(&shared);
                        tokio::task::spawn_blocking(move || lock(&shared.source).rows_held(&cursor))
                            .await
                    };
                    if let Ok(Ok(rows)) = held {
                        events.push(Event::Replicated {
                            peer: peer.clone(),
                            cursor,
                            rows,
                            ended,
                        });
                    }
                }
            }
            shared.emit(events);
        }
    };
    tokio::select! {
        () = writer => {}
        () = reader => {}
        () = shared.withdrawn() => {}
    }
    let mut events = Vec::new();
    for ours in participants.into_values() {
        lock(&shared.hub).leave(ours, &mut events);
    }
    shared.emit(events);
    let _ = to.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::time::Duration;

    use kraxn::{MemStore, Options};

    use super::*;
    use crate::{Dial, Duplex, Error, View, follow};

    /// Hands every stream it opens to `server` as the host would, with
    /// `access`, over in-memory pipes.
    struct Piped {
        server: Arc<Server>,
        access: Access,
    }

    impl Dial for Piped {
        fn open(&self) -> Pin<Box<dyn Future<Output = Result<Duplex, Error>> + Send + '_>> {
            let (client, served) = tokio::io::duplex(1 << 16);
            let (from, to) = tokio::io::split(served);
            let (server, access) = (Arc::clone(&self.server), self.access);
            tokio::spawn(async move { server.serve_stream(from, to, None, access).await });
            let (from, to) = tokio::io::split(client);
            Box::pin(async move { Ok(Duplex::new(to, from)) })
        }
    }

    const DIMS: Dimensions = Dimensions { cols: 20, rows: 5 };

    fn recorder() -> Arc<Mutex<Recorder<MemStore>>> {
        let recorder = Recorder::create(
            MemStore::default(),
            LogId([7; 16]),
            DIMS,
            0,
            Options::default(),
        )
        .unwrap();
        Arc::new(Mutex::new(recorder))
    }

    fn detached() -> Arc<Server> {
        let runtime = Runtime::new(weida::RuntimeConfig::default()).unwrap();
        Arc::new(Server::detached(&runtime, |_, _, _| None))
    }

    fn record(recorder: &Mutex<Recorder<MemStore>>, session: &Session, at: u64, bytes: &[u8]) {
        let mut recorder = lock(recorder);
        let (from, mut out) = (recorder.position(), Output::default());
        recorder.output(at, bytes, &mut out).unwrap();
        session.output(from, &out, recorder.history_start()..recorder.row_count());
    }

    async fn next(view: &mut View) -> Down {
        tokio::time::timeout(Duration::from_secs(5), view.next())
            .await
            .expect("a frame within 5 s")
            .expect("the stream goes on")
    }

    /// Joins session `s` with `asked` over a stream given `given`, records
    /// output, and says whether the viewer got the lease before it.
    async fn controls(given: Access, asked: Access) -> bool {
        let server = detached();
        let recorder = recorder();
        let session = server.publish("s", Arc::clone(&recorder), SizePolicy::Latest);
        let dial = Piped {
            server: Arc::clone(&server),
            access: given,
        };
        let mut view = View::join(
            server.runtime(),
            &dial,
            "s",
            Target::NATIVE,
            10,
            None,
            asked,
        )
        .await
        .unwrap();
        assert!(matches!(next(&mut view).await, Down::Restore { .. }));
        record(&recorder, &session, 1, b"hello");
        let mut control = false;
        loop {
            match next(&mut view).await {
                Down::Live { bytes, .. } => {
                    assert!(bytes.windows(5).any(|w| w == b"hello"));
                    return control;
                }
                Down::Control(c) => control = c,
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_stream_handed_over_serves_a_viewer() {
        assert!(controls(Access::Control, Access::Control).await);
    }

    #[tokio::test]
    async fn a_viewer_gets_the_lower_of_what_it_asks_and_what_it_is_given() {
        assert!(!controls(Access::Control, Access::View).await);
        assert!(!controls(Access::View, Access::Control).await);
        assert!(!controls(Access::View, Access::View).await);
    }

    #[tokio::test]
    async fn a_refused_hello_ends_the_stream_without_a_welcome() {
        let server = detached();
        let dial = Piped {
            server: Arc::clone(&server),
            access: Access::Control,
        };
        let joined = View::join(
            server.runtime(),
            &dial,
            "none",
            Target::NATIVE,
            0,
            None,
            Access::View,
        )
        .await;
        assert!(matches!(joined, Err(Error::Io(_))));
    }

    #[tokio::test]
    async fn a_replica_acknowledges_the_end_of_the_log() {
        let upstream = detached();
        let recorder = recorder();
        let mut session = upstream.publish("s", Arc::clone(&recorder), SizePolicy::Latest);
        record(&recorder, &session, 1, b"a\r\nb\r\n");
        {
            let mut recorder = lock(&recorder);
            recorder.finish(2).unwrap();
        }
        session.changed();
        let archive = detached();
        let replica = Arc::new(Mutex::new(Replica::open(MemStore::default()).unwrap()));
        let dial = Piped {
            server: Arc::clone(&upstream),
            access: Access::View,
        };
        let _following = follow(&archive, "copy", replica, dial, "s", SizePolicy::Latest);
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(Event::Replicated { ended: true, .. }) = session.event().await {
                    return;
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "the replica acknowledges the end");
    }
}
