//! The runtime thread, the command loop and the front-end handle.

mod commands;
mod hydrate;
mod rtm;

use self::commands::{OutboxRetry, QueuedMutation};
use self::hydrate::*;

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::AbortHandle;

use crate::api::{ApiError, SlackApi};
use crate::auth::Session;
use crate::backend::Backend;
use crate::backfill::{
    BACKFILL_PAUSED_KEY, BACKFILL_SYNCED_KEY, Backfill, BackfillControl, PAGE_DELAY, SyncedMap,
    decode_synced_spans, wait_out_rate_limits,
};
use crate::fetcher::Fetcher;
use crate::rtm::ConnectionState;
use crate::rtm::{ConnectParams, RtmClient, RtmConfig, RtmEvent};
use crate::runtime::shared_runtime;
use crate::store::{Store, StoreError};
use crate::types::event::MessageEvent;
use crate::types::time::now_epoch_secs;
use crate::types::{
    BotId, BotProfile, ChannelId, ConversationKind, Message, MessageSubtype, SlackEvent, TeamId,
    Ts, UserId,
};
use crate::unfurl::{Unfurls, event_messages};
use crate::{
    ChannelCommand, CollabCommand, Command, Event, FailedMutation, HUDDLE_MEDIA_CHANNEL_CAPACITY,
    HistoryRangeOutcome, HuddleCommand, HuddleEvent, HuddleMediaEvent, MessagingCommand,
    WorkspaceCommand, apply_event,
};

/// The store shared between the core (writer) and front-ends (readers).
///
/// SQLite is blocking: front-ends should lock it off their UI thread (or keep reads short). The
/// core's own front-end queries (search, catch-up, semantic hydration) read a file-backed store
/// through private read-only connections, so however long they run they never hold this lock.
pub type SharedStore = Arc<Mutex<Store>>;

/// One front-end read of a [`SharedStore`], opened by [`read_store`].
pub(crate) enum StoreRead<'a> {
    /// A private read-only connection to the store's database file.
    Private(Store),
    /// An in-memory store, which no second connection can see, under its lock.
    Locked(MutexGuard<'a, Store>),
}

impl Deref for StoreRead<'_> {
    type Target = Store;

    fn deref(&self) -> &Store {
        match self {
            Self::Private(store) => store,
            Self::Locked(store) => store,
        }
    }
}

/// Opens `store` for one front-end query (search, catch-up, semantic hydration). A file-backed
/// store is read through a private read-only WAL connection, so the query runs while the core
/// applies websocket events under the store's lock (and never holds up a front-end's shared read
/// handle either): the lock is held only to look up the file.
pub(crate) fn read_store(store: &SharedStore) -> StoreRead<'_> {
    let path = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .path()
        .map(Path::to_path_buf);
    if let Some(path) = path {
        match Store::open_read_only(&path) {
            Ok(private) => return StoreRead::Private(private),
            Err(err) => tracing::warn!(
                path = %path.display(),
                %err,
                "could not open a private read connection; reading under the store lock"
            ),
        }
    }
    StoreRead::Locked(store.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Cloneable sender for front-end [`Command`]s into the core.
pub type CommandSender = UnboundedSender<Command>;
/// Ordered receiver for control and store-sync [`Event`]s emitted by the core.
pub type EventReceiver = UnboundedReceiver<Event>;
/// Bounded sender for high-frequency [`HuddleMediaEvent`]s (`try_send`, drops stale frames).
pub type HuddleMediaSender = mpsc::Sender<HuddleMediaEvent>;
/// Bounded receiver for high-frequency [`HuddleMediaEvent`]s emitted by active native huddles.
pub type HuddleMediaReceiver = mpsc::Receiver<HuddleMediaEvent>;

/// The orchestrator entry point.
pub struct Client;

impl Client {
    /// Starts the core for one signed-in workspace on a shared multi-thread tokio runtime.
    ///
    /// Connects the websocket immediately and hydrates the store (`client.userBoot`,
    /// `client.counts`, ...) concurrently in the background, feeding every inbound event into
    /// `store` and serving [`Command`]s until [`Command::Shutdown`] or until every command sender
    /// is dropped. The caller opens `store` (on disk for real sessions) so the location stays a
    /// front-end decision.
    pub fn start(session: Session, store: Store) -> std::io::Result<ClientHandle> {
        let api_base = session.api_base();
        Self::start_with_endpoints(
            session,
            store,
            api_base,
            crate::types::endpoints::WSS_PRIMARY.to_owned(),
        )
    }

    /// Starts the core against custom HTTP (`api_base`) and RTM WebSocket (`rtm_base_url`)
    /// endpoints. Production uses [`Client::start`]; integration tests use this seam to exercise
    /// the real [`SlackApi`], [`RtmClient`], and SQLite [`Store`] end-to-end against local mock
    /// servers without bypassing the wire adapters.
    pub fn start_with_endpoints(
        session: Session,
        store: Store,
        api_base: impl Into<String>,
        rtm_base_url: impl Into<String>,
    ) -> std::io::Result<ClientHandle> {
        let api_base = api_base.into();
        let rtm_base_url = rtm_base_url.into();
        let store: SharedStore = Arc::new(Mutex::new(store));
        let (command_tx, command_rx) = mpsc::unbounded();
        let (event_tx, event_rx) = mpsc::unbounded();
        let (huddle_media_tx, huddle_media_rx) = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
        let events = Emitter(event_tx);
        let thread_store = Arc::clone(&store);
        let handle = shared_runtime()?.handle().clone();
        let files = SlackApi::new(&api_base, session.xoxc_token.clone(), &session.d_cookie).ok();
        let fetcher = Fetcher::new(handle.clone(), files);
        let thread = std::thread::Builder::new()
            .name("slackless-core".into())
            .spawn(move || {
                handle.block_on(run_session(
                    session,
                    api_base,
                    rtm_base_url,
                    thread_store,
                    command_rx,
                    events,
                    huddle_media_tx,
                ));
            })?;
        Ok(ClientHandle {
            commands: command_tx,
            events: event_rx,
            huddle_media: huddle_media_rx,
            store,
            fetcher,
            thread,
        })
    }
}

/// The command sink is closed: the core has shut down.
#[derive(Debug, thiserror::Error)]
#[error("slackless core has shut down")]
pub struct Closed;

/// Unpacked channels and handles returned by [`ClientHandle::into_parts`].
pub struct ClientHandles {
    pub commands: CommandSender,
    pub events: EventReceiver,
    pub huddle_media: HuddleMediaReceiver,
    pub store: SharedStore,
    pub fetcher: Fetcher,
    pub thread: JoinHandle<()>,
}

/// A front-end's connection to a running core: a [`Command`] sender, an ordered [`Event`]
/// receiver, a bounded [`HuddleMediaEvent`] receiver, and the shared store. The channels are
/// `futures::channel::mpsc`, so any executor (GPUI's smol, a CLI's tokio) can drive them.
pub struct ClientHandle {
    commands: CommandSender,
    events: EventReceiver,
    huddle_media: HuddleMediaReceiver,
    store: SharedStore,
    fetcher: Fetcher,
    thread: JoinHandle<()>,
}

impl ClientHandle {
    pub fn send(&self, command: impl Into<Command>) -> Result<(), Closed> {
        self.commands
            .unbounded_send(command.into())
            .map_err(|_| Closed)
    }

    /// Downloads public assets (profile photos, emoji, icons) on the core runtime.
    pub fn fetcher(&self) -> Fetcher {
        self.fetcher.clone()
    }

    /// A cloneable command sender, e.g. for views that issue commands.
    pub fn commands(&self) -> CommandSender {
        self.commands.clone()
    }

    /// The ordered control/store event stream; ends when the core stops.
    pub fn events(&mut self) -> &mut EventReceiver {
        &mut self.events
    }

    /// The bounded high-frequency huddle media stream (video frames, tile close, audio levels).
    pub fn huddle_media(&mut self) -> &mut HuddleMediaReceiver {
        &mut self.huddle_media
    }

    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// Unpacks the handle into its owned channels, store, fetcher, and runtime thread handle so
    /// front-ends can move receivers into separate drain tasks and join the thread on quit.
    pub fn into_parts(self) -> ClientHandles {
        ClientHandles {
            commands: self.commands,
            events: self.events,
            huddle_media: self.huddle_media,
            store: self.store,
            fetcher: self.fetcher,
            thread: self.thread,
        }
    }

    /// Stops the core and waits for its thread to exit.
    pub fn shutdown(self) -> std::thread::Result<()> {
        let _ = self.commands.unbounded_send(Command::Shutdown);
        self.thread.join()
    }
}

/// Failures inside the core, reported to the front-end as [`Event`]s.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error(transparent)]
    Api(#[from] ApiError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("background task cancelled")]
    Cancelled,
}

/// The event sender.
#[derive(Debug, Clone)]
pub(crate) struct Emitter(pub UnboundedSender<Event>);

impl Emitter {
    /// `false` once the front-end dropped its receiver.
    pub fn emit(&self, event: Event) -> bool {
        self.0.unbounded_send(event).is_ok()
    }

    /// Whether the front-end dropped its receiver.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    pub fn report(&self, context: &str, err: CoreError) {
        match err {
            CoreError::Cancelled => {
                tracing::debug!(context, "core task cancelled");
            }
            CoreError::Api(ApiError::AuthExpired(code)) => {
                self.emit(Event::AuthExpired(code));
            }
            err => {
                self.emit(Event::Error(format!("{context}: {err}")));
            }
        }
    }
}

/// Structured concurrency registry: tracks all background tasks spawned by a [`Core`] instance
/// (removing each entry automatically on completion or abort) so [`Core::shutdown`] cancels every
/// in-flight task cleanly instead of leaking onto the shared runtime.
#[derive(Clone, Default)]
pub(crate) struct TaskTracker {
    inner: Arc<Mutex<TaskRegistry>>,
}

#[derive(Default)]
struct TaskRegistry {
    closed: bool,
    next_id: u64,
    handles: HashMap<u64, AbortHandle>,
}

struct RemoveOnDrop {
    inner: Arc<Mutex<TaskRegistry>>,
    id: u64,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handles
            .remove(&self.id);
    }
}

impl TaskTracker {
    /// Spawn `fut` on the current tokio runtime and register its [`AbortHandle`] until completion
    /// or [`Self::abort_all`]. Returns `None` once shutdown has closed the tracker.
    pub(crate) fn spawn<F>(&self, fut: F) -> Option<AbortHandle>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut reg = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if reg.closed {
            return None;
        }
        let id = reg.next_id;
        reg.next_id = reg.next_id.wrapping_add(1);
        let guard = RemoveOnDrop {
            inner: Arc::clone(&self.inner),
            id,
        };
        let handle = tokio::spawn(async move {
            let _guard = guard;
            fut.await;
        });
        let abort = handle.abort_handle();
        reg.handles.insert(id, abort.clone());
        Some(abort)
    }

    /// Close the tracker and abort every tracked background task.
    pub(crate) fn abort_all(&self) {
        let handles: Vec<AbortHandle> = {
            let mut reg = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            reg.closed = true;
            reg.handles.drain().map(|(_, h)| h).collect()
        };
        for handle in handles {
            handle.abort();
        }
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .handles
            .len()
    }
}

/// Lightweight cloned context handed to spawned command/background tasks, eliminating repeated
/// multi-field clone preambles across handlers.
#[derive(Clone)]
pub(super) struct TaskCtx<B: Backend> {
    pub backend: B,
    pub store: SharedStore,
    pub workspace: TeamId,
    pub events: Emitter,
    pub unfurls: Unfurls<B>,
    /// Connection epoch shared with [`Core::conn_epoch`].
    pub conn_epoch: Arc<AtomicU64>,
    /// Tickets for page-one Activity fetches: the boot (bodyless) fetch holds 0, each with-bodies
    /// page-one request takes the next number, and an answer is dropped once a newer ticket exists.
    pub activity_page_seq: Arc<AtomicU64>,
}

/// Runs a fallible store closure on tokio's blocking pool without panicking on cancellation.
pub(crate) async fn with_store<T, F>(store: &SharedStore, f: F) -> Result<T, CoreError>
where
    F: FnOnce(&mut Store) -> crate::store::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let store = Arc::clone(store);
    let task = tokio::task::spawn_blocking(move || {
        f(&mut store.lock().unwrap_or_else(PoisonError::into_inner))
    });
    match task.await {
        Ok(res) => res.map_err(CoreError::Store),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => Err(CoreError::Cancelled),
    }
}

/// Runs an infallible store closure on tokio's blocking pool, returning `None` if cancelled during
/// shutdown (only resuming unwinds on actual panics).
pub(crate) async fn with_store_opt<T, F>(store: &SharedStore, f: F) -> Option<T>
where
    F: FnOnce(&mut Store) -> T + Send + 'static,
    T: Send + 'static,
{
    let store = Arc::clone(store);
    let task = tokio::task::spawn_blocking(move || {
        f(&mut store.lock().unwrap_or_else(PoisonError::into_inner))
    });
    match task.await {
        Ok(value) => Some(value),
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(_) => None,
    }
}

async fn run_session(
    session: Session,
    api_base: String,
    rtm_base_url: String,
    store: SharedStore,
    commands: UnboundedReceiver<Command>,
    events: Emitter,
    huddle_media: HuddleMediaSender,
) {
    let api = match SlackApi::new(&api_base, session.xoxc_token.clone(), &session.d_cookie) {
        Ok(api) => api,
        Err(e) => return events.report("api client", e.into()),
    };
    let mut core = Core::new(
        api,
        store,
        session.team_id.clone(),
        events.clone(),
        huddle_media,
    )
    .await;

    // Start RTM immediately so live websocket events and front-end commands are responsive while
    // full workspace hydration runs concurrently in the background.
    let mut config =
        RtmConfig::new(ConnectParams::new(session.xoxc_token.clone()).with_team(&session.team_id));
    config.base_url = rtm_base_url;
    config.d_cookie = Some(session.d_cookie.clone());
    let rtm = match RtmClient::new(config) {
        Ok((client, rx, driver)) => {
            core.tasks.spawn(driver);
            core.rtm = Some(client);
            Some(rx)
        }
        Err(e) => {
            events.emit(Event::Error(format!("websocket: {e}")));
            None
        }
    };
    let hydrated = core.spawn_hydrate();
    // Every launch resumes the archive backfill from the stored spans, once hydration has
    // listed the conversations.
    core.spawn_workspace_backfill(true, hydrated);
    run(core, commands, rtm).await;
}

/// Serves commands and websocket events until shutdown. Websocket events are applied in
/// arrival order; commands run as their own tasks so a slow request never stalls the socket.
pub(crate) async fn run<B: Backend>(
    mut core: Core<B>,
    mut commands: UnboundedReceiver<Command>,
    mut rtm: Option<tokio::sync::mpsc::Receiver<RtmEvent>>,
) {
    loop {
        tokio::select! {
            command = commands.next() => match command {
                None | Some(Command::Shutdown) => break,
                Some(command) => core.handle(command).await,
            },
            event = next_rtm(&mut rtm) => {
                match &event {
                    RtmEvent::State(
                        ConnectionState::Disconnected { .. }
                        | ConnectionState::Reconnecting { .. },
                    ) => core.offline_retry.set_connected(false),
                    RtmEvent::State(ConnectionState::Connected { .. }) => {
                        core.offline_retry.set_connected(true);
                    }
                    _ => {}
                }
                core.on_rtm(event).await;
            }
        }
    }
    core.shutdown().await;
}

/// The next websocket event; pends forever once the socket stream has ended.
async fn next_rtm(rtm: &mut Option<tokio::sync::mpsc::Receiver<RtmEvent>>) -> RtmEvent {
    if let Some(rx) = rtm
        && let Some(event) = rx.recv().await
    {
        return event;
    }
    *rtm = None;
    std::future::pending().await
}

#[derive(Default)]
pub(super) struct HuddleSlot {
    /// Atomic generation counter checked lock-free by the 60Hz huddle media watcher.
    pub generation: Arc<AtomicU64>,
    pub joining: bool,
    pub joining_channel: Option<ChannelId>,
    pub handle: Option<crate::huddle::HuddleHandle>,
    pub call_id: Option<String>,
}

struct ExplicitBackfill {
    /// `Some(include_threads)` when a workspace backfill runs (or follows a channel's).
    workspace: Option<bool>,
    handle: AbortHandle,
}

type HistoryJumpMap = Arc<Mutex<HashMap<ChannelId, (u64, Option<AbortHandle>)>>>;
type DraftKey = (ChannelId, Option<Ts>);
type MessageMutationKey = (ChannelId, Ts, &'static str);

/// Automatic capped-backoff re-flush scheduler for online-parked `offline_queue` mutations
/// (`EditMessage`, `DeleteMessage`, `SetPinned`, `MarkRead`, `MarkUnread`).
#[derive(Clone, Default)]
pub(in crate::client) struct OfflineQueueRetry(pub(super) Arc<Mutex<OfflineRetryState>>);

pub(super) struct OfflineRetryState {
    /// Whether the workspace RTM session is currently considered connected (defaults to `true` to
    /// match `Core::is_offline == false` at startup).
    pub connected: bool,
    /// Zero-based index into the bounded backoff schedule for the next scheduled retry.
    pub attempt: usize,
    /// Active retry timer task handle, if any.
    pub pending: Option<AbortHandle>,
    /// Monotonic activity counter bumped on every schedule/reset so an in-flight flush pass
    /// finishing with `Proceed` does not cancel a retry armed concurrently by a newly parked item.
    pub generation: u64,
    /// Monotonic timer identity bumped only when `pending` is replaced or aborted.
    pub timer_gen: u64,
}

impl Default for OfflineRetryState {
    fn default() -> Self {
        Self {
            connected: true,
            attempt: 0,
            pending: None,
            generation: 0,
            timer_gen: 0,
        }
    }
}

impl OfflineRetryState {
    /// Aborts the pending timer, if any (dropping an [`AbortHandle`] alone does not abort).
    pub(super) fn abort_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
    }
}

pub(crate) struct Core<B: Backend> {
    backend: B,
    store: SharedStore,
    workspace: TeamId,
    events: Emitter,
    huddle_media: HuddleMediaSender,
    backfill: Backfill<B>,
    backfills: HashMap<ChannelId, AbortHandle>,
    /// In-flight far-back history jumps (`FetchHistoryUntil`), keyed by channel so a later jump,
    /// cancel, or channel close stops spending API requests immediately. Each completed or aborted
    /// task removes its own entry via a drop guard.
    history_jumps: HistoryJumpMap,
    next_history_jump_id: u64,
    /// Active explicit archive backfill task (either whole-workspace or single-channel).
    explicit_backfill: Option<ExplicitBackfill>,
    /// Names the foreign channels shared-message unfurls point at (shared with `backfill`).
    unfurls: Unfurls<B>,
    /// Tracks all background tasks spawned by this core so `shutdown` aborts them cleanly.
    tasks: TaskTracker,
    rtm: Option<RtmClient>,
    /// DM peers whose presence is already covered: fetched once through `users.getPresence`
    /// and subscribed on the websocket. Every `presence_sub` frame replaces the whole
    /// subscription, so the accumulated set is resent as it grows.
    presence_peers: Arc<Mutex<Vec<UserId>>>,
    /// Ids already sent to `users.info` this session (found or permanently absent); transient
    /// transport/rate-limit failures release their id so a later view retries.
    users_asked: Arc<Mutex<HashSet<UserId>>>,
    /// Team ids already sent to `team.info` this session (found or not): each is asked
    /// once. Shared with spawned tasks, which compute the ids off the `&self` borrow.
    teams_asked: Arc<Mutex<HashSet<TeamId>>>,
    /// Conversation ids already requested for live auto-hydration (`conversations.info` +
    /// `conversations.members` for MPIMs) this session; transient failures release their id.
    conversations_asked: Arc<Mutex<HashSet<ChannelId>>>,
    /// Bot profiles read through `bots.info` or SQLite cache this session (shared between
    /// `attach_bot_profile` and `Command::ResolveBots`).
    bots: Arc<Mutex<HashMap<BotId, BotProfile>>>,
    /// Bot ids already requested via `bots.info` this session (found or permanently absent);
    /// transient transport/rate-limit failures release their id so a later message retries.
    bots_asked: Arc<Mutex<HashSet<BotId>>>,
    /// Signed-in user id learned from `client.userBoot` (used to mirror self profile/presence).
    self_user_id: Arc<Mutex<Option<UserId>>>,
    /// Recently issued `client_token` values for outbound interactive requests (`chat.command`,
    /// `blocks.actions`, `chat.attachmentAction`), used to gate `dialog_opened` so dialogs
    /// triggered by other Slack clients do not pop up here (`docs/research/api-apps-blocks.md`).
    recent_client_tokens: Arc<Mutex<VecDeque<(String, std::time::Instant)>>>,
    /// Cloud-synced draft per `(channel, thread_ts)` target with its conflict token
    /// (`drafts.list` / `drafts.create` / `drafts.update` / `drafts.delete`).
    cloud_drafts: Arc<Mutex<HashMap<DraftKey, crate::api::DraftHandle>>>,
    /// Monotonic sequence bumped on every local `sync_draft` write so an in-flight `drafts.list`
    /// never overwrites or wipes a target whose draft changed while the list was in flight.
    draft_sync_seq: Arc<AtomicU64>,
    /// Per-target latest `draft_sync_seq` written by `sync_draft`.
    draft_dirty_seq: Arc<Mutex<HashMap<DraftKey, u64>>>,
    /// Per-target latest `draft_sync_seq` enqueued by `sync_draft` (recorded synchronously
    /// before spawning so older tasks that wake after a newer write bail out instead of
    /// clobbering or resurrecting deleted drafts).
    draft_pending_seq: Arc<Mutex<HashMap<DraftKey, u64>>>,
    /// Per-target count of currently active `sync_draft` tasks (incremented synchronously before
    /// spawning and decremented unconditionally via an RAII drop guard) so `fetch_cloud_drafts`
    /// protects in-flight syncs without permanently blackholing targets on no-op or failed syncs.
    draft_in_flight: Arc<Mutex<HashMap<DraftKey, usize>>>,
    /// Per-target async mutexes serializing `SyncDraft` / `SyncThreadDraft` so concurrent edits
    /// never double-create.
    draft_locks: Arc<Mutex<HashMap<DraftKey, Arc<tokio::sync::Mutex<()>>>>>,
    /// Monotonic sequence bumped on every outbound `mark_read` call.
    mark_read_seq: Arc<AtomicU64>,
    /// Per-channel latest `mark_read_seq` dispatched so an older in-flight `conversations.mark`
    /// finishing out of order never overwrites a newer read/unread cursor in SQLite.
    mark_read_latest: Arc<Mutex<HashMap<ChannelId, u64>>>,
    /// Monotonic sequence bumped on every outbound `EditMessage`, `DeleteMessage`, or `SetPinned`
    /// command so an older in-flight mutation that fails transiently after a newer mutation for
    /// the same `(channel, ts)` never parks a stale overwrite into `offline_queue`.
    message_mutation_seq: Arc<AtomicU64>,
    /// Per-`(channel, ts, variant)` latest sequence number dispatched (`"EditMessage"`,
    /// `"SetPinned"`, `"DeleteMessage"`). `DeleteMessage` advances all three keys.
    message_mutation_latest: Arc<Mutex<HashMap<MessageMutationKey, u64>>>,
    /// The last do-not-disturb write still running: the next waits for it (see `spawn_ordered`).
    dnd_order: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    /// The last sidebar star or section move still running: the next waits for it.
    sections_order: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    /// Whether the RTM websocket is currently disconnected or reconnecting.
    is_offline: bool,
    /// Becomes `true` after the first RTM `Connected` transition so subsequent reconnects refresh
    /// `client.counts` and prefetch any messages missed while disconnected or asleep.
    has_connected_once: bool,
    /// Bumped on every RTM `Connected` (hello). A history request captures it when it starts; a
    /// page whose request began before the latest connect must not mark the tail verified.
    conn_epoch: Arc<AtomicU64>,
    /// Tickets for page-one Activity fetches: the boot fetch holds 0 and each with-bodies page-one
    /// request takes the next number, so a slower answer never overwrites the feed that superseded
    /// it (the boot fetch, or a previous filter's page one).
    activity_page_seq: Arc<AtomicU64>,
    /// Outgoing mutations persisted in SQLite `offline_queue`, flushed FIFO on reconnect.
    offline_queue: VecDeque<(i64, QueuedMutation)>,
    /// Serializes `offline_queue` flushes across reconnect flaps and manual retries so rows are
    /// never replayed concurrently before deletion.
    offline_flush_lock: Arc<tokio::sync::Mutex<()>>,
    /// Scheduled re-flush of `offline_queue` after a transient online mutation failure.
    offline_retry: OfflineQueueRetry,
    /// Serializes durable V13 `outbox` flushes per workspace so reconnect / manual flushes are
    /// strictly FIFO and idempotent.
    outbox_flush_lock: Arc<tokio::sync::Mutex<()>>,
    /// Scheduled re-flush of the outbox after a transient send failure while connected.
    outbox_retry: OutboxRetry,
    /// Outbox row ids already confirmed delivered to Slack whose SQLite deletion failed
    /// transiently, so subsequent flush passes retry deletion instead of replaying duplicates.
    outbox_delivered_ids: Arc<Mutex<HashSet<i64>>>,
    /// True Stealth Mode: suppresses outbound typing, read-cursor updates, and active presence
    /// (shared atomically with background offline-queue flushers).
    stealth_mode: Arc<AtomicBool>,
    /// When true (default), persist finalized huddle captions to local SQLite FTS5 (text-only).
    save_huddle_transcripts: Arc<AtomicBool>,
    /// Active native Chime audio huddle session slot (at most one per workspace, guarded by
    /// atomic generation counter so stale joins/watchers never clobber a newer session).
    huddle: Arc<Mutex<HuddleSlot>>,
}

impl<B: Backend> Core<B> {
    pub async fn new(
        backend: B,
        store: SharedStore,
        workspace: TeamId,
        events: Emitter,
        huddle_media: HuddleMediaSender,
    ) -> Self {
        let ws_init = workspace.clone();
        let init_events = events.clone();
        let (raw_offline, outbox_items, cached_bots, raw_synced, backfill_paused) =
            with_store(&store, move |s| {
                // A failed read is logged instead of silently becoming an empty queue, outbox, bot
                // cache or span map.
                fn load<T: Default>(what: &str, read: crate::store::Result<T>) -> T {
                    match read {
                        Ok(value) => value,
                        Err(err) => {
                            tracing::warn!(what, %err, "failed to read from the store");
                            T::default()
                        }
                    }
                }
                load(
                    "legacy offline sends",
                    commands::migrate_legacy_offline_sends(s, &ws_init).map(|_| ()),
                );
                let offline = load("offline_queue", s.list_offline(&ws_init));
                // Rows left `sending` by an unclean exit stay invisible to every flush until recovered.
                if let Err(err) = s.reset_outbox_sending_to_pending(&ws_init) {
                    tracing::warn!(%err, "failed to recover outbox rows left in sending");
                    init_events.report("outbox recovery", err.into());
                }
                let outbox = load("outbox", s.list_outbox(&ws_init));
                let bots = load("bot_profiles", s.bot_profiles(&ws_init));
                let synced = load(BACKFILL_SYNCED_KEY, s.local(&ws_init, BACKFILL_SYNCED_KEY));
                let paused = load(BACKFILL_PAUSED_KEY, s.local(&ws_init, BACKFILL_PAUSED_KEY));
                Ok((
                    offline,
                    outbox,
                    bots,
                    synced,
                    paused.as_deref() == Some("true"),
                ))
            })
            .await
            .unwrap_or_default();

        let persisted: VecDeque<(i64, QueuedMutation)> = raw_offline
            .into_iter()
            .filter_map(|(id, payload)| {
                serde_json::from_str::<QueuedMutation>(&payload)
                    .ok()
                    .map(|m| (id, m))
            })
            .collect();
        if !persisted.is_empty() {
            events.emit(Event::OfflineQueueChanged(persisted.len()));
        }
        if !outbox_items.is_empty() {
            events.emit(Event::OutboxUpdated(outbox_items));
        }

        let tasks = TaskTracker::default();
        let unfurls = Unfurls::new(
            backend.clone(),
            Arc::clone(&store),
            workspace.clone(),
            events.clone(),
            tasks.clone(),
        );
        let synced: SyncedMap = Arc::new(Mutex::new(decode_synced_spans(raw_synced)));
        let control = BackfillControl::new(workspace.clone());
        if backfill_paused {
            control.pause();
        }
        let conn_epoch = Arc::new(AtomicU64::new(0));
        let backfill = Backfill {
            backend: backend.clone(),
            store: Arc::clone(&store),
            workspace: workspace.clone(),
            events: events.clone(),
            synced,
            page_delay: PAGE_DELAY,
            unfurls: unfurls.clone(),
            control,
            conn_epoch: Arc::clone(&conn_epoch),
        };
        let offline_retry = OfflineQueueRetry::default();
        let outbox_retry = OutboxRetry::with_offline_retry(offline_retry.clone());
        Self {
            backend,
            store,
            workspace,
            events,
            huddle_media,
            backfill,
            backfills: HashMap::new(),
            history_jumps: Arc::new(Mutex::new(HashMap::new())),
            next_history_jump_id: 0,
            explicit_backfill: None,
            unfurls,
            tasks,
            rtm: None,
            presence_peers: Arc::new(Mutex::new(Vec::new())),
            users_asked: Arc::new(Mutex::new(HashSet::new())),
            teams_asked: Arc::new(Mutex::new(HashSet::new())),
            conversations_asked: Arc::new(Mutex::new(HashSet::new())),
            bots: Arc::new(Mutex::new(cached_bots)),
            bots_asked: Arc::new(Mutex::new(HashSet::new())),
            self_user_id: Arc::new(Mutex::new(None)),
            recent_client_tokens: Arc::new(Mutex::new(VecDeque::new())),
            cloud_drafts: Arc::new(Mutex::new(HashMap::new())),
            draft_sync_seq: Arc::new(AtomicU64::new(0)),
            draft_dirty_seq: Arc::new(Mutex::new(HashMap::new())),
            draft_pending_seq: Arc::new(Mutex::new(HashMap::new())),
            draft_in_flight: Arc::new(Mutex::new(HashMap::new())),
            draft_locks: Arc::new(Mutex::new(HashMap::new())),
            mark_read_seq: Arc::new(AtomicU64::new(0)),
            mark_read_latest: Arc::new(Mutex::new(HashMap::new())),
            message_mutation_seq: Arc::new(AtomicU64::new(0)),
            message_mutation_latest: Arc::new(Mutex::new(HashMap::new())),
            dnd_order: Arc::new(Mutex::new(None)),
            sections_order: Arc::new(Mutex::new(None)),
            is_offline: false,
            has_connected_once: false,
            conn_epoch,
            activity_page_seq: Arc::new(AtomicU64::new(0)),
            offline_queue: persisted,
            offline_flush_lock: Arc::new(tokio::sync::Mutex::new(())),
            offline_retry,
            outbox_flush_lock: Arc::new(tokio::sync::Mutex::new(())),
            outbox_retry,
            outbox_delivered_ids: Arc::new(Mutex::new(HashSet::new())),
            stealth_mode: Arc::new(AtomicBool::new(false)),
            save_huddle_transcripts: Arc::new(AtomicBool::new(true)),
            huddle: Arc::new(Mutex::new(HuddleSlot::default())),
        }
    }

    pub(super) fn ctx(&self) -> TaskCtx<B> {
        TaskCtx {
            backend: self.backend.clone(),
            store: Arc::clone(&self.store),
            workspace: self.workspace.clone(),
            events: self.events.clone(),
            unfurls: self.unfurls.clone(),
            conn_epoch: Arc::clone(&self.conn_epoch),
            activity_page_seq: Arc::clone(&self.activity_page_seq),
        }
    }

    fn spawn<F>(&self, context: &'static str, task: F)
    where
        F: Future<Output = Result<(), CoreError>> + Send + 'static,
    {
        spawn_tracked(&self.tasks, &self.events, context, task);
    }

    /// [`Self::spawn`] for a write Slack must apply in the order sent (`dnd.setSnooze` /
    /// `dnd.endSnooze`, a star then an unstar): each starts once the one sent before it on
    /// `order` has finished, so the last one wins.
    fn spawn_ordered<F>(
        &self,
        order: &Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        context: &'static str,
        task: F,
    ) where
        F: Future<Output = Result<(), CoreError>> + Send + 'static,
    {
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        let previous = order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(finished);
        self.spawn(context, async move {
            if let Some(previous) = previous {
                // Ends once the previous write finished, failed or was aborted.
                let _ = previous.await;
            }
            let result = task.await;
            drop(done);
            result
        });
    }

    async fn shutdown(&mut self) {
        let active = {
            let mut slot = self.huddle.lock().unwrap_or_else(PoisonError::into_inner);
            slot.generation.fetch_add(1, Ordering::AcqRel);
            slot.joining = false;
            slot.joining_channel = None;
            slot.call_id = None;
            slot.handle.take()
        };
        if let Some(handle) = active {
            handle
                .leave_and_wait(std::time::Duration::from_millis(1200))
                .await;
        }
        for (_, task) in self.backfills.drain() {
            task.abort();
        }
        if let Some(task) = self.explicit_backfill.take() {
            task.handle.abort();
        }
        self.outbox_retry.reset();
        self.offline_retry.set_connected(false);
        self.tasks.abort_all();
        if let Some(rtm) = self.rtm.take() {
            rtm.close();
        }
    }

    /// Mint a fresh `client_token` and remember it briefly so incoming `dialog_opened` frames
    /// triggered by other Slack clients are ignored (`docs/research/api-apps-blocks.md`).
    pub(super) fn mint_client_token(&self) -> String {
        const TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(120);
        const MAX_TOKENS: usize = 64;
        let token = crate::api::new_client_token();
        let now = std::time::Instant::now();
        let mut guard = self
            .recent_client_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while guard
            .front()
            .is_some_and(|(_, ts)| now.saturating_duration_since(*ts) > TOKEN_TTL)
        {
            guard.pop_front();
        }
        while guard.len() >= MAX_TOKENS {
            guard.pop_front();
        }
        guard.push_back((token.clone(), now));
        token
    }

    /// Returns `true` when `token` matches an interactive request issued by this core recently.
    pub(super) fn matches_recent_client_token(&self, token: &str) -> bool {
        const TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(120);
        if token.is_empty() {
            return false;
        }
        let now = std::time::Instant::now();
        let mut guard = self
            .recent_client_tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while guard
            .front()
            .is_some_and(|(_, ts)| now.saturating_duration_since(*ts) > TOKEN_TTL)
        {
            guard.pop_front();
        }
        if let Some(pos) = guard.iter().position(|(t, _)| t == token) {
            guard.remove(pos);
            true
        } else {
            false
        }
    }
}

pub(super) type ReadState = (Option<Ts>, Option<u32>, Option<u32>);

pub(super) fn read_state(conv: &crate::types::Conversation) -> ReadState {
    (
        conv.last_read.clone(),
        conv.unread_count,
        conv.unread_count_display,
    )
}

/// Strip stale read-cursor and unread-count fields from an incoming conversation snapshot
/// (`conversations.info`, `client.userBoot`, `client.dms`) before merging into `stored`, so a
/// delayed snapshot never rewinds a strictly newer local/RTM `last_read`, clobbers an in-flight
/// read-state change (including explicit Mark Unread), or overwrites unread counts after a newer
/// message arrived.
pub(super) fn preserve_newer_read_state(
    stored: &crate::types::Conversation,
    fresh: &mut crate::types::Conversation,
    read_state_changed_in_flight: bool,
) {
    let stored_last_read_is_newer = stored
        .last_read
        .as_ref()
        .zip(fresh.last_read.as_ref())
        .is_some_and(|(stored_lr, fresh_lr)| stored_lr > fresh_lr);
    let stored_latest_is_newer = stored
        .latest
        .as_ref()
        .zip(fresh.latest.as_ref())
        .is_some_and(|(stored_latest, fresh_latest)| stored_latest.ts() > fresh_latest.ts());
    if read_state_changed_in_flight || stored_last_read_is_newer {
        fresh.last_read = None;
        fresh.unread_count = None;
        fresh.unread_count_display = None;
    } else if stored_latest_is_newer {
        fresh.unread_count = None;
        fresh.unread_count_display = None;
    }
}

/// Snapshot the stored read-cursor and unread-count fields for `channel` before a REST call so
/// [`merge_conversation_preserving_read_state`] can detect in-flight read-state changes (including
/// explicit Mark Unread rewinds). Returns `None` only if reading the store fails.
pub(super) async fn snapshot_read_state<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: &ChannelId,
) -> Option<ReadState> {
    let ws = ctx.workspace.clone();
    let ch = channel.clone();
    with_store(&ctx.store, move |s| {
        Ok(s.conversation(&ws, &ch)?
            .map(|c| read_state(&c))
            .unwrap_or((None, None, None)))
    })
    .await
    .ok()
}

/// Merge `fresh` into the local store without rewinding a newer stored `last_read` or clobbering
/// an in-flight read-state change (compared against `pre_read_state` when captured before the REST
/// call).
pub(super) async fn merge_conversation_preserving_read_state<B: Backend>(
    ctx: &TaskCtx<B>,
    mut fresh: crate::types::Conversation,
    pre_read_state: Option<ReadState>,
) -> Result<(), CoreError> {
    let ws = ctx.workspace.clone();
    with_store(&ctx.store, move |s| {
        match s.conversation(&ws, &fresh.id) {
            Ok(Some(stored)) => {
                let changed_in_flight = pre_read_state
                    .as_ref()
                    .is_some_and(|pre| read_state(&stored) != *pre);
                preserve_newer_read_state(&stored, &mut fresh, changed_in_flight);
            }
            Ok(None) | Err(StoreError::Json(_)) => {}
            Err(err) => return Err(err),
        }
        s.merge_conversation(&ws, &fresh)
    })
    .await
}

pub(super) fn spawn_tracked<F>(
    tasks: &TaskTracker,
    events: &Emitter,
    context: &'static str,
    task: F,
) where
    F: Future<Output = Result<(), CoreError>> + Send + 'static,
{
    let events = events.clone();
    tasks.spawn(async move {
        if let Err(e) = task.await {
            events.report(context, e);
        }
    });
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
pub(in crate::client) mod regression_test_support {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures::StreamExt;
    use futures::channel::mpsc::{self, UnboundedReceiver};

    use super::tests::{FakeBackend, fake_core_parts};
    use super::{
        ApiError, Core, Event, HUDDLE_MEDIA_CHANNEL_CAPACITY, HuddleMediaSender, SharedStore,
    };
    use crate::api::{
        self, ActivityEntry, ActivityFeed, ActivityFeedFilter, ChannelBookmark, ClientCounts,
        CloudDraft, FilesFilter, MessageContent, Page, PinnedItem, PostedMessage, SavedItem,
        SavedMark, ScheduledMessage, ScheduledMessageCreated, SectionCreated, ThreadsView,
        UploadFile, UserBoot,
    };
    use crate::backend::{
        ChannelsBackend, CollabBackend, FilesBackend, HuddleBackend, MessagingBackend,
        UsersBackend, WorkspaceBackend,
    };
    use crate::types::{
        Block, ChannelId, ChannelSection, Conversation, DndStatus, File, Message, Team, TeamId, Ts,
        User, UserId, UserPresence,
    };

    fn test_media_tx() -> HuddleMediaSender {
        mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY).0
    }

    pub(in crate::client) async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !cond() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for: {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub(in crate::client) async fn next_event(rx: &mut UnboundedReceiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(3), rx.next())
            .await
            .expect("timed out waiting for event")
            .expect("event stream closed")
    }

    pub(in crate::client) async fn new_core(
        backend: RegressionBackend,
    ) -> (
        Core<RegressionBackend>,
        SharedStore,
        UnboundedReceiver<Event>,
    ) {
        let (store, events, rx) = fake_core_parts();
        let core = Core::new(
            backend,
            Arc::clone(&store),
            TeamId::from("T1"),
            events,
            test_media_tx(),
        )
        .await;
        (core, store, rx)
    }

    type SavedUpdateCall = (ChannelId, Ts, Option<SavedMark>, Option<Option<u64>>);
    type DraftCreateCall = (ChannelId, Option<Ts>, Vec<Block>);
    type DraftUpdateCall = (api::DraftHandle, ChannelId, Option<Ts>, Vec<Block>);

    #[derive(Default)]
    pub(crate) struct RegressionState {
        pub user_boot: Option<UserBoot>,
        pub dm_list: Option<Vec<Conversation>>,
        pub cloud_drafts: Vec<CloudDraft>,
        pub draft_creates: Vec<DraftCreateCall>,
        pub draft_updates: Vec<DraftUpdateCall>,
        pub draft_deletes: Vec<api::DraftHandle>,
        pub mark_calls: Vec<(ChannelId, Ts)>,
        pub fail_next_mark_read: Option<ApiError>,
        pub mark_all_read_calls: usize,
        pub counts: ClientCounts,
        pub save_file_calls: Vec<(String, Option<u64>)>,
        pub save_file_error: Option<String>,
        pub saved_update_calls: Vec<SavedUpdateCall>,
        pub posted_messages: Vec<(ChannelId, String)>,
        pub post_message_channel_override: Option<ChannelId>,
        pub on_post_message: Option<Arc<dyn Fn() + Send + Sync>>,
        pub reaction_events: Vec<(&'static str, ChannelId, Ts, String)>,
        pub reaction_gate: Option<Arc<tokio::sync::Notify>>,
        pub fail_next_add_reaction_transient: bool,
        pub info_response: Option<Conversation>,
        pub on_conversation_info: Option<Arc<dyn Fn() + Send + Sync>>,
        pub set_topic_response: Option<Conversation>,
        pub on_set_topic: Option<Arc<dyn Fn() + Send + Sync>>,
        pub members_gate: Option<Arc<tokio::sync::Notify>>,
        pub members_entered: usize,
    }

    /// Thin wrapper over [`FakeBackend`] allowing focused regression tests in sibling modules to
    /// inspect and control specific backend endpoints without editing `client/tests.rs`.
    #[derive(Clone, Default)]
    pub(crate) struct RegressionBackend {
        inner: FakeBackend,
        pub state: Arc<Mutex<RegressionState>>,
    }

    impl WorkspaceBackend for RegressionBackend {
        async fn user_boot(&self) -> api::Result<UserBoot> {
            if let Some(boot) = self.state.lock().unwrap().user_boot.clone() {
                return Ok(boot);
            }
            self.inner.user_boot().await
        }
        async fn counts(&self) -> api::Result<ClientCounts> {
            Ok(self.state.lock().unwrap().counts.clone())
        }
        async fn users(&self) -> api::Result<Vec<User>> {
            self.inner.users().await
        }
        async fn channel_sections(&self) -> api::Result<Vec<ChannelSection>> {
            self.inner.channel_sections().await
        }
        async fn custom_emoji(&self) -> api::Result<HashMap<String, String>> {
            self.inner.custom_emoji().await
        }
        async fn dm_list(&self) -> api::Result<Vec<Conversation>> {
            if let Some(dms) = self.state.lock().unwrap().dm_list.clone() {
                return Ok(dms);
            }
            self.inner.dm_list().await
        }
        async fn channel_memberships(&self) -> api::Result<Vec<Conversation>> {
            self.inner.channel_memberships().await
        }
        async fn team_info(&self, team: TeamId) -> api::Result<Team> {
            self.inner.team_info(team).await
        }
    }

    impl MessagingBackend for RegressionBackend {
        async fn history_page(
            &self,
            channel: ChannelId,
            latest: Option<Ts>,
            cursor: Option<String>,
        ) -> api::Result<Page<Message>> {
            self.inner.history_page(channel, latest, cursor).await
        }
        async fn replies_page(
            &self,
            channel: ChannelId,
            thread_ts: Ts,
            cursor: Option<String>,
        ) -> api::Result<Page<Message>> {
            self.inner.replies_page(channel, thread_ts, cursor).await
        }
        async fn messages_list(
            &self,
            ids: Vec<(ChannelId, Vec<Ts>)>,
        ) -> api::Result<HashMap<ChannelId, Vec<Message>>> {
            self.inner.messages_list(ids).await
        }
        async fn latest_message(&self, channel: ChannelId) -> api::Result<Option<Message>> {
            self.inner.latest_message(channel).await
        }
        async fn recent_history(
            &self,
            channel: ChannelId,
            limit: u32,
        ) -> api::Result<Vec<Message>> {
            self.inner.recent_history(channel, limit).await
        }
        async fn post_message(
            &self,
            channel: ChannelId,
            content: MessageContent,
            thread_ts: Option<Ts>,
            _broadcast: bool,
            client_msg_id: Option<String>,
        ) -> api::Result<PostedMessage> {
            let (seq, hook, canonical_channel) = {
                let mut st = self.state.lock().expect("regression state lock");
                let seq = st.posted_messages.len() + 1;
                st.posted_messages
                    .push((channel.clone(), content.text.clone()));
                (
                    seq,
                    st.on_post_message.take(),
                    st.post_message_channel_override.clone(),
                )
            };
            if let Some(hook) = hook {
                hook();
            }
            let ts = Ts::from(format!("1700000{seq:03}.000100").as_str());
            Ok(PostedMessage {
                channel: canonical_channel.unwrap_or(channel),
                ts: ts.clone(),
                message: Some(Message {
                    ts,
                    thread_ts,
                    text: content.text,
                    ..Default::default()
                }),
                client_msg_id,
            })
        }
        async fn add_reaction(&self, channel: ChannelId, ts: Ts, name: String) -> api::Result<()> {
            let (fail, gate) = {
                let mut st = self.state.lock().unwrap();
                if st.fail_next_add_reaction_transient {
                    st.fail_next_add_reaction_transient = false;
                    (true, None)
                } else {
                    (false, st.reaction_gate.clone())
                }
            };
            if fail {
                return Err(ApiError::Status {
                    status: 503,
                    body: "unavailable".into(),
                });
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            self.state
                .lock()
                .unwrap()
                .reaction_events
                .push(("add", channel, ts, name));
            Ok(())
        }
        async fn remove_reaction(
            &self,
            channel: ChannelId,
            ts: Ts,
            name: String,
        ) -> api::Result<()> {
            self.state
                .lock()
                .unwrap()
                .reaction_events
                .push(("remove", channel, ts, name));
            Ok(())
        }
        async fn threads_view(&self) -> api::Result<ThreadsView> {
            self.inner.threads_view().await
        }
        async fn activity_feed(
            &self,
            cursor: Option<String>,
            filter: ActivityFeedFilter,
        ) -> api::Result<ActivityFeed> {
            self.inner.activity_feed(cursor, filter).await
        }
        async fn activity_mark_read(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
            self.inner.activity_mark_read(entries).await
        }
        async fn activity_mark_unread(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
            self.inner.activity_mark_unread(entries).await
        }
        async fn activity_archive(&self, entries: Vec<ActivityEntry>) -> api::Result<()> {
            self.inner.activity_archive(entries).await
        }
        async fn mark_read(&self, channel: ChannelId, ts: Ts) -> api::Result<()> {
            let mut st = self.state.lock().unwrap();
            st.mark_calls.push((channel, ts));
            if let Some(err) = st.fail_next_mark_read.take() {
                return Err(err);
            }
            Ok(())
        }
        async fn mark_thread_read(
            &self,
            channel: ChannelId,
            thread_ts: Ts,
            ts: Ts,
        ) -> api::Result<()> {
            self.inner.mark_thread_read(channel, thread_ts, ts).await
        }
        async fn mark_all_read(&self) -> api::Result<()> {
            self.state.lock().unwrap().mark_all_read_calls += 1;
            Ok(())
        }
        async fn set_thread_subscribed(
            &self,
            channel: ChannelId,
            thread_ts: Ts,
            last_read: Ts,
            subscribed: bool,
        ) -> api::Result<()> {
            self.inner
                .set_thread_subscribed(channel, thread_ts, last_read, subscribed)
                .await
        }
        async fn pins(&self, channel: ChannelId) -> api::Result<Vec<PinnedItem>> {
            self.inner.pins(channel).await
        }
        async fn set_pinned(&self, channel: ChannelId, ts: Ts, pinned: bool) -> api::Result<()> {
            self.inner.set_pinned(channel, ts, pinned).await
        }
        async fn bookmarks(&self, channel: ChannelId) -> api::Result<Vec<ChannelBookmark>> {
            self.inner.bookmarks(channel).await
        }
        async fn add_bookmark(
            &self,
            channel: ChannelId,
            title: String,
            url: String,
        ) -> api::Result<()> {
            self.inner.add_bookmark(channel, title, url).await
        }
        async fn schedule_message(
            &self,
            channel: ChannelId,
            post_at: u64,
            content: MessageContent,
            thread_ts: Option<Ts>,
        ) -> api::Result<ScheduledMessageCreated> {
            self.inner
                .schedule_message(channel, post_at, content, thread_ts)
                .await
        }
        async fn scheduled_messages(&self) -> api::Result<Vec<ScheduledMessage>> {
            self.inner.scheduled_messages().await
        }
        async fn delete_scheduled_message(
            &self,
            channel: ChannelId,
            scheduled_message_id: String,
        ) -> api::Result<()> {
            self.inner
                .delete_scheduled_message(channel, scheduled_message_id)
                .await
        }
        async fn drafts_list(&self) -> api::Result<Vec<CloudDraft>> {
            Ok(self
                .state
                .lock()
                .expect("regression state lock")
                .cloud_drafts
                .clone())
        }
        async fn drafts_create(
            &self,
            channel: ChannelId,
            blocks: Vec<Block>,
        ) -> api::Result<Option<api::DraftHandle>> {
            self.drafts_create_in_thread(channel, None, blocks).await
        }
        async fn drafts_create_in_thread(
            &self,
            channel: ChannelId,
            thread_ts: Option<Ts>,
            blocks: Vec<Block>,
        ) -> api::Result<Option<api::DraftHandle>> {
            let mut st = self.state.lock().expect("regression state lock");
            st.draft_creates
                .push((channel.clone(), thread_ts.clone(), blocks.clone()));
            let n = st.draft_creates.len();
            let handle = api::DraftHandle {
                id: format!("DrReg{n:02}"),
                last_updated_ts: Some(format!("{n}.0000000")),
            };
            st.cloud_drafts
                .retain(|d| !(d.channel == channel && d.thread_ts == thread_ts));
            st.cloud_drafts.push(CloudDraft {
                id: handle.id.clone(),
                channel,
                thread_ts,
                text: String::new(),
                blocks,
                updated_secs: Some(1_700_000_000 + n as u64),
                last_updated_ts: handle.last_updated_ts.clone(),
            });
            Ok(Some(handle))
        }
        async fn drafts_update(
            &self,
            draft: api::DraftHandle,
            channel: ChannelId,
            blocks: Vec<Block>,
        ) -> api::Result<api::DraftHandle> {
            self.drafts_update_in_thread(draft, channel, None, blocks)
                .await
        }
        async fn drafts_update_in_thread(
            &self,
            draft: api::DraftHandle,
            channel: ChannelId,
            thread_ts: Option<Ts>,
            blocks: Vec<Block>,
        ) -> api::Result<api::DraftHandle> {
            let mut st = self.state.lock().expect("regression state lock");
            st.draft_updates.push((
                draft.clone(),
                channel.clone(),
                thread_ts.clone(),
                blocks.clone(),
            ));
            let n = st.draft_updates.len();
            let updated = api::DraftHandle {
                last_updated_ts: Some(format!("{n}.5000000")),
                ..draft
            };
            st.cloud_drafts.retain(|d| d.id != updated.id);
            st.cloud_drafts.push(CloudDraft {
                id: updated.id.clone(),
                channel,
                thread_ts,
                text: String::new(),
                blocks,
                updated_secs: Some(1_700_000_100 + n as u64),
                last_updated_ts: updated.last_updated_ts.clone(),
            });
            Ok(updated)
        }
        async fn drafts_delete(&self, draft: api::DraftHandle) -> api::Result<()> {
            let mut st = self.state.lock().expect("regression state lock");
            st.draft_deletes.push(draft.clone());
            st.cloud_drafts.retain(|d| d.id != draft.id);
            Ok(())
        }
        async fn saved_list(&self, _filter: &'static str) -> api::Result<Vec<SavedItem>> {
            Ok(Vec::new())
        }
        async fn saved_update(
            &self,
            channel: ChannelId,
            ts: Ts,
            mark: Option<SavedMark>,
            date_due: Option<Option<u64>>,
        ) -> api::Result<()> {
            self.state
                .lock()
                .unwrap()
                .saved_update_calls
                .push((channel, ts, mark, date_due));
            Ok(())
        }
        async fn save_file(&self, file_id: String, date_due: Option<u64>) -> api::Result<()> {
            let mut st = self.state.lock().unwrap();
            st.save_file_calls.push((file_id, date_due));
            if let Some(err) = st.save_file_error.clone() {
                return Err(ApiError::Slack(err));
            }
            Ok(())
        }
    }

    impl ChannelsBackend for RegressionBackend {
        async fn conversation_info(&self, channel: ChannelId) -> api::Result<Conversation> {
            let (hook, resp) = {
                let mut st = self.state.lock().expect("regression state lock");
                (st.on_conversation_info.take(), st.info_response.clone())
            };
            if let Some(hook) = hook {
                hook();
            }
            if let Some(conv) = resp {
                return Ok(conv);
            }
            self.inner.conversation_info(channel).await
        }
        async fn conversation_members(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
            let gate = {
                let mut st = self.state.lock().unwrap();
                st.members_entered += 1;
                st.members_gate.clone()
            };
            if let Some(gate) = gate {
                gate.notified().await;
            }
            self.inner.conversation_members(channel).await
        }
        async fn leave_conversation(&self, channel: ChannelId) -> api::Result<()> {
            self.inner.leave_conversation(channel).await
        }
        async fn move_channel(
            &self,
            insert: Option<(String, ChannelId)>,
            remove: Option<(String, ChannelId)>,
        ) -> api::Result<()> {
            self.inner.move_channel(insert, remove).await
        }
        async fn join_conversation(&self, channel: ChannelId) -> api::Result<Conversation> {
            self.inner.join_conversation(channel).await
        }
        async fn set_topic(&self, channel: ChannelId, topic: String) -> api::Result<Conversation> {
            let (hook, resp) = {
                let mut st = self.state.lock().expect("regression state lock");
                (st.on_set_topic.take(), st.set_topic_response.clone())
            };
            if let Some(hook) = hook {
                hook();
            }
            if let Some(conv) = resp {
                return Ok(conv);
            }
            self.inner.set_topic(channel, topic).await
        }
        async fn set_purpose(
            &self,
            channel: ChannelId,
            purpose: String,
        ) -> api::Result<Conversation> {
            self.inner.set_purpose(channel, purpose).await
        }
        async fn channel_managers(&self, channel: ChannelId) -> api::Result<Vec<UserId>> {
            self.inner.channel_managers(channel).await
        }
        async fn open_dm(&self, users: Vec<UserId>) -> api::Result<Conversation> {
            self.inner.open_dm(users).await
        }
        async fn create_section(&self, name: String) -> api::Result<SectionCreated> {
            self.inner.create_section(name).await
        }
        async fn rename_section(
            &self,
            section: String,
            name: String,
            emoji: String,
        ) -> api::Result<()> {
            self.inner.rename_section(section, name, emoji).await
        }
        async fn delete_section(&self, section: String) -> api::Result<()> {
            self.inner.delete_section(section).await
        }
        async fn set_starred(&self, channel: ChannelId, starred: bool) -> api::Result<()> {
            self.inner.set_starred(channel, starred).await
        }
        async fn create_channel(
            &self,
            name: String,
            is_private: bool,
        ) -> api::Result<Conversation> {
            self.inner.create_channel(name, is_private).await
        }
    }

    impl UsersBackend for RegressionBackend {
        async fn user_info(&self, user: UserId) -> api::Result<User> {
            self.inner.user_info(user).await
        }
        async fn user_presence(&self, user: UserId) -> api::Result<UserPresence> {
            self.inner.user_presence(user).await
        }
        async fn set_notification_pref(
            &self,
            channel: ChannelId,
            name: &'static str,
            value: &'static str,
        ) -> api::Result<()> {
            self.inner.set_notification_pref(channel, name, value).await
        }
        async fn dnd_info(&self, user: UserId) -> api::Result<DndStatus> {
            self.inner.dnd_info(user).await
        }
        async fn self_dnd_info(&self) -> api::Result<DndStatus> {
            self.inner.self_dnd_info().await
        }
        async fn set_dnd_snooze(&self, minutes: u32) -> api::Result<DndStatus> {
            self.inner.set_dnd_snooze(minutes).await
        }
        async fn end_dnd_snooze(&self) -> api::Result<DndStatus> {
            self.inner.end_dnd_snooze().await
        }
    }

    impl FilesBackend for RegressionBackend {
        async fn files(&self, filter: FilesFilter) -> api::Result<Vec<File>> {
            self.inner.files(filter).await
        }
        async fn upload_files(
            &self,
            channel: ChannelId,
            thread_ts: Option<Ts>,
            content: Option<MessageContent>,
            files: Vec<UploadFile>,
        ) -> api::Result<Vec<File>> {
            self.inner
                .upload_files(channel, thread_ts, content, files)
                .await
        }
    }

    impl CollabBackend for RegressionBackend {
        async fn create_canvas(&self, channel: ChannelId) -> api::Result<String> {
            self.inner.create_canvas(channel).await
        }
    }

    impl HuddleBackend for RegressionBackend {}
}
