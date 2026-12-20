//! Persisted offline mutation queue (`offline_queue`) and durable send outbox (`outbox`, V13)
//! with idempotent sequential FIFO flushing on reconnect and capped-backoff re-flush after a
//! transient failure while connected.

use std::time::Duration;

use super::super::*;
use super::messaging::{mark_read_and_store, post_message_and_store};
use crate::api::new_client_msg_id;
use crate::outbox::{OutboxPayload, decode_outbox_payload, is_transient_send_error};
use crate::store::{NewOutboxItem, OutboxItem};

/// Delay before the first automatic outbox re-flush after a transient send failure.
const OUTBOX_RETRY_INITIAL: Duration = Duration::from_secs(5);
/// Ceiling of the automatic outbox re-flush backoff.
const OUTBOX_RETRY_MAX: Duration = Duration::from_secs(5 * 60);

/// Bounded backoff delays for automatic re-flush of online-parked `offline_queue` mutations.
pub(in crate::client) const OFFLINE_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

/// Returns the backoff delay for `attempt` (0-indexed), or `None` once max retries are exhausted.
pub(in crate::client) fn offline_retry_delay(attempt: usize) -> Option<Duration> {
    OFFLINE_RETRY_DELAYS.get(attempt).copied()
}

/// The next re-flush backoff: double the previous delay, capped at [`OUTBOX_RETRY_MAX`].
pub(in crate::client) fn next_outbox_retry_delay(prev: Duration) -> Duration {
    prev.saturating_mul(2).min(OUTBOX_RETRY_MAX)
}

/// Automatic re-flush of the outbox after a flush pass stops on a transient send failure while
/// the socket stays connected. The backoff for the next retry and the single pending timer, so
/// overlapping flushes never pile up retries. A timer that fires while offline still runs its
/// pass: the HTTP API is independent of the websocket, and a failure just backs off further.
#[derive(Clone, Default)]
pub(in crate::client) struct OutboxRetry {
    inner: Arc<Mutex<RetryState>>,
    /// Linked `offline_queue` retry scheduler reset alongside `OutboxRetry::reset` on reconnect.
    offline_retry: Option<OfflineQueueRetry>,
}

struct RetryState {
    /// Backoff of the next retry; starts at [`OUTBOX_RETRY_INITIAL`].
    delay: Duration,
    /// The pending timer task, if any.
    pending: Option<AbortHandle>,
    /// Monotonic activity counter bumped on every [`OutboxRetry::schedule`],
    /// [`OutboxRetry::ensure_scheduled`], or [`OutboxRetry::reset`], so a flushing pass that
    /// finishes with `Flush::Proceed` does not cancel a retry armed concurrently by
    /// [`park_transient_send`].
    generation: u64,
    /// Monotonic timer identity bumped only when `pending` is replaced or aborted, so calling
    /// [`OutboxRetry::ensure_scheduled`] while a timer is already sleeping does NOT cause that
    /// timer to self-abort on wakeup and leave `pending` permanently stuck as `Some(...)`.
    timer_gen: u64,
}

impl Default for RetryState {
    fn default() -> Self {
        Self {
            delay: OUTBOX_RETRY_INITIAL,
            pending: None,
            generation: 0,
            timer_gen: 0,
        }
    }
}

impl OutboxRetry {
    /// Creates an [`OutboxRetry`] whose [`Self::reset`] also resets `offline_retry` on reconnect.
    pub(in crate::client) fn with_offline_retry(offline_retry: OfflineQueueRetry) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RetryState::default())),
            offline_retry: Some(offline_retry),
        }
    }

    /// Current schedule generation, captured before a flush pass snapshots pending items.
    fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Schedules the single re-flush with the current backoff (then doubles it), replacing any
    /// pending timer.
    fn schedule<B: Backend>(&self, flush: OutboxFlush<B>) {
        let mut state = self.lock();
        self.schedule_locked(&mut state, flush);
    }

    /// Ensures a re-flush timer is armed without replacing an already-pending timer or doubling
    /// its backoff before the first retry fires (e.g. when several sends fail concurrently).
    fn ensure_scheduled<B: Backend>(&self, flush: OutboxFlush<B>) {
        let mut state = self.lock();
        if state.pending.is_some() {
            // Bump activity generation so an in-flight `Flush::Proceed` does not cancel this timer,
            // while keeping `timer_gen` unchanged so the armed timer still runs when it wakes.
            state.generation = state.generation.wrapping_add(1);
            return;
        }
        self.schedule_locked(&mut state, flush);
    }

    fn schedule_locked<B: Backend>(&self, state: &mut RetryState, flush: OutboxFlush<B>) {
        state.generation = state.generation.wrapping_add(1);
        state.timer_gen = state.timer_gen.wrapping_add(1);
        let my_timer_gen = state.timer_gen;
        let delay = state.delay;
        state.delay = next_outbox_retry_delay(delay);
        state.abort_pending();
        let retry = self.clone();
        let tasks = flush.tasks.clone();
        state.pending = tasks.spawn(async move {
            tokio::time::sleep(delay).await;
            // Verify this timer was not superseded or reset while waking; otherwise a stale
            // wakeup could clear a newer timer's handle or run a duplicate flush pass.
            {
                let mut st = retry.lock();
                if st.timer_gen != my_timer_gen {
                    return;
                }
                st.pending = None;
            }
            flush.run().await;
        });
    }

    /// Cancels the pending re-flush and resets the backoff (a drained queue, or `Connected`,
    /// which flushes at once).
    pub(in crate::client) fn reset(&self) {
        {
            let mut state = self.lock();
            state.generation = state.generation.wrapping_add(1);
            state.timer_gen = state.timer_gen.wrapping_add(1);
            state.delay = OUTBOX_RETRY_INITIAL;
            state.abort_pending();
        }
        if let Some(ref offline_retry) = self.offline_retry {
            offline_retry.on_connected();
        }
    }

    /// Like [`Self::reset`], but keeps any retry timer armed *after* `expected_generation`
    /// (e.g. an item parked while a flush pass was delivering earlier items).
    fn reset_if_unchanged(&self, expected_generation: u64) {
        let mut state = self.lock();
        if state.generation == expected_generation {
            state.generation = state.generation.wrapping_add(1);
            state.timer_gen = state.timer_gen.wrapping_add(1);
            state.delay = OUTBOX_RETRY_INITIAL;
            state.abort_pending();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RetryState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl OfflineQueueRetry {
    /// Whether the workspace session is currently considered connected.
    pub(in crate::client) fn is_connected(&self) -> bool {
        self.lock().connected
    }

    /// Current schedule generation, captured before a flush or prune pass.
    pub(super) fn generation(&self) -> u64 {
        self.lock().generation
    }

    fn has_retries_remaining(&self) -> bool {
        self.lock().attempt < OFFLINE_RETRY_DELAYS.len()
    }

    /// Updates connection state; going disconnected cancels any pending retry timer and resets
    /// backoff attempts so retries wait for the next reconnect flush.
    pub(in crate::client) fn set_connected(&self, connected: bool) {
        let mut state = self.lock();
        state.connected = connected;
        if !connected {
            state.generation = state.generation.wrapping_add(1);
            state.timer_gen = state.timer_gen.wrapping_add(1);
            state.attempt = 0;
            state.abort_pending();
        }
    }

    /// Called on RTM `Connected`: marks connected, cancels any stale retry timer (since reconnect
    /// flushes `offline_queue` immediately), and resets the backoff budget.
    pub(in crate::client) fn on_connected(&self) {
        let mut state = self.lock();
        state.connected = true;
        state.generation = state.generation.wrapping_add(1);
        state.timer_gen = state.timer_gen.wrapping_add(1);
        state.attempt = 0;
        state.abort_pending();
    }

    /// Cancels any pending retry timer and resets the backoff budget.
    pub(in crate::client) fn reset(&self) {
        let mut state = self.lock();
        state.generation = state.generation.wrapping_add(1);
        state.timer_gen = state.timer_gen.wrapping_add(1);
        state.attempt = 0;
        state.abort_pending();
    }

    /// Like [`Self::reset`], but keeps any retry timer armed *after* `expected_generation`.
    pub(super) fn reset_if_unchanged(&self, expected_generation: u64) {
        let mut state = self.lock();
        if state.generation == expected_generation {
            state.generation = state.generation.wrapping_add(1);
            state.timer_gen = state.timer_gen.wrapping_add(1);
            state.attempt = 0;
            state.abort_pending();
        }
    }

    /// Arms a re-flush timer when connected if one is not already pending (without extending or
    /// superseding an already-armed timer). If a prior burst exhausted its retry budget, a newly
    /// parked mutation starts a fresh retry cycle.
    pub(super) fn ensure_scheduled<B: Backend>(&self, flush: OfflineQueueFlush<B>) {
        let mut state = self.lock();
        if !state.connected {
            return;
        }
        if state.pending.is_some() {
            state.generation = state.generation.wrapping_add(1);
            return;
        }
        if state.attempt >= OFFLINE_RETRY_DELAYS.len() {
            state.attempt = 0;
        }
        let _ = self.schedule_locked(&mut state, flush);
    }

    fn schedule<B: Backend>(&self, flush: OfflineQueueFlush<B>) -> bool {
        let mut state = self.lock();
        if !state.connected {
            return false;
        }
        self.schedule_locked(&mut state, flush)
    }

    fn schedule_locked<B: Backend>(
        &self,
        state: &mut OfflineRetryState,
        flush: OfflineQueueFlush<B>,
    ) -> bool {
        let Some(delay) = offline_retry_delay(state.attempt) else {
            return false;
        };
        state.generation = state.generation.wrapping_add(1);
        state.timer_gen = state.timer_gen.wrapping_add(1);
        let my_timer_gen = state.timer_gen;
        state.attempt += 1;
        state.abort_pending();
        let retry = self.clone();
        let tasks = flush.tasks.clone();
        state.pending = tasks.spawn(async move {
            tokio::time::sleep(delay).await;
            {
                let mut st = retry.lock();
                if st.timer_gen != my_timer_gen {
                    return;
                }
                st.pending = None;
                if !st.connected {
                    return;
                }
            }
            flush.run().await;
        });
        state.pending.is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OfflineRetryState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(in crate::client) fn has_pending(&self) -> bool {
        self.lock().pending.is_some()
    }
}

/// Serialized FIFO auto-retry flush pass for online-parked `offline_queue` mutations.
#[derive(Clone)]
pub(super) struct OfflineQueueFlush<B: Backend> {
    pub ctx: TaskCtx<B>,
    stealth_mode: Arc<AtomicBool>,
    offline_flush_lock: Arc<tokio::sync::Mutex<()>>,
    sections_order: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    pub retry: OfflineQueueRetry,
    tasks: TaskTracker,
}

impl<B: Backend> OfflineQueueFlush<B> {
    async fn run(&self) {
        if !self.retry.is_connected() {
            return;
        }
        let generation = self.retry.generation();
        let outcome = {
            let _guard = self.offline_flush_lock.lock().await;
            if !self.retry.is_connected() {
                return;
            }
            let ws = self.ctx.workspace.clone();
            match with_store(&self.ctx.store, move |s| s.list_offline(&ws)).await {
                Ok(rows) => {
                    let pending: Vec<(i64, QueuedMutation)> = rows
                        .into_iter()
                        .filter_map(|(id, payload)| {
                            serde_json::from_str::<QueuedMutation>(&payload)
                                .ok()
                                .map(|m| (id, m))
                        })
                        .collect();
                    if pending.is_empty() {
                        Flush::Proceed
                    } else {
                        let will_retry_transient = self.retry.has_retries_remaining();
                        Self::run_auto_retry_batch(
                            &self.ctx,
                            &self.stealth_mode,
                            &self.sections_order,
                            pending,
                            will_retry_transient,
                        )
                        .await
                    }
                }
                Err(CoreError::Cancelled) => Flush::Stop,
                Err(err) => {
                    tracing::warn!(%err, "failed to load offline_queue for automatic retry");
                    Flush::RetryLater
                }
            }
        };
        match outcome {
            Flush::Proceed => self.retry.reset_if_unchanged(generation),
            Flush::RetryLater => {
                let _ = self.retry.schedule(self.clone());
            }
            Flush::Stop => {}
        }
    }

    async fn run_auto_retry_batch(
        ctx: &TaskCtx<B>,
        stealth_mode: &AtomicBool,
        sections_order: &Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        pending: Vec<(i64, QueuedMutation)>,
        will_retry_transient: bool,
    ) -> Flush {
        let mut outcome = Flush::Proceed;
        let mut any_progressed = false;
        for (id, mutation) in pending {
            let summary = mutation.summary();
            let _sections_done = if matches!(
                mutation,
                QueuedMutation::MarkRead { .. } | QueuedMutation::MarkUnread { .. }
            ) {
                let (done, finished) = tokio::sync::oneshot::channel::<()>();
                let previous = {
                    sections_order
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .replace(finished)
                };
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                Some(done)
            } else {
                None
            };
            if id > 0 {
                let ws = ctx.workspace.clone();
                match with_store(&ctx.store, move |s| s.offline_exists(&ws, id)).await {
                    Ok(true) => {}
                    Ok(false) => {
                        any_progressed = true;
                        continue;
                    }
                    Err(CoreError::Cancelled) => {
                        outcome = Flush::Stop;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            id,
                            %err,
                            "failed to verify offline mutation existence before auto-retry"
                        );
                        outcome = Flush::RetryLater;
                        break;
                    }
                }
            }
            match Core::execute_queued_mutation(ctx, stealth_mode, mutation).await {
                Ok(()) => {
                    if id > 0 {
                        let ws = ctx.workspace.clone();
                        match with_store(&ctx.store, move |s| s.delete_offline(&ws, id)).await {
                            Ok(()) => any_progressed = true,
                            Err(err) => {
                                tracing::warn!(
                                    id,
                                    %err,
                                    "failed to delete auto-flushed offline mutation"
                                );
                            }
                        }
                    } else {
                        any_progressed = true;
                    }
                }
                Err(CoreError::Api(ApiError::AuthExpired(code))) => {
                    ctx.events.emit(Event::AuthExpired(code));
                    outcome = Flush::Stop;
                    break;
                }
                Err(CoreError::Cancelled) => {
                    outcome = Flush::Stop;
                    break;
                }
                Err(CoreError::Api(ref err)) if is_transient_send_error(err) => {
                    if will_retry_transient {
                        tracing::info!(
                            id,
                            %err,
                            "offline_queue auto-retry failed transiently; backing off"
                        );
                        outcome = Flush::RetryLater;
                    } else {
                        tracing::warn!(
                            id,
                            %err,
                            "offline_queue auto-retry exhausted max attempts"
                        );
                        ctx.events
                            .emit(Event::OfflineMutationFailed(FailedMutation {
                                id,
                                summary,
                                error: err.to_string(),
                            }));
                        outcome = Flush::Stop;
                    }
                    break;
                }
                Err(err) => {
                    ctx.events
                        .emit(Event::OfflineMutationFailed(FailedMutation {
                            id,
                            summary,
                            error: err.to_string(),
                        }));
                }
            }
        }
        let ws = ctx.workspace.clone();
        if let Ok(remaining) =
            with_store(&ctx.store, move |s| count_valid_offline_mutations(s, &ws)).await
        {
            if remaining == 0 {
                ctx.events.emit(Event::OfflineQueueChanged(0));
                if outcome == Flush::RetryLater {
                    outcome = Flush::Proceed;
                }
            } else if any_progressed || outcome == Flush::Stop {
                ctx.events.emit(Event::OfflineQueueChanged(remaining));
            }
        }
        outcome
    }
}

/// Counts valid persisted [`QueuedMutation`] rows in SQLite `offline_queue` for `ws` (ignoring
/// corrupt or legacy non-mutation rows).
pub(super) fn count_valid_offline_mutations(
    store: &Store,
    ws: &TeamId,
) -> crate::store::Result<usize> {
    Ok(store
        .list_offline(ws)?
        .into_iter()
        .filter(|(_, payload)| serde_json::from_str::<QueuedMutation>(payload).is_ok())
        .count())
}

const MESSAGE_MUTATION_LATEST_PRUNE_THRESHOLD: usize = 256;

/// Advances the monotonic message-mutation sequence for every variant in `superseded_variants`
/// targeting `(channel, ts)` so an older in-flight mutation that fails transiently never parks a
/// stale overwrite behind a newer edit, pin change, or delete.
pub(super) fn record_message_mutation_seq(
    seq_counter: &AtomicU64,
    latest: &Mutex<HashMap<MessageMutationKey, u64>>,
    channel: &ChannelId,
    ts: &Ts,
    superseded_variants: &[&'static str],
) -> u64 {
    let seq = seq_counter.fetch_add(1, Ordering::AcqRel) + 1;
    let mut map = latest.lock().unwrap_or_else(PoisonError::into_inner);
    for &variant in superseded_variants {
        map.insert((channel.clone(), ts.clone(), variant), seq);
    }
    if map.len() > MESSAGE_MUTATION_LATEST_PRUNE_THRESHOLD {
        map.retain(|_, recorded| {
            seq.saturating_sub(*recorded) < MESSAGE_MUTATION_LATEST_PRUNE_THRESHOLD as u64
        });
    }
    seq
}

/// Returns `true` if a strictly newer mutation targeting `(channel, ts)` superseded `variant`
/// after `my_seq` was issued.
pub(super) fn is_message_mutation_superseded(
    latest: &Mutex<HashMap<MessageMutationKey, u64>>,
    channel: &ChannelId,
    ts: &Ts,
    variant: &'static str,
    my_seq: u64,
) -> bool {
    latest
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(channel.clone(), ts.clone(), variant))
        .copied()
        .is_some_and(|cur| cur > my_seq)
}

impl RetryState {
    /// Aborts the pending timer, if any (dropping an [`AbortHandle`] alone does not abort).
    fn abort_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
    }
}

/// What a flush pass does after one item.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flush {
    Proceed,
    /// The item is still `pending` (transient send failure, busy store), so another flush is due.
    RetryLater,
    /// Auth expired or shutdown: a retry cannot fix it.
    Stop,
}

/// One serialized FIFO flush pass over the pending outbox items, with the state the automatic
/// re-flush needs to repeat it.
#[derive(Clone)]
pub(super) struct OutboxFlush<B: Backend> {
    ctx: TaskCtx<B>,
    lock: Arc<tokio::sync::Mutex<()>>,
    retry: OutboxRetry,
    tasks: TaskTracker,
    delivered_ids: Arc<Mutex<HashSet<i64>>>,
}

impl<B: Backend> OutboxFlush<B> {
    /// Delivers every pending item in order under the flush lock, then schedules the re-flush a
    /// transient failure needs or resets the backoff once the queue is drained.
    async fn run(&self) {
        let generation = self.retry.generation();
        let outcome = {
            let _guard = self.lock.lock().await;
            let ws = self.ctx.workspace.clone();
            // `self.lock` serializes every in-process delivery, so any row still marked `sending`
            // here was stranded by a failed SQLite status update on an earlier pass: recover it.
            match with_store(&self.ctx.store, move |s| {
                let _ = s.reset_outbox_sending_to_pending(&ws)?;
                s.list_outbox_pending(&ws)
            })
            .await
            {
                Ok(pending) => {
                    let mut outcome = Flush::Proceed;
                    for item in pending {
                        let already_delivered = self
                            .delivered_ids
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .contains(&item.id);
                        if already_delivered {
                            let id = item.id;
                            let ws = self.ctx.workspace.clone();
                            match with_store(&self.ctx.store, move |s| {
                                s.delete_outbox_item(id)?;
                                s.list_outbox(&ws)
                            })
                            .await
                            {
                                Ok(all) => {
                                    self.delivered_ids
                                        .lock()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .remove(&id);
                                    self.ctx.events.emit(Event::OutboxUpdated(all));
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        id,
                                        %err,
                                        "failed to delete previously delivered outbox item; will retry cleanup"
                                    );
                                    outcome = Flush::RetryLater;
                                }
                            }
                            continue;
                        }
                        let item_outcome =
                            deliver_claimed_outbox_item(&self.ctx, &self.delivered_ids, item).await;
                        if item_outcome != Flush::Proceed {
                            outcome = item_outcome;
                            break;
                        }
                    }
                    outcome
                }
                // Another process may hold the database (SQLITE_BUSY): retry later instead of
                // dropping the pass.
                Err(err) => {
                    tracing::warn!(%err, "failed to load pending outbox items");
                    Flush::RetryLater
                }
            }
        };
        match outcome {
            Flush::Proceed => self.retry.reset_if_unchanged(generation),
            Flush::RetryLater => self.retry.schedule(self.clone()),
            Flush::Stop => {}
        }
    }

    /// Delivers one item under the flush lock. Only a transient failure touches the backoff: one
    /// delivered item says nothing about the items still queued behind it.
    async fn run_one(&self, item: OutboxItem) {
        let outcome = {
            let _guard = self.lock.lock().await;
            let already_delivered = self
                .delivered_ids
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&item.id);
            if already_delivered {
                let id = item.id;
                let ws = self.ctx.workspace.clone();
                match with_store(&self.ctx.store, move |s| {
                    s.delete_outbox_item(id)?;
                    s.list_outbox(&ws)
                })
                .await
                {
                    Ok(all) => {
                        self.delivered_ids
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                        self.ctx.events.emit(Event::OutboxUpdated(all));
                        Flush::Proceed
                    }
                    Err(err) => {
                        tracing::warn!(
                            id,
                            %err,
                            "failed to delete previously delivered outbox item; will retry cleanup"
                        );
                        Flush::RetryLater
                    }
                }
            } else {
                deliver_claimed_outbox_item(&self.ctx, &self.delivered_ids, item).await
            }
        };
        if outcome == Flush::RetryLater {
            self.retry.schedule(self.clone());
        }
    }
}

/// Park a send or reaction that failed transiently while online: enqueue it in the outbox and
/// arm the automatic re-flush (if not already armed), since no reconnect will come to flush it.
pub(super) async fn park_transient_send<B: Backend>(
    flush: &OutboxFlush<B>,
    channel: ChannelId,
    thread_ts: Option<Ts>,
    payload: OutboxPayload,
    err: &ApiError,
) -> Result<OutboxItem, CoreError> {
    let item = enqueue_outbox_with_ctx(
        &flush.ctx,
        channel,
        thread_ts,
        payload,
        Some(err.to_string()),
    )
    .await?;
    flush.retry.ensure_scheduled(flush.clone());
    Ok(item)
}

/// Queue a send behind existing active outbox items for the same `(channel, thread_ts)` and run
/// the serialized FIFO flush so newer messages never overtake older queued ones.
pub(super) async fn enqueue_and_flush_outbox<B: Backend>(
    flush: &OutboxFlush<B>,
    channel: ChannelId,
    thread_ts: Option<Ts>,
    payload: OutboxPayload,
) -> Result<(), CoreError> {
    enqueue_outbox_with_ctx(&flush.ctx, channel, thread_ts, payload, None).await?;
    flush.run().await;
    Ok(())
}

/// Returns `true` if `store` has an active (`Pending` or `Sending`) outbox reaction entry
/// targeting `(channel, ts)` so newer reactions queue behind it in strict FIFO order.
pub(super) fn has_active_outbox_reaction(
    store: &Store,
    ws: &TeamId,
    channel: &ChannelId,
    ts: &Ts,
    name: &str,
) -> crate::store::Result<bool> {
    let items = store.list_outbox(ws)?;
    Ok(items.into_iter().any(|item| {
        item.channel_id == *channel
            && matches!(
                item.status,
                crate::store::OutboxStatus::Pending | crate::store::OutboxStatus::Sending
            )
            && matches!(
                decode_outbox_payload(&item),
                Some(
                    OutboxPayload::ReactionAdd { ts: ref t, name: ref n }
                        | OutboxPayload::ReactionRemove { ts: ref t, name: ref n }
                ) if t == ts && n == name
            )
    }))
}

/// Offline mutations persisted in SQLite `offline_queue` until flushed on reconnect (sends and
/// reactions queue in the durable outbox instead; see [`migrate_legacy_offline_sends`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(in crate::client) enum QueuedMutation {
    MarkRead {
        channel: ChannelId,
        ts: Ts,
    },
    MarkUnread {
        channel: ChannelId,
        ts: Ts,
    },
    EditMessage {
        channel: ChannelId,
        ts: Ts,
        content: crate::api::MessageContent,
    },
    DeleteMessage {
        channel: ChannelId,
        ts: Ts,
    },
    SetPinned {
        channel: ChannelId,
        ts: Ts,
        pinned: bool,
    },
}

impl QueuedMutation {
    pub(in crate::client) fn from_command(command: &Command) -> Option<Self> {
        let Command::Messaging(cmd) = command else {
            return None;
        };
        match cmd {
            MessagingCommand::MarkRead { channel, ts } => Some(Self::MarkRead {
                channel: channel.clone(),
                ts: ts.clone(),
            }),
            MessagingCommand::MarkUnread { channel, ts } => Some(Self::MarkUnread {
                channel: channel.clone(),
                ts: ts.clone(),
            }),
            MessagingCommand::EditMessage {
                channel,
                ts,
                content,
            } => Some(Self::EditMessage {
                channel: channel.clone(),
                ts: ts.clone(),
                content: content.clone(),
            }),
            MessagingCommand::DeleteMessage { channel, ts } => Some(Self::DeleteMessage {
                channel: channel.clone(),
                ts: ts.clone(),
            }),
            MessagingCommand::SetPinned {
                channel,
                ts,
                pinned,
            } => Some(Self::SetPinned {
                channel: channel.clone(),
                ts: ts.clone(),
                pinned: *pinned,
            }),
            _ => None,
        }
    }

    /// Returns `(channel, ts, superseded_variant_names)` for message-targeted mutations so
    /// enqueuing or completing a newer one prunes obsolete earlier entries for the same message.
    pub(super) fn superseded_message_variants(
        &self,
    ) -> Option<(&ChannelId, &Ts, &'static [&'static str])> {
        match self {
            Self::EditMessage { channel, ts, .. } => Some((channel, ts, &["EditMessage"])),
            Self::SetPinned { channel, ts, .. } => Some((channel, ts, &["SetPinned"])),
            Self::DeleteMessage { channel, ts } => {
                Some((channel, ts, &["EditMessage", "SetPinned", "DeleteMessage"]))
            }
            Self::MarkRead { .. } | Self::MarkUnread { .. } => None,
        }
    }

    fn variant_name(&self) -> &'static str {
        match self {
            Self::MarkRead { .. } => "MarkRead",
            Self::MarkUnread { .. } => "MarkUnread",
            Self::EditMessage { .. } => "EditMessage",
            Self::DeleteMessage { .. } => "DeleteMessage",
            Self::SetPinned { .. } => "SetPinned",
        }
    }

    fn message_target(&self) -> Option<(&ChannelId, &Ts)> {
        match self {
            Self::EditMessage { channel, ts, .. }
            | Self::DeleteMessage { channel, ts }
            | Self::SetPinned { channel, ts, .. } => Some((channel, ts)),
            Self::MarkRead { .. } | Self::MarkUnread { .. } => None,
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::MarkRead { channel, .. } => format!("Mark read ({channel})"),
            Self::MarkUnread { channel, .. } => format!("Mark unread ({channel})"),
            Self::EditMessage { channel, .. } => format!("Edit message ({channel})"),
            Self::DeleteMessage { channel, .. } => format!("Delete message ({channel})"),
            Self::SetPinned {
                channel, pinned, ..
            } => {
                if *pinned {
                    format!("Pin message ({channel})")
                } else {
                    format!("Unpin message ({channel})")
                }
            }
        }
    }
}

/// The `offline_queue` rows written before the outbox existed (sends and reactions, which the
/// outbox now holds); shape only, for the one-time move at startup.
#[derive(serde::Deserialize)]
enum LegacyQueuedSend {
    SendMessage {
        channel: ChannelId,
        content: crate::api::MessageContent,
        thread_ts: Option<Ts>,
        broadcast: bool,
    },
    AddReaction {
        channel: ChannelId,
        ts: Ts,
        name: String,
    },
    RemoveReaction {
        channel: ChannelId,
        ts: Ts,
        name: String,
    },
}

impl LegacyQueuedSend {
    fn command(self) -> Command {
        Command::Messaging(match self {
            Self::SendMessage {
                channel,
                content,
                thread_ts,
                broadcast,
            } => MessagingCommand::SendMessage {
                channel,
                content,
                thread_ts,
                broadcast,
            },
            Self::AddReaction { channel, ts, name } => {
                MessagingCommand::AddReaction { channel, ts, name }
            }
            Self::RemoveReaction { channel, ts, name } => {
                MessagingCommand::RemoveReaction { channel, ts, name }
            }
        })
    }
}

/// Moves `workspace`'s legacy queued sends and reactions into the outbox in queue order (each
/// with its own `client_msg_id`) and deletes their `offline_queue` rows. Read markers stay. A row
/// that is neither a legacy send nor valid JSON is left alone. Returns how many rows moved.
pub(in crate::client) fn migrate_legacy_offline_sends(
    store: &mut Store,
    workspace: &TeamId,
) -> crate::store::Result<usize> {
    let mut moved = 0;
    for (id, payload) in store.list_offline(workspace)? {
        let Ok(legacy) = serde_json::from_str::<LegacyQueuedSend>(&payload) else {
            continue;
        };
        let Some((channel, thread_ts, payload)) = outbox_entry_from_command(&legacy.command())
        else {
            continue;
        };
        let payload_json = payload.encode();
        if store
            .migrate_offline_to_outbox(
                workspace,
                id,
                &NewOutboxItem {
                    channel_id: &channel,
                    thread_ts: thread_ts.as_ref(),
                    kind: payload.kind(),
                    payload_json: &payload_json,
                    last_error: None,
                },
            )?
            .is_some()
        {
            moved += 1;
        }
    }
    Ok(moved)
}

/// Extract a durable V13 outbox payload from send/reply/reaction commands.
fn outbox_entry_from_command(command: &Command) -> Option<(ChannelId, Option<Ts>, OutboxPayload)> {
    let Command::Messaging(cmd) = command else {
        return None;
    };
    match cmd {
        MessagingCommand::SendMessage {
            channel,
            content,
            thread_ts,
            broadcast,
        } => {
            // One id for every flush attempt of this entry (see `post_message_and_store`).
            let client_msg_id = Some(new_client_msg_id());
            let payload = if thread_ts.is_some() {
                OutboxPayload::Reply {
                    content: content.clone(),
                    broadcast: *broadcast,
                    client_msg_id,
                }
            } else {
                OutboxPayload::Message {
                    content: content.clone(),
                    client_msg_id,
                }
            };
            Some((channel.clone(), thread_ts.clone(), payload))
        }
        MessagingCommand::ReplyThread {
            channel,
            thread_ts,
            content,
            broadcast,
        } => Some((
            channel.clone(),
            Some(thread_ts.clone()),
            OutboxPayload::Reply {
                content: content.clone(),
                broadcast: *broadcast,
                client_msg_id: Some(new_client_msg_id()),
            },
        )),
        MessagingCommand::AddReaction { channel, ts, name } => Some((
            channel.clone(),
            None,
            OutboxPayload::ReactionAdd {
                ts: ts.clone(),
                name: name.clone(),
            },
        )),
        MessagingCommand::RemoveReaction { channel, ts, name } => Some((
            channel.clone(),
            None,
            OutboxPayload::ReactionRemove {
                ts: ts.clone(),
                name: name.clone(),
            },
        )),
        _ => None,
    }
}

/// Persist a send/reply/reaction into the durable V13 `outbox` table and emit
/// [`Event::OutboxUpdated`].
pub(super) async fn enqueue_outbox_with_ctx<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
    thread_ts: Option<Ts>,
    payload: OutboxPayload,
    last_error: Option<String>,
) -> Result<OutboxItem, CoreError> {
    let ws = ctx.workspace.clone();
    let kind = payload.kind();
    let payload_json = payload.encode();
    let (item, all) = with_store(&ctx.store, move |s| {
        let inserted = s.enqueue_outbox(
            &ws,
            &NewOutboxItem {
                channel_id: &channel,
                thread_ts: thread_ts.as_ref(),
                kind,
                payload_json: &payload_json,
                last_error: last_error.as_deref(),
            },
        )?;
        let all = s.list_outbox(&ws)?;
        Ok((inserted, all))
    })
    .await?;
    ctx.events.emit(Event::OutboxUpdated(all));
    Ok(item)
}

async fn execute_outbox_item<B: Backend>(
    ctx: &TaskCtx<B>,
    item: &OutboxItem,
) -> Result<(), CoreError> {
    let Some(payload) = decode_outbox_payload(item) else {
        return Err(CoreError::Api(ApiError::Slack(
            "corrupt_outbox_payload".into(),
        )));
    };
    match payload {
        OutboxPayload::Message {
            content,
            client_msg_id,
        } => {
            post_message_and_store(
                ctx,
                item.channel_id.clone(),
                content,
                None,
                false,
                client_msg_id,
            )
            .await?;
        }
        OutboxPayload::Reply {
            content,
            broadcast,
            client_msg_id,
        } => {
            post_message_and_store(
                ctx,
                item.channel_id.clone(),
                content,
                item.thread_ts.clone(),
                broadcast,
                client_msg_id,
            )
            .await?;
        }
        OutboxPayload::ReactionAdd { ts, name } => {
            match ctx
                .backend
                .add_reaction(item.channel_id.clone(), ts, name)
                .await
            {
                Ok(()) => {}
                // Idempotent retry: Slack returns `already_reacted` if an earlier attempt
                // succeeded before the connection dropped.
                Err(ApiError::Slack(ref code)) if code == "already_reacted" => {}
                Err(err) => return Err(err.into()),
            }
        }
        OutboxPayload::ReactionRemove { ts, name } => {
            match ctx
                .backend
                .remove_reaction(item.channel_id.clone(), ts, name)
                .await
            {
                Ok(()) => {}
                // Idempotent retry: Slack returns `no_reaction` if an earlier attempt already
                // removed the reaction.
                Err(ApiError::Slack(ref code)) if code == "no_reaction" => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(())
}

/// Claim, execute, and finalize one outbox item inside the serialized flush lock. Returns the
/// action for the items queued behind this one: proceed, retry later (a transient failure they
/// must not overtake), or stop (auth expired, cancelled).
async fn deliver_claimed_outbox_item<B: Backend>(
    ctx: &TaskCtx<B>,
    delivered_ids: &Arc<Mutex<HashSet<i64>>>,
    item: OutboxItem,
) -> Flush {
    let id = item.id;
    let ws = ctx.workspace.clone();
    let claimed = match with_store(&ctx.store, move |s| {
        let claimed = s.mark_outbox_sending(id)?;
        let all = if claimed {
            Some(s.list_outbox(&ws)?)
        } else {
            None
        };
        Ok((claimed, all))
    })
    .await
    {
        Ok((true, all)) => {
            if let Some(items) = all {
                ctx.events.emit(Event::OutboxUpdated(items));
            }
            true
        }
        Ok((false, _)) => false,
        Err(err) => {
            tracing::warn!(id, %err, "failed to claim outbox item for sending");
            return Flush::RetryLater;
        }
    };
    if !claimed {
        return Flush::Proceed;
    }

    match execute_outbox_item(ctx, &item).await {
        Ok(()) => {
            const DELETE_ATTEMPTS: usize = 3;
            let mut deleted = false;
            for attempt in 0..DELETE_ATTEMPTS {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_millis(25 * attempt as u64)).await;
                }
                let ws = ctx.workspace.clone();
                match with_store(&ctx.store, move |s| {
                    s.delete_outbox_item(id)?;
                    s.list_outbox(&ws)
                })
                .await
                {
                    Ok(all) => {
                        ctx.events.emit(Event::OutboxUpdated(all));
                        deleted = true;
                        break;
                    }
                    Err(err) => tracing::warn!(
                        id,
                        attempt = attempt + 1,
                        %err,
                        "failed to delete sent outbox item"
                    ),
                }
            }
            if !deleted {
                // Delivery succeeded on Slack, so NEVER mark the row `'failed'` (which would
                // invite a duplicate Retry). Record `id` in `delivered_ids` and schedule a
                // backoff re-flush so the next pass deletes the row without re-sending.
                delivered_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id);
                return Flush::RetryLater;
            }
            Flush::Proceed
        }
        Err(CoreError::Api(ApiError::AuthExpired(code))) => {
            let ws = ctx.workspace.clone();
            let err_msg = format!("session expired ({code})");
            match with_store(&ctx.store, move |s| {
                s.mark_outbox_failed(id, &err_msg)?;
                s.list_outbox(&ws)
            })
            .await
            {
                Ok(all) => {
                    ctx.events.emit(Event::OutboxUpdated(all));
                }
                Err(err) => tracing::warn!(id, %err, "failed to mark outbox item failed"),
            }
            ctx.events.emit(Event::AuthExpired(code));
            Flush::Stop
        }
        Err(CoreError::Cancelled) => {
            let ws = ctx.workspace.clone();
            if let Ok(all) = with_store(&ctx.store, move |s| {
                s.release_sending_outbox_item(id)?;
                s.list_outbox(&ws)
            })
            .await
            {
                ctx.events.emit(Event::OutboxUpdated(all));
            }
            Flush::Stop
        }
        // Slack or the network may recover: back to `pending` for the scheduled re-flush (which
        // reuses the message's `client_msg_id`), and stop this pass so later items cannot overtake
        // it.
        Err(CoreError::Api(ref err)) if is_transient_send_error(err) => {
            tracing::info!(id, %err, "outbox send failed transiently; re-flushing with backoff");
            let ws = ctx.workspace.clone();
            match with_store(&ctx.store, move |s| {
                s.release_sending_outbox_item(id)?;
                s.list_outbox(&ws)
            })
            .await
            {
                Ok(all) => {
                    ctx.events.emit(Event::OutboxUpdated(all));
                }
                Err(store_err) => {
                    tracing::warn!(id, %store_err, "failed to return outbox item to pending");
                }
            }
            Flush::RetryLater
        }
        Err(err) => {
            let ws = ctx.workspace.clone();
            let err_msg = err.to_string();
            match with_store(&ctx.store, move |s| {
                s.mark_outbox_failed(id, &err_msg)?;
                s.list_outbox(&ws)
            })
            .await
            {
                Ok(all) => {
                    ctx.events.emit(Event::OutboxUpdated(all));
                }
                Err(store_err) => {
                    tracing::warn!(id, %store_err, "failed to mark outbox item failed");
                }
            }
            Flush::Proceed
        }
    }
}

impl<B: Backend> Core<B> {
    /// If the client is offline and `command` is queueable, persist it in SQLite (off the async
    /// worker thread) and return `true`.
    ///
    /// Send/reply/reaction commands go into the durable V13 `outbox` table; read markers use the
    /// legacy `offline_queue` table (respecting Stealth Mode).
    pub(super) async fn enqueue_or_run(&mut self, command: &Command) -> bool {
        if !self.is_offline {
            return false;
        }
        self.offline_retry.set_connected(false);
        if let Some((channel, thread_ts, payload)) = outbox_entry_from_command(command) {
            let ctx = self.ctx();
            if let Err(err) = enqueue_outbox_with_ctx(&ctx, channel, thread_ts, payload, None).await
            {
                tracing::warn!(%err, "failed to persist offline outbox entry");
                self.events
                    .emit(Event::Error(format!("outbox enqueue failed: {err}")));
            }
            return true;
        }
        if let Some(mutation) = QueuedMutation::from_command(command) {
            let read_marker_channel = match &mutation {
                QueuedMutation::MarkRead { channel, .. }
                | QueuedMutation::MarkUnread { channel, .. } => Some(channel.clone()),
                QueuedMutation::EditMessage { .. }
                | QueuedMutation::DeleteMessage { .. }
                | QueuedMutation::SetPinned { .. } => None,
            };
            // Defense-in-depth: never persist read receipts while Stealth Mode is enabled.
            if read_marker_channel.is_some() && self.stealth_mode.load(Ordering::Relaxed) {
                return true;
            }
            if let Some(ref channel) = read_marker_channel {
                // Bump per-channel read-cursor sequence before writing to SQLite so any
                // already-in-flight online `conversations.mark` sees `is_superseded` and does not
                // overwrite or prune this newer offline read marker.
                let seq = self.mark_read_seq.fetch_add(1, Ordering::AcqRel) + 1;
                {
                    self.mark_read_latest
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(channel.clone(), seq);
                }
                self.offline_queue.retain(|(_, existing)| match existing {
                    QueuedMutation::MarkRead { channel: ch, .. }
                    | QueuedMutation::MarkUnread { channel: ch, .. } => ch != channel,
                    QueuedMutation::EditMessage { .. }
                    | QueuedMutation::DeleteMessage { .. }
                    | QueuedMutation::SetPinned { .. } => true,
                });
            }
            let message_prune_target =
                mutation
                    .superseded_message_variants()
                    .map(|(ch, ts, variants)| {
                        let _ = record_message_mutation_seq(
                            &self.message_mutation_seq,
                            &self.message_mutation_latest,
                            ch,
                            ts,
                            variants,
                        );
                        self.offline_queue.retain(|(_, existing)| {
                            !(existing.message_target() == Some((ch, ts))
                                && variants.contains(&existing.variant_name()))
                        });
                        (ch.clone(), ts.clone(), variants)
                    });
            let payload = serde_json::to_string(&mutation).unwrap_or_default();
            let ws = self.workspace.clone();
            let (id, live_ids, persisted_count) = match with_store(&self.store, move |s| {
                let id = if let Some(ch_db) = read_marker_channel {
                    s.replace_offline_read_marker_for_channel(&ws, &ch_db, &payload)?
                } else if let Some((ch_db, ts_db, variants)) = message_prune_target {
                    s.replace_offline_message_mutation(&ws, &ch_db, &ts_db, variants, &payload)?
                } else {
                    s.enqueue_offline(&ws, &payload)?
                };
                let rows = s.list_offline(&ws)?;
                let live_ids: HashSet<i64> = rows.iter().map(|(row_id, _)| *row_id).collect();
                let count = rows
                    .into_iter()
                    .filter(|(_, p)| serde_json::from_str::<QueuedMutation>(p).is_ok())
                    .count();
                Ok((id, Some(live_ids), count))
            })
            .await
            {
                Ok(res) => res,
                Err(err) => {
                    tracing::warn!(%err, "failed to persist offline mutation");
                    (0, None, 0)
                }
            };
            if let Some(live_ids) = live_ids {
                self.offline_queue
                    .retain(|(row_id, _)| *row_id <= 0 || live_ids.contains(row_id));
            }
            self.offline_queue.push_back((id, mutation));
            self.events.emit(Event::OfflineQueueChanged(
                persisted_count.max(self.offline_queue.len()),
            ));
            return true;
        }
        false
    }

    /// Flush all `pending` V13 outbox items for this workspace strictly sequentially in FIFO
    /// order. Serialized by `outbox_flush_lock` plus SQLite `status != 'sending'` atomic claims
    /// so overlapping reconnects or manual flushes are idempotent and never double-send.
    /// No-ops while offline so pending items remain queued for automatic flush on reconnect.
    pub(in crate::client) fn flush_outbox(&self) {
        if self.is_offline {
            return;
        }
        let flush = self.outbox_flush();
        self.tasks.spawn(async move { flush.run().await });
    }

    pub(super) fn outbox_flush(&self) -> OutboxFlush<B> {
        OutboxFlush {
            ctx: self.ctx(),
            lock: Arc::clone(&self.outbox_flush_lock),
            retry: self.outbox_retry.clone(),
            tasks: self.tasks.clone(),
            delivered_ids: Arc::clone(&self.outbox_delivered_ids),
        }
    }

    pub(super) fn offline_queue_flush(&self) -> OfflineQueueFlush<B> {
        OfflineQueueFlush {
            ctx: self.ctx(),
            stealth_mode: Arc::clone(&self.stealth_mode),
            offline_flush_lock: Arc::clone(&self.offline_flush_lock),
            sections_order: Arc::clone(&self.sections_order),
            retry: self.offline_retry.clone(),
            tasks: self.tasks.clone(),
        }
    }

    /// Retry a single V13 outbox item (whether `failed` or `pending`).
    /// While offline, resets the item back to `pending` so it flushes on reconnect; while online,
    /// attempts delivery immediately under the serialized flush lock (preserving FIFO order if an
    /// earlier active item exists for the same `(channel, thread_ts)`).
    pub(super) async fn retry_outbox_item(&mut self, id: i64) {
        let already_delivered = self
            .outbox_delivered_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&id);
        if already_delivered {
            let ws = self.workspace.clone();
            if let Ok(all) = with_store(&self.store, move |s| {
                s.delete_outbox_item(id)?;
                s.list_outbox(&ws)
            })
            .await
            {
                self.outbox_delivered_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                self.events.emit(Event::OutboxUpdated(all));
            }
            return;
        }
        if self.is_offline {
            let ws = self.workspace.clone();
            match with_store(&self.store, move |s| {
                let retryable = s.get_outbox_item(id)?.is_some_and(|cur| {
                    cur.workspace_id == ws && cur.status != crate::store::OutboxStatus::Sending
                });
                if !retryable {
                    return Ok(None);
                }
                s.reset_outbox_item_pending(id)?;
                Ok(Some(s.list_outbox(&ws)?))
            })
            .await
            {
                Ok(Some(all)) => {
                    self.events.emit(Event::OutboxUpdated(all));
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(id, %err, "failed to reset outbox item pending"),
            }
            return;
        }
        enum RetryPlan {
            Skip,
            FlushAll(Vec<OutboxItem>),
            FlushOne(OutboxItem),
        }
        let ws = self.workspace.clone();
        let plan = match with_store(&self.store, move |s| {
            let Some(item) = s.get_outbox_item(id)? else {
                return Ok(RetryPlan::Skip);
            };
            if item.workspace_id != ws || item.status == crate::store::OutboxStatus::Sending {
                return Ok(RetryPlan::Skip);
            }
            let earlier = s.list_outbox(&ws)?.into_iter().any(|other| {
                other.id < item.id
                    && other.channel_id == item.channel_id
                    && other.thread_ts == item.thread_ts
                    && matches!(
                        other.status,
                        crate::store::OutboxStatus::Pending | crate::store::OutboxStatus::Sending
                    )
            });
            if earlier {
                s.reset_outbox_item_pending(item.id)?;
                let all = s.list_outbox(&ws)?;
                return Ok(RetryPlan::FlushAll(all));
            }
            Ok(RetryPlan::FlushOne(item))
        })
        .await
        {
            Ok(plan) => plan,
            Err(err) => {
                tracing::warn!(id, %err, "failed to prepare outbox item for retry");
                return;
            }
        };
        let flush = self.outbox_flush();
        match plan {
            RetryPlan::Skip => {}
            RetryPlan::FlushAll(items) => {
                self.events.emit(Event::OutboxUpdated(items));
                self.tasks.spawn(async move { flush.run().await });
            }
            RetryPlan::FlushOne(item) => {
                self.tasks.spawn(async move { flush.run_one(item).await });
            }
        }
    }

    /// Permanently remove a non-sending V13 outbox item owned by this workspace and emit
    /// [`Event::OutboxUpdated`]. In-flight (`Sending`) items are refused so an item currently
    /// being delivered (or awaiting post-delivery row cleanup) cannot be silently dropped or lose
    /// its `outbox_delivered_ids` deduplication entry.
    pub(super) async fn discard_outbox_item(&mut self, id: i64) {
        let ws = self.workspace.clone();
        match with_store(&self.store, move |s| {
            let discardable = s.get_outbox_item(id)?.is_some_and(|item| {
                item.workspace_id == ws && item.status != crate::store::OutboxStatus::Sending
            });
            if !discardable {
                return Ok(None);
            }
            s.delete_outbox_item(id)?;
            Ok(Some(s.list_outbox(&ws)?))
        })
        .await
        {
            Ok(Some(all)) => {
                self.outbox_delivered_ids
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&id);
                self.events.emit(Event::OutboxUpdated(all));
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(id, %err, "failed to discard outbox item"),
        }
    }

    pub(super) async fn retry_offline_mutation(&mut self, id: i64) {
        let ws = self.workspace.clone();
        let (found, persisted_count) = match with_store(&self.store, move |s| {
            let rows = s.list_offline(&ws)?;
            let mut found = None;
            let mut persisted_count = 0usize;
            for (row_id, payload) in rows {
                if let Ok(mutation) = serde_json::from_str::<QueuedMutation>(&payload) {
                    persisted_count += 1;
                    if row_id == id {
                        found = Some(mutation);
                    }
                }
            }
            Ok((found, persisted_count))
        })
        .await
        {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(%err, "failed to read offline queue for retry");
                return;
            }
        };
        if let Some(mutation) = found {
            if self.is_offline {
                if !self.offline_queue.iter().any(|(row_id, _)| *row_id == id) {
                    self.offline_queue.push_back((id, mutation));
                    self.events.emit(Event::OfflineQueueChanged(
                        persisted_count.max(self.offline_queue.len()),
                    ));
                }
            } else {
                self.flush_queued_mutation(id, mutation);
            }
        }
    }

    pub(super) async fn discard_offline_mutation(&mut self, id: i64) {
        self.offline_queue.retain(|(row_id, _)| *row_id != id);
        let ws = self.workspace.clone();
        let remaining = match with_store(&self.store, move |s| {
            s.delete_offline(&ws, id)?;
            count_valid_offline_mutations(s, &ws)
        })
        .await
        {
            Ok(count) => count.max(self.offline_queue.len()),
            Err(err) => {
                tracing::warn!(id, %err, "failed to delete discarded offline mutation");
                self.offline_queue.len()
            }
        };
        if remaining == 0 {
            self.offline_retry.reset();
        }
        self.events.emit(Event::OfflineQueueChanged(remaining));
    }

    fn spawn_queued_mutations_batch(
        &self,
        queued: Vec<(i64, QueuedMutation)>,
        emit_zero_on_empty: bool,
    ) {
        let ctx = self.ctx();
        let stealth_mode = Arc::clone(&self.stealth_mode);
        let offline_flush_lock = Arc::clone(&self.offline_flush_lock);
        let sections_order = Arc::clone(&self.sections_order);
        self.tasks.spawn(async move {
            let _guard = offline_flush_lock.lock().await;
            let ws = ctx.workspace.clone();
            let live_ids: Option<HashSet<i64>> =
                with_store(&ctx.store, move |s| s.list_offline(&ws))
                    .await
                    .ok()
                    .map(|rows| rows.into_iter().map(|(id, _)| id).collect());
            let still_pending: Vec<(i64, QueuedMutation)> = queued
                .into_iter()
                .filter(|(id, _)| *id <= 0 || live_ids.as_ref().is_none_or(|ids| ids.contains(id)))
                .collect();
            if still_pending.is_empty() {
                return;
            }
            Self::run_queued_mutations_batch(
                ctx,
                stealth_mode,
                sections_order,
                still_pending,
                emit_zero_on_empty,
            )
            .await;
        });
    }

    pub(in crate::client) async fn run_queued_mutations_batch(
        ctx: TaskCtx<B>,
        stealth_mode: Arc<AtomicBool>,
        sections_order: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
        queued: Vec<(i64, QueuedMutation)>,
        emit_zero_on_empty: bool,
    ) {
        let mut stopped_or_failed = false;
        for (id, mutation) in queued {
            let summary = mutation.summary();
            // Serialize replayed read markers through `sections_order` so an offline flush cannot
            // race with an online `MarkRead` / `MarkUnread` / `MarkAllRead`. Lock ordering stays
            // strictly acyclic (`offline_flush_lock` -> `sections_order` -> `store`).
            let _sections_done = if matches!(
                mutation,
                QueuedMutation::MarkRead { .. } | QueuedMutation::MarkUnread { .. }
            ) {
                let (done, finished) = tokio::sync::oneshot::channel::<()>();
                let previous = {
                    sections_order
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .replace(finished)
                };
                if let Some(previous) = previous {
                    let _ = previous.await;
                }
                Some(done)
            } else {
                None
            };
            if id > 0 {
                let ws = ctx.workspace.clone();
                match with_store(&ctx.store, move |s| s.offline_exists(&ws, id)).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::debug!(
                            id,
                            "skipping offline mutation already deleted or superseded in SQLite"
                        );
                        continue;
                    }
                    Err(CoreError::Cancelled) => {
                        stopped_or_failed = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            id,
                            %err,
                            "failed to verify offline mutation existence before replay"
                        );
                        stopped_or_failed = true;
                        ctx.events
                            .emit(Event::OfflineMutationFailed(FailedMutation {
                                id,
                                summary,
                                error: err.to_string(),
                            }));
                        continue;
                    }
                }
            }
            let outcome = Self::execute_queued_mutation(&ctx, &stealth_mode, mutation).await;
            match outcome {
                Ok(()) => {
                    if id > 0 {
                        let ws = ctx.workspace.clone();
                        if let Err(err) =
                            with_store(&ctx.store, move |s| s.delete_offline(&ws, id)).await
                        {
                            tracing::warn!(id, %err, "failed to delete flushed offline mutation");
                        }
                    }
                }
                Err(CoreError::Api(ApiError::AuthExpired(code))) => {
                    stopped_or_failed = true;
                    ctx.events.emit(Event::AuthExpired(code));
                    break;
                }
                Err(CoreError::Cancelled) => {
                    stopped_or_failed = true;
                    break;
                }
                Err(err) => {
                    stopped_or_failed = true;
                    ctx.events
                        .emit(Event::OfflineMutationFailed(FailedMutation {
                            id,
                            summary,
                            error: err.to_string(),
                        }));
                }
            }
        }
        if stopped_or_failed || emit_zero_on_empty {
            let ws = ctx.workspace.clone();
            if let Ok(rows) = with_store(&ctx.store, move |s| s.list_offline(&ws)).await {
                let remaining = rows
                    .into_iter()
                    .filter(|(_, payload)| serde_json::from_str::<QueuedMutation>(payload).is_ok())
                    .count();
                if remaining > 0 || emit_zero_on_empty {
                    ctx.events.emit(Event::OfflineQueueChanged(remaining));
                }
            }
        }
    }

    /// Execute one persisted offline mutation via [`Self::spawn_queued_mutations_batch`], always
    /// reconciling the UI badge count (including `0`) after completion.
    pub(in crate::client) fn flush_queued_mutation(&self, id: i64, mutation: QueuedMutation) {
        self.spawn_queued_mutations_batch(vec![(id, mutation)], true);
    }

    pub(in crate::client) async fn execute_queued_mutation(
        ctx: &TaskCtx<B>,
        stealth_mode: &AtomicBool,
        mutation: QueuedMutation,
    ) -> Result<(), CoreError> {
        match mutation {
            QueuedMutation::MarkRead { channel, ts } => {
                // Never leak read receipts if Stealth Mode was enabled while queued.
                if stealth_mode.load(Ordering::Relaxed) {
                    tracing::debug!(%channel, "suppressing queued MarkRead under Stealth Mode");
                    return Ok(());
                }
                // A newer cursor already in the store (another device read further while this one was
                // offline) wins: replaying this older mark would make the conversation unread again
                // everywhere.
                let ws = ctx.workspace.clone();
                let target = channel.clone();
                let stored = with_store(&ctx.store, move |s| s.conversation(&ws, &target)).await?;
                if stored
                    .and_then(|conv| conv.last_read)
                    .is_some_and(|last_read| last_read > ts)
                {
                    tracing::debug!(%channel, %ts, "skipping stale queued MarkRead");
                    return Ok(());
                }
                mark_read_and_store(ctx, channel, ts, false).await?;
                Ok(())
            }
            QueuedMutation::MarkUnread { channel, ts } => {
                // Never leak read receipts if Stealth Mode was enabled while queued.
                if stealth_mode.load(Ordering::Relaxed) {
                    tracing::debug!(%channel, "suppressing queued MarkUnread under Stealth Mode");
                    return Ok(());
                }
                mark_read_and_store(ctx, channel, ts, true).await?;
                Ok(())
            }
            QueuedMutation::EditMessage {
                channel,
                ts,
                content,
            } => {
                ctx.backend.update_message(channel, ts, content).await?;
                Ok(())
            }
            QueuedMutation::DeleteMessage { channel, ts } => {
                match ctx.backend.delete_message(channel, ts).await {
                    Ok(()) => Ok(()),
                    // Idempotent retry: Slack returns `message_not_found` if an earlier attempt
                    // already deleted the message before the connection dropped.
                    Err(ApiError::Slack(ref code)) if code == "message_not_found" => Ok(()),
                    Err(err) => Err(err.into()),
                }
            }
            QueuedMutation::SetPinned {
                channel,
                ts,
                pinned,
            } => {
                match ctx.backend.set_pinned(channel.clone(), ts, pinned).await {
                    Ok(()) => {}
                    // Idempotent retry: Slack returns `already_pinned` / `no_pin` if an earlier
                    // attempt already applied the change.
                    Err(ApiError::Slack(ref code)) if pinned && code == "already_pinned" => {}
                    Err(ApiError::Slack(ref code)) if !pinned && code == "no_pin" => {}
                    Err(err) => return Err(err.into()),
                }
                match ctx.backend.pins(channel.clone()).await {
                    Ok(pins) => {
                        ctx.events.emit(Event::PinsLoaded {
                            channel,
                            pins: Ok(pins),
                        });
                    }
                    Err(ApiError::AuthExpired(code)) => {
                        ctx.events.emit(Event::AuthExpired(code));
                    }
                    Err(err) => {
                        tracing::warn!(
                            %channel,
                            %err,
                            "pins.list refresh after flushed SetPinned failed"
                        );
                    }
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::MessageContent;
    use crate::client::regression_test_support::{RegressionBackend, new_core, wait_until};
    use crate::types::Conversation;
    use crate::types::conversation::Latest;

    #[tokio::test]
    async fn offline_mark_unread_rewinds_on_reconnect_while_stale_forward_mark_is_skipped() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        {
            let mut s = store.lock().unwrap();
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000100.000100"))),
                    unread_count_display: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: c2.clone(),
                    last_read: Some(Ts::from("1700000050.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000080.000100"))),
                    unread_count_display: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        // Go offline.
        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "offline".into(),
        }))
        .await;

        // 1. Mark Unread on C1 (rewind T100 -> T49) while offline.
        core.handle(Command::Messaging(MessagingCommand::MarkUnread {
            channel: c1.clone(),
            ts: Ts::from("1700000049.000100"),
        }))
        .await;
        // 2. Forward MarkRead on C2 (T50 -> T80) while offline.
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: c2.clone(),
            ts: Ts::from("1700000080.000100"),
        }))
        .await;

        // Simulate another device reading further in C2 (T120) before reconnect.
        store
            .lock()
            .unwrap()
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c2.clone(),
                    last_read: Some(Ts::from("1700000120.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000120.000100"))),
                    unread_count_display: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();

        // Reconnect: C1 MarkUnread must be sent & rewind SQLite; stale forward C2 MarkRead must be skipped.
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;
        wait_until("offline queue flushed", || {
            store.lock().unwrap().list_offline(&ws).unwrap().is_empty()
        })
        .await;

        let calls = backend.state.lock().unwrap().mark_calls.clone();
        assert_eq!(
            calls,
            vec![(c1.clone(), Ts::from("1700000049.000100"))],
            "offline Mark Unread must be sent on reconnect while stale forward MarkRead is skipped"
        );
        let stored_c1 = store
            .lock()
            .unwrap()
            .conversation(&ws, &c1)
            .unwrap()
            .unwrap();
        assert_eq!(stored_c1.last_read, Some(Ts::from("1700000049.000100")));
        assert_eq!(stored_c1.unread_count_display, None);
        let stored_c2 = store
            .lock()
            .unwrap()
            .conversation(&ws, &c2)
            .unwrap()
            .unwrap();
        assert_eq!(stored_c2.last_read, Some(Ts::from("1700000120.000100")));
        core.shutdown().await;
    }

    #[tokio::test]
    async fn retry_outbox_item_respects_fifo_when_earlier_item_is_pending() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        // Seed two outbox items for the same channel: item #1 pending, item #2 failed.
        let (id1, id2) = {
            let mut s = store.lock().unwrap();
            let p1 = OutboxPayload::Message {
                content: MessageContent::plain("first"),
                client_msg_id: Some("cid-1".into()),
            };
            let p2 = OutboxPayload::Message {
                content: MessageContent::plain("second"),
                client_msg_id: Some("cid-2".into()),
            };
            let i1 = s
                .enqueue_outbox(
                    &ws,
                    &NewOutboxItem {
                        channel_id: &c1,
                        thread_ts: None,
                        kind: p1.kind(),
                        payload_json: &p1.encode(),
                        last_error: None,
                    },
                )
                .unwrap();
            let i2 = s
                .enqueue_outbox(
                    &ws,
                    &NewOutboxItem {
                        channel_id: &c1,
                        thread_ts: None,
                        kind: p2.kind(),
                        payload_json: &p2.encode(),
                        last_error: None,
                    },
                )
                .unwrap();
            s.mark_outbox_failed(i2.id, "transient").unwrap();
            (i1.id, i2.id)
        };
        assert!(id1 < id2);

        // Retrying item #2 while item #1 is still pending must flush #1 BEFORE #2.
        core.retry_outbox_item(id2).await;
        wait_until("both outbox items delivered in FIFO order", || {
            backend.state.lock().unwrap().posted_messages.len() == 2
                && store.lock().unwrap().list_outbox(&ws).unwrap().is_empty()
        })
        .await;

        let posted: Vec<String> = backend
            .state
            .lock()
            .unwrap()
            .posted_messages
            .iter()
            .map(|(_, text)| text.clone())
            .collect();
        assert_eq!(posted, vec!["first".to_owned(), "second".to_owned()]);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn failed_offline_mark_unread_superseded_by_online_mark_read_is_not_replayed_on_reconnect()
     {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let t100 = Ts::from("1700000100.000100");
        let t150 = Ts::from("1700000150.000100");
        let t200 = Ts::from("1700000200.000100");
        let t300 = Ts::from("1700000300.000100");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        store
            .lock()
            .unwrap()
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    last_read: Some(t150),
                    latest: Some(Latest::Ts(t200.clone())),
                    unread_count_display: Some(1),
                    ..Default::default()
                },
            )
            .unwrap();

        // 1. Go offline and queue MarkUnread(C1, T100).
        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "offline".into(),
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::MarkUnread {
            channel: c1.clone(),
            ts: t100.clone(),
        }))
        .await;
        assert_eq!(store.lock().unwrap().list_offline(&ws).unwrap().len(), 1);

        // 2. Reconnect #1 fails transiently: MarkUnread stays persisted in SQLite offline_queue.
        backend.state.lock().unwrap().fail_next_mark_read = Some(ApiError::Status {
            status: 503,
            body: "unavailable".into(),
        });
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;
        wait_until("failed reconnect #1 attempted MarkUnread", || {
            backend.state.lock().unwrap().mark_calls.len() == 1
        })
        .await;
        assert_eq!(
            store.lock().unwrap().list_offline(&ws).unwrap().len(),
            1,
            "failed MarkUnread remains in SQLite after reconnect #1"
        );

        // 3. Online MarkRead(C1, T200) succeeds and must prune the superseded offline MarkUnread.
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: c1.clone(),
            ts: t200.clone(),
        }))
        .await;
        wait_until(
            "online MarkRead persisted and cleared offline MarkUnread",
            || {
                store
                    .lock()
                    .unwrap()
                    .conversation(&ws, &c1)
                    .unwrap()
                    .and_then(|c| c.last_read)
                    == Some(t200.clone())
                    && store.lock().unwrap().list_offline(&ws).unwrap().is_empty()
            },
        )
        .await;

        // 4. Flap offline, queue sentinel MarkRead(C2, T300), and reconnect #2:
        //    the old MarkUnread(C1, T100) must NOT replay and C1 must remain at T200.
        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "flap".into(),
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: c2.clone(),
            ts: t300.clone(),
        }))
        .await;
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;
        wait_until("reconnect #2 flushed sentinel", || {
            store.lock().unwrap().list_offline(&ws).unwrap().is_empty()
                && backend.state.lock().unwrap().mark_calls.len() == 3
        })
        .await;

        let calls = backend.state.lock().unwrap().mark_calls.clone();
        assert_eq!(
            calls,
            vec![(c1.clone(), t100), (c1.clone(), t200.clone()), (c2, t300),],
            "failed offline MarkUnread superseded by online MarkRead must not replay on reconnect #2"
        );
        let stored_c1 = store
            .lock()
            .unwrap()
            .conversation(&ws, &c1)
            .unwrap()
            .unwrap();
        assert_eq!(stored_c1.last_read, Some(t200));
        core.shutdown().await;
    }

    #[tokio::test]
    async fn outbox_delivery_with_local_store_or_delete_failure_never_marks_failed_or_resends() {
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let dir = std::env::temp_dir().join(format!(
            "slackless-outbox-cleanup-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("outbox.sqlite");

        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let store: SharedStore = Arc::new(Mutex::new(Store::open(&db_path).expect("open store")));
        let item_id = {
            let mut s = store.lock().unwrap();
            let payload = OutboxPayload::Message {
                content: MessageContent::plain("send once only"),
                client_msg_id: Some("cid-once".into()),
            };
            s.enqueue_outbox(
                &ws,
                &NewOutboxItem {
                    channel_id: &c1,
                    thread_ts: None,
                    kind: payload.kind(),
                    payload_json: &payload.encode(),
                    last_error: None,
                },
            )
            .expect("enqueue outbox")
            .id
        };

        let backend = RegressionBackend::default();
        // Flip the shared store to read-only right after Slack accepts `post_message`, forcing
        // both `upsert_message` AND all 3 `delete_outbox_item` attempts to fail.
        let store_for_hook = Arc::clone(&store);
        let path_for_hook = db_path.clone();
        backend.state.lock().unwrap().on_post_message = Some(Arc::new(move || {
            let ro = Store::open_read_only(&path_for_hook).expect("open read-only");
            *store_for_hook.lock().unwrap() = ro;
        }));

        let (event_tx, _rx) = futures::channel::mpsc::unbounded();
        let (media_tx, _media_rx) = futures::channel::mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
        let mut core = Core::new(
            backend.clone(),
            Arc::clone(&store),
            ws.clone(),
            Emitter(event_tx),
            media_tx,
        )
        .await;

        core.flush_outbox();
        wait_until(
            "post_message succeeded and recorded in delivered_ids",
            || {
                backend.state.lock().unwrap().posted_messages.len() == 1
                    && core.outbox_delivered_ids.lock().unwrap().contains(&item_id)
            },
        )
        .await;

        // Restore write access to the database: row must NOT have been marked Failed.
        *store.lock().unwrap() = Store::open(&db_path).expect("reopen writable");
        let row = store
            .lock()
            .unwrap()
            .get_outbox_item(item_id)
            .expect("read outbox item")
            .expect("row still present before cleanup flush");
        assert_ne!(
            row.status,
            crate::store::OutboxStatus::Failed,
            "already-posted outbox item must never be marked Failed when local store/delete fails"
        );

        // Next flush (or retry) must delete the row cleanly WITHOUT re-sending to Slack.
        core.flush_outbox();
        wait_until(
            "cleanup flush deleted already-delivered outbox item",
            || store.lock().unwrap().list_outbox(&ws).unwrap().is_empty(),
        )
        .await;
        assert_eq!(
            backend.state.lock().unwrap().posted_messages.len(),
            1,
            "already-posted outbox item must never be re-sent on cleanup flush"
        );
        assert!(
            !core.outbox_delivered_ids.lock().unwrap().contains(&item_id),
            "delivered_ids must be cleared once the outbox row is deleted"
        );

        core.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_queued_mutations_batch_skips_mark_unread_deleted_by_prior_online_mark_read() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let t50 = Ts::from("1700000050.000100");
        let t200 = Ts::from("1700000200.000100");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        let offline_id = {
            let mut s = store.lock().expect("store lock");
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Latest::Ts(t200.clone())),
                    unread_count_display: Some(1),
                    ..Default::default()
                },
            )
            .expect("seed conv");
            let payload = serde_json::to_string(&QueuedMutation::MarkUnread {
                channel: c1.clone(),
                ts: t50.clone(),
            })
            .expect("encode offline mark unread");
            s.enqueue_offline(&ws, &payload)
                .expect("enqueue offline mark unread")
        };

        // Hold `sections_order` so an online `MarkRead(C1, T200)` runs strictly ahead of the
        // offline batch item when released.
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        {
            *core.sections_order.lock().expect("sections_order lock") = Some(gate_rx);
        }

        // Queue online `MarkRead(C1, T200)` on `sections_order`.
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: c1.clone(),
            ts: t200.clone(),
        }))
        .await;

        // Start a batch that ALREADY snapshotted `offline_id` before `MarkRead(C1, T200)` ran.
        let ctx = core.ctx();
        let stealth = Arc::clone(&core.stealth_mode);
        let sections_order = Arc::clone(&core.sections_order);
        let batch_handle = tokio::spawn(Core::run_queued_mutations_batch(
            ctx,
            stealth,
            sections_order,
            vec![(
                offline_id,
                QueuedMutation::MarkUnread {
                    channel: c1.clone(),
                    ts: t50,
                },
            )],
            true,
        ));

        // Release the gate: online `MarkRead(C1, T200)` runs first, deletes `offline_id`, and
        // `run_queued_mutations_batch` must wait on `sections_order`, re-check `offline_exists`,
        // and skip replaying the deleted `MarkUnread`.
        let _ = gate_tx.send(());
        batch_handle.await.expect("batch task finished");
        wait_until("online MarkRead finished", || {
            core.tasks.active_count() == 0
        })
        .await;

        {
            let calls = backend
                .state
                .lock()
                .expect("backend lock")
                .mark_calls
                .clone();
            assert_eq!(
                calls,
                vec![(c1.clone(), t200.clone())],
                "superseded offline MarkUnread must be skipped once deleted by online MarkRead"
            );
        }
        {
            let s = store.lock().expect("store lock");
            let conv = s
                .conversation(&ws, &c1)
                .expect("read conv")
                .expect("conv exists");
            assert_eq!(conv.last_read, Some(t200));
            assert!(s.list_offline(&ws).expect("list offline").is_empty());
        }
        core.shutdown().await;
    }

    #[tokio::test]
    async fn discard_outbox_item_refuses_sending_and_discards_pending_and_failed() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let (mut core, store, _rx) = new_core(backend).await;

        let (sending_id, pending_id, failed_id) = {
            let mut s = store.lock().expect("store lock");
            let enqueue = |s: &mut Store, text: &str| {
                let payload = OutboxPayload::Message {
                    content: MessageContent::plain(text),
                    client_msg_id: None,
                };
                s.enqueue_outbox(
                    &ws,
                    &NewOutboxItem {
                        channel_id: &c1,
                        thread_ts: None,
                        kind: payload.kind(),
                        payload_json: &payload.encode(),
                        last_error: None,
                    },
                )
                .expect("enqueue outbox")
                .id
            };
            let sending_id = enqueue(&mut s, "in flight");
            let pending_id = enqueue(&mut s, "queued");
            let failed_id = enqueue(&mut s, "failed");
            assert!(s.mark_outbox_sending(sending_id).expect("mark sending"));
            s.mark_outbox_failed(failed_id, "channel_not_found")
                .expect("mark failed");
            (sending_id, pending_id, failed_id)
        };

        core.outbox_delivered_ids
            .lock()
            .expect("delivered_ids lock")
            .insert(sending_id);

        // Discarding an in-flight `Sending` item must be a no-op: keep row AND delivered_ids guard.
        core.discard_outbox_item(sending_id).await;
        {
            let s = store.lock().expect("store lock");
            let row = s
                .get_outbox_item(sending_id)
                .expect("get sending item")
                .expect("sending item must not be deleted");
            assert_eq!(row.status, crate::store::OutboxStatus::Sending);
        }
        assert!(
            core.outbox_delivered_ids
                .lock()
                .expect("delivered_ids lock")
                .contains(&sending_id),
            "discarding a Sending item must not remove its delivered_ids guard"
        );

        // Pending and Failed items still discard cleanly.
        core.discard_outbox_item(pending_id).await;
        core.discard_outbox_item(failed_id).await;
        {
            let s = store.lock().expect("store lock");
            assert!(
                s.get_outbox_item(pending_id)
                    .expect("get pending")
                    .is_none(),
                "pending item must be discarded"
            );
            assert!(
                s.get_outbox_item(failed_id).expect("get failed").is_none(),
                "failed item must be discarded"
            );
            let remaining: Vec<i64> = s
                .list_outbox(&ws)
                .expect("list outbox")
                .into_iter()
                .map(|item| item.id)
                .collect();
            assert_eq!(remaining, vec![sending_id]);
        }

        core.shutdown().await;
    }

    #[tokio::test]
    async fn retry_outbox_item_ignores_sending_offline_and_behind_earlier_pending() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        let (earlier_id, sending_id) = {
            let mut s = store.lock().expect("store lock");
            let enqueue = |s: &mut Store, text: &str| {
                let payload = OutboxPayload::Message {
                    content: MessageContent::plain(text),
                    client_msg_id: None,
                };
                s.enqueue_outbox(
                    &ws,
                    &NewOutboxItem {
                        channel_id: &c1,
                        thread_ts: None,
                        kind: payload.kind(),
                        payload_json: &payload.encode(),
                        last_error: None,
                    },
                )
                .expect("enqueue outbox")
                .id
            };
            let earlier_id = enqueue(&mut s, "earlier pending");
            let sending_id = enqueue(&mut s, "currently sending");
            assert!(s.mark_outbox_sending(sending_id).expect("mark sending"));
            (earlier_id, sending_id)
        };

        // 1. Offline retry of a `Sending` item must be a no-op and never reset it to `Pending`.
        core.is_offline = true;
        core.retry_outbox_item(sending_id).await;
        {
            let s = store.lock().expect("store lock");
            let row = s
                .get_outbox_item(sending_id)
                .expect("read sending row")
                .expect("sending row exists");
            assert_eq!(
                row.status,
                crate::store::OutboxStatus::Sending,
                "offline retry must not reset Sending item back to Pending"
            );
        }
        assert!(
            backend
                .state
                .lock()
                .expect("backend lock")
                .posted_messages
                .is_empty()
        );

        // 2. Online retry of a `Sending` item behind an earlier `Pending` item must also be a
        //    no-op: status stays `Sending` and no flush or duplicate send is spawned.
        core.is_offline = false;
        core.retry_outbox_item(sending_id).await;
        assert_eq!(
            core.tasks.active_count(),
            0,
            "retrying a Sending item must not spawn a flush task"
        );
        {
            let s = store.lock().expect("store lock");
            let row = s
                .get_outbox_item(sending_id)
                .expect("read sending row")
                .expect("sending row exists");
            assert_eq!(
                row.status,
                crate::store::OutboxStatus::Sending,
                "online retry behind earlier pending item must keep Sending status"
            );
            let earlier = s
                .get_outbox_item(earlier_id)
                .expect("read earlier row")
                .expect("earlier row exists");
            assert_eq!(earlier.status, crate::store::OutboxStatus::Pending);
        }
        assert!(
            backend
                .state
                .lock()
                .expect("backend lock")
                .posted_messages
                .is_empty(),
            "retrying a Sending item must not cause any send"
        );

        // 3. Online retry of a `Sending` item with no earlier pending item (direct-delivery branch)
        //    must also be a no-op: status stays `Sending`, no task is spawned, and nothing is sent.
        {
            let mut s = store.lock().expect("store lock");
            s.delete_outbox_item(earlier_id)
                .expect("remove earlier pending row");
        }
        core.retry_outbox_item(sending_id).await;
        assert_eq!(
            core.tasks.active_count(),
            0,
            "direct online retry of a Sending item must not spawn a delivery task"
        );
        {
            let s = store.lock().expect("store lock");
            let row = s
                .get_outbox_item(sending_id)
                .expect("read sending row")
                .expect("sending row still exists");
            assert_eq!(row.status, crate::store::OutboxStatus::Sending);
            assert!(
                backend
                    .state
                    .lock()
                    .expect("backend lock")
                    .posted_messages
                    .is_empty(),
                "retrying a Sending item directly must not trigger a duplicate send"
            );
        }

        core.shutdown().await;
    }
}
