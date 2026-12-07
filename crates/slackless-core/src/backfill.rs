//! Paged `conversations.*` fetches into the store: background history backfill walks
//! `conversations.history` (and optionally `conversations.replies` for threads) so a
//! conversation's history stays available locally even after Slack stops serving it, with
//! structured per-channel / per-workspace progress reporting and pause/resume controls.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

use crate::Event;
use crate::api::{ApiError, Page};
use crate::backend::Backend;
use crate::client::{CoreError, Emitter, SharedStore, with_store};
use crate::store::Store;
use crate::types::time::now_epoch_secs;
use crate::types::{ChannelId, Message, TeamId, Ts};
use crate::unfurl::Unfurls;

/// Pause between history pages. `conversations.history` is Tier 3 (~50 requests/minute).
pub const PAGE_DELAY: Duration = Duration::from_millis(1200);
/// How many times one page waits out a rate limit (on top of the API client's own retries).
const MAX_RATE_LIMIT_WAITS: u32 = 5;
/// `local_state` key persisting known backfill spans per workspace so restarts skip completed
/// history walks.
pub const BACKFILL_SYNCED_KEY: &str = "backfill_synced_spans";

/// The contiguous span of a conversation's channel-level history known to be in the store.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Synced {
    pub newest: Ts,
    pub oldest: Ts,
    /// `oldest` is the beginning of the conversation.
    pub complete: bool,
    /// Every thread root inside this span has also had its replies walked.
    #[serde(default)]
    pub threads_complete: bool,
}

pub(crate) type SyncedMap = Arc<Mutex<HashMap<ChannelId, Synced>>>;

/// Options for a headless [`walk_history`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryWalk {
    /// Also walk `conversations.replies` for every thread root encountered.
    pub include_threads: bool,
    /// Stop after this many history pages (`0` walks to the beginning).
    pub max_pages: usize,
}

/// Totals of a finished [`walk_history`], with the channel's synced span as the walk left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkStats {
    pub pages_fetched: u64,
    pub messages_stored: u64,
    pub threads_fetched: u64,
    pub replies_stored: u64,
    pub span: Option<Synced>,
    /// True when the walk reached the end of history (including empty channels and complete spans).
    pub reached_end: bool,
}

/// One stored history page of a headless walk, reported through [`HistorySink::on_page`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkPage<'a> {
    pub messages: u64,
    pub threads: u64,
    pub replies: u64,
    /// The channel's synced span as this page left it, once it has one.
    pub span: Option<&'a Synced>,
    /// The newest message stored above a prior span while catching up, before it merges.
    pub newest: Option<Ts>,
    /// The walk returns after this page: the history is complete or ran out.
    pub finished: bool,
}

/// What a headless history walk needs from its surroundings: pages from Slack, a store for
/// them, and the pace to keep. [`Backfill`] supplies the core's implementation (shared store,
/// event stream, pause control); the CLI its own over an `SlackApi` client and one archive.
pub trait HistorySink {
    /// The `conversations.history` page older than `latest` or at `cursor`, after waiting out
    /// rate limits.
    fn fetch(
        &mut self,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> impl Future<Output = Result<Page<Message>, ApiError>> + Send;
    /// The `conversations.replies` page of `thread_ts` at `cursor`, after waiting out rate limits.
    fn fetch_replies(
        &mut self,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> impl Future<Output = Result<Page<Message>, ApiError>> + Send;
    /// Stores one history page requested at `fetched_at`, naming the channels its unfurls point
    /// at and announcing the change; `Err` stops the walk.
    fn store(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Stores one replies page requested at `fetched_at`.
    fn store_replies(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Records the channel's synced span so a later run skips it.
    fn record_span(&mut self, span: &Synced) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Reports a stored page (and the walk ending) to whoever tracks progress.
    fn on_page(
        &mut self,
        page: &WalkPage<'_>,
    ) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Parks while a pause is in effect; returns at once when the sink cannot pause.
    fn await_resume(&mut self) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Waits [`PAGE_DELAY`] between requests.
    fn pace(&mut self) -> impl Future<Output = Result<(), CoreError>> + Send;
}

/// Walks one conversation's `conversations.history` newest-first through `sink`, starting from
/// the span `prior` an earlier walk stored: only the gap above it is fetched, then the walk jumps
/// below that span and continues to the beginning. Every page is stored before the next is
/// fetched, so an aborted walk resumes where it stopped on the next run.
pub async fn walk_history<S: HistorySink>(
    prior: Option<Synced>,
    opts: HistoryWalk,
    sink: &mut S,
) -> Result<WalkStats, CoreError> {
    // If the caller wants thread replies too, a prior span walked without threads cannot be
    // skipped; walk from newest to oldest while preserving the prior channel-level coverage.
    let needs_thread_rewalk =
        opts.include_threads && prior.as_ref().is_some_and(|p| !p.threads_complete);
    let prior_coverage = if needs_thread_rewalk {
        prior.clone()
    } else {
        None
    };
    let mut stats = WalkStats {
        pages_fetched: 0,
        messages_stored: 0,
        threads_fetched: 0,
        replies_stored: 0,
        span: prior.clone(),
        reached_end: false,
    };
    let mut catching_up = if needs_thread_rewalk { None } else { prior };
    let mut catch_up_newest: Option<Ts> = None;
    let mut saw_unfetched_threads = false;
    let mut latest: Option<Ts> = None;
    let mut cursor: Option<String> = None;
    let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut first = true;
    loop {
        if opts.max_pages > 0 && stats.pages_fetched >= opts.max_pages as u64 {
            return Ok(stats);
        }
        sink.await_resume().await?;
        if !std::mem::take(&mut first) {
            sink.pace().await?;
            sink.await_resume().await?;
        }
        let fetched_at = now_epoch_secs();
        let page = sink.fetch(latest.clone(), cursor.clone()).await?;
        let next = page
            .next_cursor
            .clone()
            .filter(|c| seen_cursors.insert(c.clone()));
        let newest = page.items.iter().map(|m| &m.ts).max().cloned();
        let oldest = page.items.iter().map(|m| &m.ts).min().cloned();
        let overlaps = catching_up
            .as_ref()
            .is_some_and(|prior| page.items.iter().any(|m| m.ts <= prior.newest));
        if !opts.include_threads
            && let Some(prior) = &catching_up
            && page
                .items
                .iter()
                .any(|m| m.ts > prior.newest && m.reply_count.unwrap_or(0) > 0)
        {
            saw_unfetched_threads = true;
        }
        let page_messages = page.items.len() as u64;
        let thread_roots: Vec<Ts> = if opts.include_threads {
            page.items
                .iter()
                .filter(|m| m.reply_count.unwrap_or(0) > 0)
                .map(|m| m.ts.clone())
                .collect()
        } else {
            Vec::new()
        };
        sink.store(page.items, fetched_at).await?;
        stats.pages_fetched += 1;
        stats.messages_stored += page_messages;

        let mut page_threads = 0u64;
        let mut page_replies = 0u64;
        for thread_ts in thread_roots {
            sink.await_resume().await?;
            sink.pace().await?;
            sink.await_resume().await?;
            page_replies += walk_thread(&thread_ts, sink).await?;
            page_threads += 1;
        }
        stats.threads_fetched += page_threads;
        stats.replies_stored += page_replies;
        let counts = (page_messages, page_threads, page_replies);

        if let Some(prior) = &catching_up {
            catch_up_newest = catch_up_newest.or(newest);
            if !overlaps && next.is_some() {
                let (messages, threads, replies) = counts;
                sink.on_page(&WalkPage {
                    messages,
                    threads,
                    replies,
                    span: None,
                    newest: catch_up_newest.clone(),
                    finished: false,
                })
                .await?;
                cursor = next;
                continue;
            }
            // Contiguous with the earlier span now (or history ended above it).
            let mut span = prior.clone();
            if let Some(n) = catch_up_newest.take().filter(|n| *n > span.newest) {
                span.newest = n;
            }
            if saw_unfetched_threads {
                span.threads_complete = false;
            }
            span.complete |= next.is_none() && !overlaps;
            catching_up = None;
            sink.record_span(&span).await?;
            let (messages, threads, replies) = counts;
            sink.on_page(&WalkPage {
                messages,
                threads,
                replies,
                span: Some(&span),
                newest: None,
                finished: span.complete,
            })
            .await?;
            stats.span = Some(span.clone());
            if span.complete {
                stats.reached_end = true;
                return Ok(stats);
            }
            latest = Some(span.oldest);
            cursor = None;
            seen_cursors.clear();
            continue;
        }

        match (&mut stats.span, newest, oldest) {
            (Some(span), newest, oldest) => {
                if let Some(newest) = newest
                    && newest > span.newest
                {
                    span.newest = newest;
                }
                if let Some(oldest) = oldest
                    && oldest < span.oldest
                {
                    span.oldest = oldest;
                }
            }
            (None, Some(newest), Some(oldest)) => {
                stats.span = Some(Synced {
                    newest,
                    oldest,
                    complete: false,
                    threads_complete: false,
                })
            }
            _ => {}
        }
        if let Some(prior) = &prior_coverage {
            if let Some(span) = &mut stats.span {
                if prior.newest > span.newest {
                    span.newest = prior.newest.clone();
                }
                if prior.oldest < span.oldest {
                    span.oldest = prior.oldest.clone();
                }
                span.complete |= prior.complete;
            } else {
                stats.span = Some(prior.clone());
            }
        }
        if next.is_none() {
            stats.reached_end = true;
            if let Some(span) = &mut stats.span {
                span.complete = true;
                if opts.include_threads {
                    span.threads_complete = true;
                }
            }
        }
        if let Some(span) = &stats.span {
            sink.record_span(span).await?;
        }
        let (messages, threads, replies) = counts;
        sink.on_page(&WalkPage {
            messages,
            threads,
            replies,
            span: stats.span.as_ref(),
            newest: None,
            finished: next.is_none(),
        })
        .await?;
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok(stats),
        }
    }
}

/// Fetches one thread's whole `conversations.replies` history through `sink`, storing every
/// page before fetching the next (so a cancelled fetch keeps what it stored), and returns the
/// replies stored. Read-only on Slack: it never moves the user's read cursor.
pub async fn walk_thread<S: HistorySink>(thread_ts: &Ts, sink: &mut S) -> Result<u64, CoreError> {
    let mut cursor: Option<String> = None;
    let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut first = true;
    let mut stored = 0u64;
    loop {
        sink.await_resume().await?;
        if !std::mem::take(&mut first) {
            sink.pace().await?;
            sink.await_resume().await?;
        }
        let fetched_at = now_epoch_secs();
        let page = sink
            .fetch_replies(thread_ts.clone(), cursor.clone())
            .await?;
        let next = page
            .next_cursor
            .filter(|next| seen_cursors.insert(next.clone()));
        stored += page.items.iter().filter(|m| &m.ts != thread_ts).count() as u64;
        sink.store_replies(page.items, fetched_at).await?;
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok(stored),
        }
    }
}

/// [`Backfill`]'s side of a headless walk: the backend's pages, the shared store, the event
/// stream and, for an explicit archive backfill, the pause control and progress events.
struct BackfillSink<'a, B: Backend> {
    backfill: &'a Backfill<B>,
    channel: &'a ChannelId,
    channel_name: Option<&'a str>,
    explicit: bool,
}

impl<B: Backend> BackfillSink<'_, B> {
    /// Announces the stored page; the walk ends once the front-end stopped listening.
    fn announce(&self) -> Result<(), CoreError> {
        if self.backfill.events.emit(Event::StoreChanged {
            channel: self.channel.clone(),
        }) {
            Ok(())
        } else {
            Err(CoreError::Cancelled)
        }
    }
}

impl<B: Backend> HistorySink for BackfillSink<'_, B> {
    async fn fetch(
        &mut self,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        self.backfill.fetch(self.channel, &latest, &cursor).await
    }

    async fn fetch_replies(
        &mut self,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        wait_out_rate_limits(|| {
            self.backfill.backend.replies_page(
                self.channel.clone(),
                thread_ts.clone(),
                cursor.clone(),
            )
        })
        .await
    }

    async fn store(&mut self, items: Vec<Message>, fetched_at: i64) -> Result<(), CoreError> {
        self.backfill
            .store_history_page(self.channel, items, fetched_at)
            .await?;
        self.announce()
    }

    async fn store_replies(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> Result<(), CoreError> {
        self.backfill
            .store_replies_page(self.channel, items, fetched_at)
            .await?;
        self.announce()
    }

    async fn record_span(&mut self, span: &Synced) -> Result<(), CoreError> {
        self.backfill
            .lock()
            .insert(self.channel.clone(), span.clone());
        self.backfill.persist_synced().await;
        Ok(())
    }

    async fn on_page(&mut self, page: &WalkPage<'_>) -> Result<(), CoreError> {
        if !self.explicit {
            return Ok(());
        }
        let ws = self.backfill.workspace.clone();
        let ch = self.channel.clone();
        let stored_count = with_store(&self.backfill.store, move |s| {
            s.channel_message_count(&ws, &ch)
        })
        .await
        .ok();
        let progress = self
            .backfill
            .control
            .update_channel(self.channel, self.channel_name, |c| {
                c.pages_fetched += 1;
                if let Some(count) = stored_count {
                    c.messages_stored = count;
                } else {
                    c.messages_stored += page.messages;
                }
                c.threads_fetched += page.threads;
                c.replies_stored += page.replies;
                if let Some(n) = &page.newest
                    && c.newest_ts.as_ref().is_none_or(|cur| n > cur)
                {
                    c.newest_ts = Some(n.clone());
                }
                if let Some(span) = page.span {
                    c.newest_ts = Some(span.newest.clone());
                    c.oldest_ts = Some(span.oldest.clone());
                    c.complete = span.complete;
                }
                if page.finished {
                    c.complete = true;
                    c.status = BackfillStatus::Complete;
                }
            });
        self.backfill.events.emit(Event::BackfillProgress(progress));
        Ok(())
    }

    async fn await_resume(&mut self) -> Result<(), CoreError> {
        if self.explicit {
            self.backfill
                .control
                .wait_if_paused(&self.backfill.events, Some(self.channel), true)
                .await;
        }
        Ok(())
    }

    async fn pace(&mut self) -> Result<(), CoreError> {
        tokio::time::sleep(self.backfill.page_delay).await;
        Ok(())
    }
}

/// Lifecycle state for a channel or workspace archive backfill job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackfillStatus {
    #[default]
    Idle,
    Running,
    Paused,
    Complete,
    Error,
}

impl BackfillStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Running => "Syncing",
            Self::Paused => "Paused",
            Self::Complete => "Complete",
            Self::Error => "Error",
        }
    }
}

/// Per-channel archive backfill progress snapshot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChannelBackfillProgress {
    pub channel: ChannelId,
    pub channel_name: Option<String>,
    pub status: BackfillStatus,
    pub pages_fetched: u64,
    pub messages_stored: u64,
    pub threads_fetched: u64,
    pub replies_stored: u64,
    pub oldest_ts: Option<Ts>,
    pub newest_ts: Option<Ts>,
    pub complete: bool,
    pub last_error: Option<String>,
}

/// Workspace-wide archive backfill progress snapshot emitted via [`Event::BackfillProgress`].
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceBackfillProgress {
    pub workspace: TeamId,
    pub status: BackfillStatus,
    pub paused: bool,
    pub active_channel: Option<ChannelId>,
    pub total_channels: usize,
    pub completed_channels: usize,
    pub pages_fetched: u64,
    pub messages_stored: u64,
    pub threads_fetched: u64,
    pub replies_stored: u64,
    pub channels: Vec<ChannelBackfillProgress>,
}

/// Shared pause/resume and progress tracker for background archive backfill workers.
#[derive(Clone)]
pub(crate) struct BackfillControl {
    paused: Arc<AtomicBool>,
    notify: Arc<Notify>,
    run_id: Arc<AtomicU64>,
    progress: Arc<Mutex<WorkspaceBackfillProgress>>,
}

impl BackfillControl {
    pub(crate) fn new(workspace: TeamId) -> Self {
        Self {
            paused: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
            run_id: Arc::new(AtomicU64::new(0)),
            progress: Arc::new(Mutex::new(WorkspaceBackfillProgress {
                workspace,
                ..Default::default()
            })),
        }
    }

    /// Claim ownership of the active explicit backfill run so stale abort/finish guards from a
    /// previously aborted task can never clobber a newer run.
    pub(crate) fn begin_run(&self) -> u64 {
        self.run_id.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Suspend active backfill workers cleanly between API pages without losing progress.
    pub(crate) fn pause(&self) -> WorkspaceBackfillProgress {
        self.paused.store(true, Ordering::Release);
        let mut p = self.lock();
        p.paused = true;
        if p.status == BackfillStatus::Running {
            p.status = BackfillStatus::Paused;
        }
        for ch in &mut p.channels {
            if ch.status == BackfillStatus::Running {
                ch.status = BackfillStatus::Paused;
            }
        }
        p.clone()
    }

    /// Resume any paused backfill workers immediately.
    pub(crate) fn resume(&self) -> WorkspaceBackfillProgress {
        self.paused.store(false, Ordering::Release);
        let snap = {
            let mut p = self.lock();
            p.paused = false;
            if p.status == BackfillStatus::Paused {
                p.status = BackfillStatus::Running;
            }
            for ch in &mut p.channels {
                if ch.status == BackfillStatus::Paused {
                    ch.status = BackfillStatus::Running;
                }
            }
            p.clone()
        };
        self.notify.notify_waiters();
        snap
    }

    /// Park cleanly while paused; returns immediately when not paused.
    pub(crate) async fn wait_if_paused(
        &self,
        events: &Emitter,
        channel: Option<&ChannelId>,
        emit_progress: bool,
    ) {
        if !self.is_paused() {
            return;
        }
        let snap = {
            let mut p = self.lock();
            p.paused = true;
            if p.status == BackfillStatus::Running {
                p.status = BackfillStatus::Paused;
            }
            if let Some(ch_id) = channel
                && let Some(entry) = p.channels.iter_mut().find(|c| c.channel == *ch_id)
                && entry.status == BackfillStatus::Running
            {
                entry.status = BackfillStatus::Paused;
            }
            p.clone()
        };
        if emit_progress {
            events.emit(Event::BackfillProgress(snap));
        }

        while self.is_paused() {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register in the waiter list *before* re-checking `is_paused()` so a concurrent
            // `resume()` (`notify_waiters()`) between the check and `.await` cannot be lost.
            notified.as_mut().enable();
            if !self.is_paused() {
                break;
            }
            notified.await;
        }

        let resumed = {
            let mut p = self.lock();
            p.paused = false;
            if p.status == BackfillStatus::Paused {
                p.status = BackfillStatus::Running;
            }
            if let Some(ch_id) = channel
                && let Some(entry) = p.channels.iter_mut().find(|c| c.channel == *ch_id)
                && entry.status == BackfillStatus::Paused
            {
                entry.status = BackfillStatus::Running;
            }
            p.clone()
        };
        if emit_progress {
            events.emit(Event::BackfillProgress(resumed));
        }
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> WorkspaceBackfillProgress {
        self.lock().clone()
    }

    fn recompute_totals(p: &mut WorkspaceBackfillProgress) {
        p.total_channels = p.channels.len();
        p.completed_channels = p.channels.iter().filter(|c| c.complete).count();
        p.pages_fetched = p.channels.iter().map(|c| c.pages_fetched).sum();
        p.messages_stored = p.channels.iter().map(|c| c.messages_stored).sum();
        p.threads_fetched = p.channels.iter().map(|c| c.threads_fetched).sum();
        p.replies_stored = p.channels.iter().map(|c| c.replies_stored).sum();
    }

    /// Populate/refresh channel rows from persisted SQLite spans and counts while preserving any
    /// in-flight counters (or resetting per-run counters when starting a fresh workspace run).
    pub(crate) fn sync_inventory(
        &self,
        channels: &[(ChannelId, Option<String>)],
        synced: &HashMap<ChannelId, Synced>,
        msg_counts: &HashMap<ChannelId, u64>,
        mark_running: bool,
    ) -> WorkspaceBackfillProgress {
        let mut p = self.lock();
        let existing: HashMap<ChannelId, ChannelBackfillProgress> = p
            .channels
            .drain(..)
            .map(|c| (c.channel.clone(), c))
            .collect();
        for (id, name) in channels {
            let span = synced.get(id);
            let stored_count = msg_counts.get(id).copied().unwrap_or(0);
            let mut entry = existing
                .get(id)
                .cloned()
                .unwrap_or_else(|| ChannelBackfillProgress {
                    channel: id.clone(),
                    channel_name: name.clone(),
                    status: if span.is_some_and(|s| s.complete) {
                        BackfillStatus::Complete
                    } else {
                        BackfillStatus::Idle
                    },
                    pages_fetched: 0,
                    messages_stored: stored_count,
                    threads_fetched: 0,
                    replies_stored: 0,
                    oldest_ts: span.map(|s| s.oldest.clone()),
                    newest_ts: span.map(|s| s.newest.clone()),
                    complete: span.is_some_and(|s| s.complete),
                    last_error: None,
                });
            if entry.channel_name.is_none() {
                entry.channel_name = name.clone();
            }
            if let Some(span) = span {
                entry.oldest_ts = Some(span.oldest.clone());
                entry.newest_ts = Some(span.newest.clone());
                entry.complete |= span.complete;
            }
            entry.messages_stored = stored_count;
            if mark_running {
                entry.pages_fetched = 0;
                entry.threads_fetched = 0;
                entry.replies_stored = 0;
                entry.last_error = None;
                entry.status = if entry.complete {
                    BackfillStatus::Complete
                } else {
                    BackfillStatus::Idle
                };
            } else if entry.complete
                && matches!(entry.status, BackfillStatus::Idle | BackfillStatus::Error)
            {
                entry.status = BackfillStatus::Complete;
                entry.last_error = None;
            }
            p.channels.push(entry);
        }
        Self::recompute_totals(&mut p);
        if mark_running {
            p.status = if p.paused {
                BackfillStatus::Paused
            } else {
                BackfillStatus::Running
            };
        } else if p.status == BackfillStatus::Idle
            && p.total_channels > 0
            && p.completed_channels == p.total_channels
        {
            p.status = BackfillStatus::Complete;
        } else if p.status == BackfillStatus::Complete
            && (p.total_channels == 0 || p.completed_channels < p.total_channels)
        {
            p.status = BackfillStatus::Idle;
        }
        p.clone()
    }

    /// Atomically mark `channel` as the active channel for an explicit run, respecting any
    /// concurrent pause without clobbering `Paused` back to `Running`.
    pub(crate) fn begin_channel(
        &self,
        channel: &ChannelId,
        channel_name: Option<&str>,
    ) -> WorkspaceBackfillProgress {
        let mut p = self.lock();
        let active_status = if p.paused {
            BackfillStatus::Paused
        } else {
            BackfillStatus::Running
        };
        p.active_channel = Some(channel.clone());
        p.status = active_status;
        if let Some(entry) = p.channels.iter_mut().find(|c| c.channel == *channel) {
            if entry.channel_name.is_none()
                && let Some(name) = channel_name
            {
                entry.channel_name = Some(name.to_owned());
            }
            entry.status = active_status;
            entry.pages_fetched = 0;
            entry.threads_fetched = 0;
            entry.replies_stored = 0;
            entry.last_error = None;
        } else {
            p.channels.push(ChannelBackfillProgress {
                channel: channel.clone(),
                channel_name: channel_name.map(ToOwned::to_owned),
                status: active_status,
                pages_fetched: 0,
                messages_stored: 0,
                threads_fetched: 0,
                replies_stored: 0,
                oldest_ts: None,
                newest_ts: None,
                complete: false,
                last_error: None,
            });
        }
        Self::recompute_totals(&mut p);
        p.clone()
    }

    pub(crate) fn update_channel(
        &self,
        channel: &ChannelId,
        channel_name: Option<&str>,
        f: impl FnOnce(&mut ChannelBackfillProgress),
    ) -> WorkspaceBackfillProgress {
        let mut p = self.lock();
        if let Some(entry) = p.channels.iter_mut().find(|c| c.channel == *channel) {
            if entry.channel_name.is_none()
                && let Some(name) = channel_name
            {
                entry.channel_name = Some(name.to_owned());
            }
            f(entry);
        } else {
            let mut entry = ChannelBackfillProgress {
                channel: channel.clone(),
                channel_name: channel_name.map(ToOwned::to_owned),
                status: BackfillStatus::Running,
                pages_fetched: 0,
                messages_stored: 0,
                threads_fetched: 0,
                replies_stored: 0,
                oldest_ts: None,
                newest_ts: None,
                complete: false,
                last_error: None,
            };
            f(&mut entry);
            p.channels.push(entry);
        }
        Self::recompute_totals(&mut p);
        p.clone()
    }

    #[cfg(test)]
    pub(crate) fn set_active_channel(
        &self,
        channel: Option<ChannelId>,
    ) -> WorkspaceBackfillProgress {
        let mut p = self.lock();
        p.active_channel = channel;
        if p.active_channel.is_some() {
            p.status = if p.paused {
                BackfillStatus::Paused
            } else {
                BackfillStatus::Running
            };
        }
        p.clone()
    }

    pub(crate) fn finish_run(
        &self,
        run_id: u64,
        had_error: bool,
    ) -> Option<WorkspaceBackfillProgress> {
        let mut p = self.lock();
        if self.run_id.load(Ordering::Acquire) != run_id {
            return None;
        }
        self.paused.store(false, Ordering::Release);
        p.paused = false;
        p.active_channel = None;
        Self::recompute_totals(&mut p);
        p.status = if had_error {
            BackfillStatus::Error
        } else if p.total_channels > 0 && p.completed_channels == p.total_channels {
            BackfillStatus::Complete
        } else {
            BackfillStatus::Idle
        };
        Some(p.clone())
    }

    /// Clean up `Running` / `Paused` state when an explicit backfill run is aborted or cancelled,
    /// without clobbering any newer run that has already claimed `run_id`.
    pub(crate) fn abort_run(
        &self,
        run_id: u64,
        channel: Option<&ChannelId>,
    ) -> Option<WorkspaceBackfillProgress> {
        let snap = {
            let mut p = self.lock();
            if self.run_id.load(Ordering::Acquire) != run_id {
                return None;
            }
            for entry in &mut p.channels {
                if channel.is_none_or(|target| entry.channel == *target)
                    && matches!(
                        entry.status,
                        BackfillStatus::Running | BackfillStatus::Paused
                    )
                {
                    entry.status = if entry.complete {
                        BackfillStatus::Complete
                    } else {
                        BackfillStatus::Idle
                    };
                }
            }
            self.paused.store(false, Ordering::Release);
            p.paused = false;
            p.active_channel = None;
            Self::recompute_totals(&mut p);
            p.status = if p.total_channels > 0 && p.completed_channels == p.total_channels {
                BackfillStatus::Complete
            } else {
                BackfillStatus::Idle
            };
            p.clone()
        };
        self.notify.notify_waiters();
        Some(snap)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WorkspaceBackfillProgress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ensures `BackfillControl` never stays stuck in `Running` or `Paused` if an explicit backfill
/// task (single-channel or whole-workspace) is aborted (e.g. shutting down or superseded).
struct BackfillRunGuard {
    control: BackfillControl,
    events: Emitter,
    run_id: u64,
    channel: Option<ChannelId>,
    finished: bool,
}

impl Drop for BackfillRunGuard {
    fn drop(&mut self) {
        if !self.finished
            && let Some(done) = self.control.abort_run(self.run_id, self.channel.as_ref())
        {
            self.events.emit(Event::BackfillProgress(done));
        }
    }
}

/// Deserialize persisted [`Synced`] spans from `local_state`, returning an empty map if absent
/// or malformed.
pub fn decode_synced_spans(raw: Option<String>) -> HashMap<ChannelId, Synced> {
    raw.and_then(|json| match serde_json::from_str(&json) {
        Ok(spans) => Some(spans),
        Err(err) => {
            tracing::warn!(%err, "stored backfill spans are malformed; starting from an empty map");
            None
        }
    })
    .unwrap_or_default()
}

/// Read persisted [`Synced`] backfill spans for `workspace` from SQLite; an unreadable value
/// is an error, not an empty map that would make a caller re-walk every channel.
pub fn read_synced_spans(
    store: &Store,
    workspace: &TeamId,
) -> crate::store::Result<HashMap<ChannelId, Synced>> {
    Ok(decode_synced_spans(
        store.local(workspace, BACKFILL_SYNCED_KEY)?,
    ))
}

/// Persist [`Synced`] backfill spans for `workspace` into SQLite `local_state`, layered over the
/// spans already stored there: a map that a failed load left without some channels must never
/// erase them. Fails without writing when the stored value cannot be read.
pub fn write_synced_spans(
    store: &mut Store,
    workspace: &TeamId,
    spans: &HashMap<ChannelId, Synced>,
) -> crate::store::Result<()> {
    let mut merged = decode_synced_spans(store.local(workspace, BACKFILL_SYNCED_KEY)?);
    merged.extend(
        spans
            .iter()
            .map(|(channel, span)| (channel.clone(), span.clone())),
    );
    let payload = serde_json::to_string(&merged)?;
    store.set_local(workspace, BACKFILL_SYNCED_KEY, &payload)
}

/// One backfill worker configuration; [`Backfill::run`] walks one conversation, and
/// [`Backfill::run_workspace`] walks an entire workspace's channels sequentially. Cancel by
/// aborting its task: every page is committed before the next is fetched, so an aborted walk
/// resumes where it stopped on the next run.
#[derive(Clone)]
pub(crate) struct Backfill<B: Backend> {
    pub backend: B,
    pub store: SharedStore,
    pub workspace: TeamId,
    pub events: Emitter,
    pub synced: SyncedMap,
    pub page_delay: Duration,
    /// Names the foreign channels the pages' unfurls point at.
    pub(crate) unfurls: Unfurls<B>,
    /// Shared pause/resume & progress state reported via [`Event::BackfillProgress`].
    pub(crate) control: BackfillControl,
}

impl<B: Backend> Backfill<B> {
    /// Fetches the newest page first (what the user is looking at), then walks older pages.
    ///
    /// When an earlier walk already covered a span, only the gap above it is fetched, then the
    /// walk jumps below that span's oldest message and continues to the beginning.
    ///
    /// Implicit conversation-open backfills stay independent of explicit archive backfill pause
    /// state and run status so pausing a workspace backfill never freezes normal sidebar channel
    /// loading, and opening a channel never clobbers an active workspace backfill's status.
    pub async fn run(self, channel: ChannelId) {
        if let Err(e) = self.walk(&channel, None, false, false).await {
            self.events.report(&format!("backfill {channel}"), e);
        }
    }

    /// Explicit archive backfill for a single channel, optionally walking `conversations.replies`
    /// for every thread root encountered (`include_threads`) and emitting live
    /// [`Event::BackfillProgress`] updates.
    pub async fn run_with_options(
        self,
        channel: ChannelId,
        channel_name: Option<String>,
        include_threads: bool,
    ) {
        let run_id = self.control.begin_run();
        let snap = self
            .control
            .begin_channel(&channel, channel_name.as_deref());
        self.events.emit(Event::BackfillProgress(snap));

        let mut guard = BackfillRunGuard {
            control: self.control.clone(),
            events: self.events.clone(),
            run_id,
            channel: Some(channel.clone()),
            finished: false,
        };

        match self
            .walk(&channel, channel_name.as_deref(), include_threads, true)
            .await
        {
            Ok(()) => {
                guard.finished = true;
                if let Some(done) = self.control.finish_run(run_id, false) {
                    self.events.emit(Event::BackfillProgress(done));
                }
            }
            Err(CoreError::Cancelled) => {
                guard.finished = true;
                if let Some(done) = self.control.abort_run(run_id, Some(&channel)) {
                    self.events.emit(Event::BackfillProgress(done));
                }
            }
            Err(e) => {
                guard.finished = true;
                let msg = e.to_string();
                let _ = self
                    .control
                    .update_channel(&channel, channel_name.as_deref(), |c| {
                        c.status = BackfillStatus::Error;
                        c.last_error = Some(msg);
                    });
                if let Some(done) = self.control.finish_run(run_id, true) {
                    self.events.emit(Event::BackfillProgress(done));
                }
                self.events.report(&format!("backfill {channel}"), e);
            }
        }
    }

    /// Walk every conversation in `channels` sequentially into SQLite, reporting live per-channel
    /// and workspace-wide progress via [`Event::BackfillProgress`] and respecting pause/resume.
    pub async fn run_workspace(
        self,
        channels: Vec<(ChannelId, Option<String>)>,
        include_threads: bool,
    ) {
        let run_id = self.control.begin_run();
        let mut guard = BackfillRunGuard {
            control: self.control.clone(),
            events: self.events.clone(),
            run_id,
            channel: None,
            finished: false,
        };

        let ws = self.workspace.clone();
        let msg_counts = with_store(&self.store, move |s| s.channel_message_counts(&ws))
            .await
            .unwrap_or_default();
        let spans = self.lock().clone();
        let initial = self
            .control
            .sync_inventory(&channels, &spans, &msg_counts, true);
        self.events.emit(Event::BackfillProgress(initial));

        let mut had_error = false;
        for (channel, name) in channels {
            self.control
                .wait_if_paused(&self.events, Some(&channel), true)
                .await;
            let started = self.control.begin_channel(&channel, name.as_deref());
            self.events.emit(Event::BackfillProgress(started));

            match self
                .walk(&channel, name.as_deref(), include_threads, true)
                .await
            {
                Ok(()) => {}
                Err(CoreError::Api(ApiError::AuthExpired(code))) => {
                    let _ = self.control.update_channel(&channel, name.as_deref(), |c| {
                        c.status = BackfillStatus::Error;
                        c.last_error = Some(code.clone());
                    });
                    guard.finished = true;
                    if let Some(done) = self.control.finish_run(run_id, true) {
                        self.events.emit(Event::BackfillProgress(done));
                    }
                    self.events.emit(Event::AuthExpired(code));
                    return;
                }
                Err(CoreError::Cancelled) => {
                    guard.finished = true;
                    if let Some(done) = self.control.abort_run(run_id, Some(&channel)) {
                        self.events.emit(Event::BackfillProgress(done));
                    }
                    return;
                }
                Err(e) => {
                    had_error = true;
                    let msg = e.to_string();
                    let err_snap = self.control.update_channel(&channel, name.as_deref(), |c| {
                        c.status = BackfillStatus::Error;
                        c.last_error = Some(msg);
                    });
                    self.events.emit(Event::BackfillProgress(err_snap));
                    self.events.report(&format!("backfill {channel}"), e);
                }
            }
        }

        guard.finished = true;
        if let Some(done) = self.control.finish_run(run_id, had_error) {
            self.events.emit(Event::BackfillProgress(done));
        }
    }

    /// Walks `channel`'s history through a [`BackfillSink`]: the headless walk over this
    /// backend, store, event stream and (when `explicit`) pause control.
    async fn walk(
        &self,
        channel: &ChannelId,
        channel_name: Option<&str>,
        include_threads: bool,
        explicit: bool,
    ) -> Result<(), CoreError> {
        let prior = self.lock().get(channel).cloned();
        let mut sink = BackfillSink {
            backfill: self,
            channel,
            channel_name,
            explicit,
        };
        walk_history(
            prior,
            HistoryWalk {
                include_threads,
                max_pages: 0,
            },
            &mut sink,
        )
        .await?;
        Ok(())
    }

    async fn persist_synced(&self) {
        let spans = self.lock().clone();
        let ws = self.workspace.clone();
        if let Err(err) = with_store(&self.store, move |s| write_synced_spans(s, &ws, &spans)).await
        {
            tracing::warn!(%err, "failed to persist backfill synced spans");
        }
    }

    async fn fetch(
        &self,
        channel: &ChannelId,
        latest: &Option<Ts>,
        cursor: &Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        wait_out_rate_limits(|| {
            self.backend
                .history_page(channel.clone(), latest.clone(), cursor.clone())
        })
        .await
    }

    /// Fetches one thread's full history (`conversations.replies`) into the store: the root
    /// followed by every reply. Every page is committed and announced before the next is
    /// fetched, so a cancelled fetch keeps what it stored. Read-only on Slack: it never moves
    /// the user's read cursor.
    pub(crate) async fn fetch_thread(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
    ) -> Result<(), CoreError> {
        self.fetch_thread_counted(channel, thread_ts).await?;
        Ok(())
    }

    async fn fetch_thread_counted(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
    ) -> Result<u64, CoreError> {
        let mut sink = BackfillSink {
            backfill: self,
            channel: &channel,
            channel_name: None,
            explicit: false,
        };
        walk_thread(&thread_ts, &mut sink).await
    }

    /// Stores one `conversations.history` page requested at `fetched_at` (unix seconds) after
    /// naming the channels its unfurls point at: live updates the page predates survive, and
    /// messages it omits within its span are tombstoned ([`Store::upsert_history_page`]).
    async fn store_history_page(
        &self,
        channel: &ChannelId,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> Result<(), CoreError> {
        self.unfurls.resolve(items.iter());
        let (ws, target) = (self.workspace.clone(), channel.clone());
        let tombstoned = with_store(&self.store, move |store| {
            store.upsert_history_page(&ws, &target, &items, fetched_at)
        })
        .await?;
        if tombstoned > 0 {
            tracing::debug!(%channel, tombstoned, "history page tombstoned messages deleted on Slack");
        }
        Ok(())
    }

    /// Stores one `conversations.replies` page requested at `fetched_at` (unix seconds) after
    /// naming the channels its unfurls point at ([`Store::upsert_replies_page`]).
    async fn store_replies_page(
        &self,
        channel: &ChannelId,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> Result<(), CoreError> {
        self.unfurls.resolve(items.iter());
        let (ws, target) = (self.workspace.clone(), channel.clone());
        with_store(&self.store, move |store| {
            store.upsert_replies_page(&ws, &target, &items, fetched_at)
        })
        .await
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<ChannelId, Synced>> {
        self.synced.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Runs `fetch` until it stops hitting a rate limit, waiting Slack's `retry_after` each time
/// (on top of the API client's own retries; at most [`MAX_RATE_LIMIT_WAITS`] waits).
pub async fn wait_out_rate_limits<T, F, Fut>(mut fetch: F) -> Result<T, ApiError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, ApiError>>,
{
    let mut waits = 0;
    loop {
        match fetch().await {
            Err(ApiError::RateLimited { retry_after }) if waits < MAX_RATE_LIMIT_WAITS => {
                waits += 1;
                tokio::time::sleep(retry_after).await;
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::{FakeBackend, fake_core_parts};
    use crate::store::Store;
    use futures::StreamExt;

    fn backfill(
        fake: &FakeBackend,
    ) -> (
        Backfill<FakeBackend>,
        futures::channel::mpsc::UnboundedReceiver<Event>,
    ) {
        let (store, events, rx) = fake_core_parts();
        let backfill = Backfill {
            backend: fake.clone(),
            store: Arc::clone(&store),
            workspace: TeamId::from("T1"),
            events: events.clone(),
            synced: SyncedMap::default(),
            page_delay: PAGE_DELAY,
            unfurls: Unfurls::new(
                fake.clone(),
                store,
                TeamId::from("T1"),
                events,
                crate::client::TaskTracker::default(),
            ),
            control: BackfillControl::new(TeamId::from("T1")),
        };
        (backfill, rx)
    }

    fn stored_ts(store: &SharedStore) -> Vec<String> {
        let store: std::sync::MutexGuard<'_, Store> = store.lock().unwrap();
        store
            .channel_history(&TeamId::from("T1"), &ChannelId::from("C1"), None, 1000)
            .unwrap()
            .into_iter()
            .map(|m| m.message.ts.0)
            .collect()
    }

    fn drain(rx: &mut futures::channel::mpsc::UnboundedReceiver<Event>) -> Vec<Event> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn walks_every_page_into_the_store() {
        let fake = FakeBackend::with_history(1..=7);
        let (bf, mut rx) = backfill(&fake);
        bf.clone().run(ChannelId::from("C1")).await;

        assert_eq!(
            stored_ts(&bf.store),
            (1..=7).map(|i| format!("{i}.0")).collect::<Vec<_>>()
        );
        assert_eq!(fake.calls().len(), 4, "pages of 2");
        let events = drain(&mut rx);
        assert!(events.iter().any(|e| {
            matches!(
                e,
                Event::StoreChanged { channel } if *channel == ChannelId::from("C1")
            )
        }));
        let span = bf.synced.lock().unwrap()[&ChannelId::from("C1")].clone();
        assert_eq!(
            span,
            Synced {
                newest: Ts::from("7.0"),
                oldest: Ts::from("1.0"),
                complete: true,
                threads_complete: false,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn waits_out_rate_limits() {
        let fake = FakeBackend::with_history(1..=3);
        fake.rate_limit_next(2);
        let (bf, mut rx) = backfill(&fake);
        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 3);
        assert!(drain(&mut rx).iter().all(|e| !matches!(e, Event::Error(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn rerun_fetches_only_the_gap_above_a_complete_span() {
        let fake = FakeBackend::with_history(1..=7);
        let (bf, _rx) = backfill(&fake);
        bf.clone().run(ChannelId::from("C1")).await;
        fake.push_history(8..=10);
        fake.clear_calls();

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 10);
        // Page 1: 10, 9. Page 2: 8, 7 -> overlaps the stored span, stop.
        assert_eq!(fake.calls().len(), 2);
        assert_eq!(
            bf.synced.lock().unwrap()[&ChannelId::from("C1")].newest,
            Ts::from("10.0")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_walk_resumes_below_the_known_span() {
        let fake = FakeBackend::with_history(1..=9);
        let (bf, _rx) = backfill(&fake);
        // An earlier walk stored 6..=9 and was cancelled.
        {
            let mut store = bf.store.lock().unwrap();
            for m in fake.messages().iter().filter(|m| m.ts >= Ts::from("6.0")) {
                store
                    .upsert_message(&bf.workspace, &ChannelId::from("C1"), m)
                    .unwrap();
            }
        }
        bf.synced.lock().unwrap().insert(
            ChannelId::from("C1"),
            Synced {
                newest: Ts::from("9.0"),
                oldest: Ts::from("6.0"),
                complete: false,
                threads_complete: false,
            },
        );

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 9);
        let calls = fake.calls();
        // Newest page overlaps immediately, then the walk jumps below 6.0.
        assert_eq!(calls[0].0, None);
        assert_eq!(calls[1], (Some(Ts::from("6.0")), None));
        assert!(bf.synced.lock().unwrap()[&ChannelId::from("C1")].complete);
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_the_task_cancels_the_walk() {
        let fake = FakeBackend::with_history(1..=40);
        let (bf, mut events) = backfill(&fake);
        let task = tokio::spawn(bf.clone().run(ChannelId::from("C1")));
        // Paused time: the walk parks in its first inter-page delay once page 1 is stored.
        loop {
            match events.next().await {
                Some(Event::StoreChanged { .. }) => break,
                Some(_) => continue,
                None => panic!("expected StoreChanged"),
            }
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(stored_ts(&bf.store).len() < 40);
    }

    #[tokio::test(start_paused = true)]
    async fn history_pages_name_the_channels_their_unfurls_point_at() {
        use crate::types::{Attachment, Conversation};

        let fake = FakeBackend::default();
        fake.set_info(Conversation {
            name: Some("third-line".into()),
            is_archived: true,
            ..Default::default()
        });
        fake.push_history(1..=1);
        fake.push_message(Message {
            ts: Ts::from("2.0"),
            text: "look at this".into(),
            attachments: vec![Attachment {
                is_msg_unfurl: true,
                channel_id: Some(ChannelId::from("CEXT")),
                from_url: Some("https://acme.slack.com/archives/CEXT/p1".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let (bf, mut rx) = backfill(&fake);
        bf.clone().run(ChannelId::from("C1")).await;

        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.next()).await {
                Ok(Some(Event::Conversations(ids))) if ids.contains(&ChannelId::from("CEXT")) => {
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => panic!("the unfurl conversation is never announced"),
            }
        }
        let stored = bf
            .store
            .lock()
            .unwrap()
            .conversation(&bf.workspace, &ChannelId::from("CEXT"))
            .unwrap()
            .expect("the foreign channel lands in the store");
        assert_eq!(stored.name.as_deref(), Some("third-line"));
        assert!(stored.is_archived, "the archived flag survives");
        assert!(
            !stored.is_member,
            "a named reference never joins the sidebar"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stuck_cursor_guard_terminates_walk_and_thread_fetch() {
        let fake = FakeBackend::with_history(1..=6);
        fake.push_thread("6.0", 1..=6);
        fake.set_stuck_cursor(true);
        let (bf, _rx) = backfill(&fake);

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(fake.calls().len(), 2);
        assert!(bf.synced.lock().unwrap()[&ChannelId::from("C1")].complete);

        bf.fetch_thread(ChannelId::from("C1"), Ts::from("6.0"))
            .await
            .unwrap();
        assert_eq!(fake.reply_calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_exhaustion_after_five_waits_reports_error() {
        let fake = FakeBackend::with_history(1..=3);
        fake.rate_limit_next(6);
        let (bf, mut rx) = backfill(&fake);

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(fake.calls().len(), 6, "initial try + 5 waits");
        assert!(stored_ts(&bf.store).is_empty());
        assert!(
            drain(&mut rx)
                .iter()
                .any(|e| matches!(e, Event::Error(msg) if msg.contains("backfill C1")))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn multi_page_catchup_over_incomplete_span_bridges_gap_and_finishes() {
        let fake = FakeBackend::with_history(1..=12);
        let (bf, _rx) = backfill(&fake);
        // Pre-seed incomplete middle span 5..=6.
        {
            let mut store = bf.store.lock().unwrap();
            for m in fake
                .messages()
                .iter()
                .filter(|m| m.ts >= Ts::from("5.0") && m.ts <= Ts::from("6.0"))
            {
                store
                    .upsert_message(&bf.workspace, &ChannelId::from("C1"), m)
                    .unwrap();
            }
        }
        bf.synced.lock().unwrap().insert(
            ChannelId::from("C1"),
            Synced {
                newest: Ts::from("6.0"),
                oldest: Ts::from("5.0"),
                complete: false,
                threads_complete: false,
            },
        );

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 12);
        let calls = fake.calls();
        assert!(
            calls
                .iter()
                .any(|(latest, _)| *latest == Some(Ts::from("5.0")))
        );
        let span = bf.synced.lock().unwrap()[&ChannelId::from("C1")].clone();
        assert_eq!(
            span,
            Synced {
                newest: Ts::from("12.0"),
                oldest: Ts::from("1.0"),
                complete: true,
                threads_complete: false,
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn empty_first_page_completes_cleanly() {
        let fake = FakeBackend::default();
        let (bf, mut rx) = backfill(&fake);

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(fake.calls().len(), 1);
        assert!(stored_ts(&bf.store).is_empty());
        let events = drain(&mut rx);
        assert!(events.contains(&Event::StoreChanged {
            channel: ChannelId::from("C1")
        }));
        assert!(
            !bf.synced
                .lock()
                .unwrap()
                .contains_key(&ChannelId::from("C1"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn receiver_drop_exits_walk_and_thread_fetch_early() {
        let fake = FakeBackend::with_history(1..=10);
        fake.push_thread("10.0", 1..=10);
        let (bf, rx) = backfill(&fake);
        drop(rx);

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(
            fake.calls().len(),
            1,
            "walk stops after first page once receiver drops"
        );

        // Nobody listens for the pages it stores, so the fetch ends as cancelled.
        assert!(matches!(
            bf.fetch_thread(ChannelId::from("C1"), Ts::from("10.0"))
                .await,
            Err(CoreError::Cancelled)
        ));
        assert_eq!(
            fake.reply_calls().len(),
            1,
            "thread fetch stops after first page once receiver drops"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn synced_spans_persist_in_local_state_across_restarts() {
        let fake = FakeBackend::with_history(1..=7);
        let (bf, _rx) = backfill(&fake);
        // A channel this session never walked, known only to the store: `bf` starts with an
        // empty map, as it does when the startup read of the stored spans fails.
        let c2 = ChannelId::from("C2");
        let c2_span = Synced {
            newest: Ts::from("50.0"),
            oldest: Ts::from("40.0"),
            complete: true,
            threads_complete: false,
        };
        write_synced_spans(
            &mut bf.store.lock().unwrap(),
            &bf.workspace,
            &HashMap::from([(c2.clone(), c2_span.clone())]),
        )
        .unwrap();
        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(fake.calls().len(), 4);

        let persisted_raw = bf
            .store
            .lock()
            .expect("store lock")
            .local(&bf.workspace, BACKFILL_SYNCED_KEY)
            .expect("local read");
        let restored = decode_synced_spans(persisted_raw);
        assert_eq!(
            restored.get(&ChannelId::from("C1")),
            Some(&Synced {
                newest: Ts::from("7.0"),
                oldest: Ts::from("1.0"),
                complete: true,
                threads_complete: false,
            })
        );
        assert_eq!(
            restored.get(&c2),
            Some(&c2_span),
            "persisting C1 must keep the spans of channels the session never loaded"
        );

        fake.push_history(8..=8);
        fake.clear_calls();
        let (events2, _rx2) = {
            let (tx, rx) = futures::channel::mpsc::unbounded();
            (Emitter(tx), rx)
        };
        let bf2 = Backfill {
            backend: fake.clone(),
            store: Arc::clone(&bf.store),
            workspace: bf.workspace.clone(),
            events: events2.clone(),
            synced: Arc::new(Mutex::new(restored)),
            page_delay: PAGE_DELAY,
            unfurls: Unfurls::new(
                fake.clone(),
                Arc::clone(&bf.store),
                bf.workspace.clone(),
                events2,
                crate::client::TaskTracker::default(),
            ),
            control: BackfillControl::new(bf.workspace.clone()),
        };
        bf2.run(ChannelId::from("C1")).await;
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn backfill_with_threads_walks_replies_and_reports_progress() {
        let fake = FakeBackend::with_history(1..=2);
        fake.push_message(Message {
            ts: Ts::from("3.0"),
            text: "thread root".into(),
            reply_count: Some(2),
            ..Default::default()
        });
        fake.push_thread("3.0", 4..=5);
        let (bf, mut rx) = backfill(&fake);

        bf.clone()
            .run_with_options(ChannelId::from("C1"), Some("general".into()), true)
            .await;

        // Thread replies landed in SQLite alongside channel history.
        let replies = bf
            .store
            .lock()
            .unwrap()
            .thread_replies(
                &TeamId::from("T1"),
                &ChannelId::from("C1"),
                &Ts::from("3.0"),
            )
            .unwrap();
        assert_eq!(replies.len(), 3, "root + 2 replies");

        let progress = bf.control.snapshot();
        assert_eq!(progress.status, BackfillStatus::Complete);
        assert_eq!(progress.threads_fetched, 1);
        assert_eq!(progress.replies_stored, 2);
        assert_eq!(progress.completed_channels, 1);
        assert!(drain(&mut rx).iter().any(|e| {
            matches!(
                e,
                Event::BackfillProgress(p) if p.status == BackfillStatus::Complete && p.threads_fetched == 1
            )
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn pause_and_resume_suspends_and_completes_workspace_backfill() {
        let fake = FakeBackend::with_history(1..=6);
        let (bf, mut rx) = backfill(&fake);
        let control = bf.control.clone();
        control.pause();
        assert!(control.is_paused());

        let task = tokio::spawn(
            bf.clone()
                .run_workspace(vec![(ChannelId::from("C1"), Some("general".into()))], false),
        );

        // Wait until the worker emits its Paused progress event.
        loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.next()).await {
                Ok(Some(Event::BackfillProgress(p))) if p.status == BackfillStatus::Paused => {
                    assert!(p.paused);
                    break;
                }
                Ok(Some(_)) => continue,
                other => panic!("expected Paused BackfillProgress, got {other:?}"),
            }
        }
        assert!(fake.calls().is_empty(), "must not fetch pages while paused");

        control.resume();
        task.await.unwrap();
        let snap = control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Complete);
        assert!(!snap.paused);
        assert_eq!(snap.completed_channels, 1);
        assert_eq!(stored_ts(&bf.store).len(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn implicit_channel_run_ignores_pause_and_does_not_clobber_active_workspace_backfill() {
        let fake = FakeBackend::with_history(1..=4);
        let (bf, _rx) = backfill(&fake);
        let control = bf.control.clone();
        control.set_active_channel(Some(ChannelId::from("C_WS")));
        control.pause();
        assert_eq!(control.snapshot().status, BackfillStatus::Paused);
        assert_eq!(
            control.snapshot().active_channel,
            Some(ChannelId::from("C_WS"))
        );

        // Implicit sidebar open (`Backfill::run`) must still complete without hanging on pause
        // and must leave the workspace backfill's active channel & paused status untouched.
        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 4);
        let snap = control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Paused);
        assert!(snap.paused);
        assert_eq!(snap.active_channel, Some(ChannelId::from("C_WS")));
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_explicit_channel_backfill_clears_running_status() {
        let fake = FakeBackend::with_history(1..=10);
        let (bf, _rx) = backfill(&fake);
        let control = bf.control.clone();
        control.pause();
        let ch = ChannelId::from("C_ABORT");

        let task = tokio::spawn(bf.clone().run_with_options(
            ch.clone(),
            Some("abort-me".into()),
            false,
        ));
        // Yield until the task marks the channel Running and parks on pause.
        for _ in 0..10 {
            tokio::task::yield_now().await;
            if control.snapshot().active_channel.as_ref() == Some(&ch) {
                break;
            }
        }
        assert_eq!(control.snapshot().active_channel.as_ref(), Some(&ch));

        task.abort();
        let _ = task.await;
        let snap = control.snapshot();
        assert_eq!(
            snap.status,
            BackfillStatus::Idle,
            "aborted paused channel backfill must reset BackfillControl to Idle"
        );
        assert!(!snap.paused);
        assert_eq!(snap.active_channel, None);
        assert_eq!(snap.channels[0].status, BackfillStatus::Idle);
    }

    fn channel_msgs(range: std::ops::RangeInclusive<u32>) -> Vec<Message> {
        range
            .map(|i| Message {
                ts: Ts::from(format!("{i}.0")),
                text: format!("m{i}"),
                ..Default::default()
            })
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_workspace_backfill_clears_running_and_paused_status() {
        // 1. Abort while Running (parked on inter-page sleep after page 1).
        let fake = FakeBackend::with_history(1..=10);
        let (bf, mut rx) = backfill(&fake);
        let control = bf.control.clone();
        let ch = ChannelId::from("C_WS_RUN");

        let task = tokio::spawn(
            bf.clone()
                .run_workspace(vec![(ch.clone(), Some("ws-run".into()))], false),
        );
        loop {
            match rx.next().await {
                Some(Event::StoreChanged { channel }) if channel == ch => break,
                Some(_) => continue,
                None => panic!("expected StoreChanged"),
            }
        }
        assert_eq!(control.snapshot().status, BackfillStatus::Running);
        assert_eq!(control.snapshot().active_channel.as_ref(), Some(&ch));

        task.abort();
        let _ = task.await;
        let snap = control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Idle);
        assert!(!snap.paused);
        assert_eq!(snap.active_channel, None);
        assert_eq!(snap.channels[0].status, BackfillStatus::Idle);

        // 2. Abort while Paused.
        control.pause();
        let task = tokio::spawn(
            bf.clone()
                .run_workspace(vec![(ch.clone(), Some("ws-run".into()))], false),
        );
        loop {
            match rx.next().await {
                Some(Event::BackfillProgress(p)) if p.status == BackfillStatus::Paused => break,
                Some(_) => continue,
                None => panic!("expected Paused BackfillProgress"),
            }
        }
        task.abort();
        let _ = task.await;
        let snap = control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Idle);
        assert!(!snap.paused);
        assert_eq!(snap.active_channel, None);
        assert_eq!(snap.channels[0].status, BackfillStatus::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn stale_abort_guard_from_superseded_run_does_not_clobber_new_run() {
        let fake = FakeBackend::default();
        let (bf, _rx) = backfill(&fake);
        let control = bf.control.clone();
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");

        let run1 = control.begin_run();
        let _ = control.begin_channel(&c1, Some("one"));
        let guard1 = BackfillRunGuard {
            control: control.clone(),
            events: bf.events.clone(),
            run_id: run1,
            channel: Some(c1.clone()),
            finished: false,
        };

        // A newer run claims ownership before the aborted run's guard drops.
        let _run2 = control.begin_run();
        let _ = control.begin_channel(&c2, Some("two"));
        drop(guard1);

        let snap = control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Running);
        assert_eq!(snap.active_channel, Some(c2));
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_backfill_continues_after_channel_error_and_recovers_on_retry() {
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let c3 = ChannelId::from("C3");
        let fake = FakeBackend::default();
        fake.set_channel_history(c1.clone(), channel_msgs(1..=3));
        fake.set_history_slack_error(c2.clone(), "not_in_channel");
        fake.set_channel_history(c3.clone(), channel_msgs(10..=11));

        let (bf, mut rx) = backfill(&fake);
        let channels = vec![
            (c1.clone(), Some("alpha".into())),
            (c2.clone(), Some("broken".into())),
            (c3.clone(), Some("gamma".into())),
        ];

        bf.clone().run_workspace(channels.clone(), false).await;

        let snap = bf.control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Error);
        assert_eq!(snap.active_channel, None);
        assert_eq!(snap.total_channels, 3);
        assert_eq!(snap.completed_channels, 2);
        assert_eq!(snap.messages_stored, 5);
        assert_eq!(snap.channels[0].status, BackfillStatus::Complete);
        assert_eq!(snap.channels[1].status, BackfillStatus::Error);
        assert!(
            snap.channels[1]
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("not_in_channel"))
        );
        assert_eq!(snap.channels[2].status, BackfillStatus::Complete);
        assert!(
            drain(&mut rx)
                .iter()
                .any(|e| matches!(e, Event::Error(msg) if msg.contains("backfill C2")))
        );

        // Fix C2 and re-run: error clears, C1/C3 are NOT double-counted, and workspace finishes Complete.
        fake.clear_history_error(&c2);
        fake.set_channel_history(c2.clone(), channel_msgs(20..=23));
        bf.clone().run_workspace(channels, false).await;

        let snap = bf.control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Complete);
        assert_eq!(snap.completed_channels, 3);
        assert_eq!(
            snap.messages_stored, 9,
            "stored message count must reflect SQLite truth without double-counting overlapping pages"
        );
        assert_eq!(snap.channels[0].messages_stored, 3);
        assert_eq!(snap.channels[1].messages_stored, 4);
        assert_eq!(snap.channels[1].last_error, None);
        assert_eq!(snap.channels[1].status, BackfillStatus::Complete);
        assert_eq!(snap.channels[2].messages_stored, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_backfill_auth_expired_stops_immediately() {
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let fake = FakeBackend::default();
        fake.set_history_auth_expired(c1.clone(), "invalid_auth");
        fake.set_channel_history(c2.clone(), channel_msgs(1..=4));

        let (bf, mut rx) = backfill(&fake);
        bf.clone()
            .run_workspace(
                vec![
                    (c1.clone(), Some("first".into())),
                    (c2.clone(), Some("second".into())),
                ],
                false,
            )
            .await;

        assert_eq!(
            fake.history_channel_calls(),
            vec![c1.clone()],
            "AuthExpired must abort workspace backfill without fetching subsequent channels"
        );
        let snap = bf.control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Error);
        assert_eq!(snap.active_channel, None);
        assert_eq!(snap.channels[0].status, BackfillStatus::Error);
        assert_eq!(snap.channels[0].last_error.as_deref(), Some("invalid_auth"));
        assert_eq!(snap.channels[1].status, BackfillStatus::Idle);
        let events = drain(&mut rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::AuthExpired(code) if code == "invalid_auth"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn workspace_backfill_receiver_drop_cancels_cleanly() {
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let fake = FakeBackend::default();
        fake.set_channel_history(c1.clone(), channel_msgs(1..=10));
        fake.set_channel_history(c2.clone(), channel_msgs(1..=10));

        let (bf, rx) = backfill(&fake);
        drop(rx);

        bf.clone()
            .run_workspace(
                vec![
                    (c1.clone(), Some("one".into())),
                    (c2.clone(), Some("two".into())),
                ],
                false,
            )
            .await;

        assert_eq!(fake.history_channel_calls(), vec![c1]);
        let snap = bf.control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Idle);
        assert_eq!(snap.active_channel, None);
        assert_eq!(snap.channels[0].status, BackfillStatus::Idle);
        assert_eq!(snap.channels[1].status, BackfillStatus::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn multi_page_thread_backfill_honors_pause_between_reply_pages() {
        let fake = FakeBackend::default();
        fake.push_message(Message {
            ts: Ts::from("1.0"),
            text: "root".into(),
            reply_count: Some(5),
            ..Default::default()
        });
        // Root + 5 replies = 6 items -> 3 reply pages of 2.
        fake.push_thread("1.0", 1..=5);
        let (bf, mut rx) = backfill(&fake);
        let control = bf.control.clone();
        let ch = ChannelId::from("C1");

        let task = tokio::spawn(
            bf.clone()
                .run_workspace(vec![(ch.clone(), Some("general".into()))], true),
        );

        // Wait for history page 1 StoreChanged, then reply page 1 StoreChanged.
        let mut store_changes = 0;
        loop {
            match rx.next().await {
                Some(Event::StoreChanged { channel }) if channel == ch => {
                    store_changes += 1;
                    if store_changes == 2 {
                        break;
                    }
                }
                Some(_) => continue,
                None => panic!("expected StoreChanged for reply page 1"),
            }
        }
        assert_eq!(fake.reply_calls().len(), 1);

        // Pause mid-thread and advance time well past PAGE_DELAY: page 2 must NOT be fetched.
        control.pause();
        tokio::time::advance(PAGE_DELAY * 10).await;
        tokio::task::yield_now().await;
        assert_eq!(
            fake.reply_calls().len(),
            1,
            "walk_thread must pause between reply pages when paused"
        );
        assert_eq!(control.snapshot().status, BackfillStatus::Paused);

        // Resume and let the remaining reply pages finish cleanly.
        control.resume();
        task.await.unwrap();
        assert_eq!(fake.reply_calls().len(), 3);
        let snap = control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Complete);
        assert_eq!(snap.threads_fetched, 1);
        assert_eq!(snap.replies_stored, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn sync_inventory_aggregates_totals_and_reconciles_statuses() {
        let control = BackfillControl::new(TeamId::from("T1"));
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        let complete_span = Synced {
            newest: Ts::from("10.0"),
            oldest: Ts::from("1.0"),
            complete: true,
            threads_complete: true,
        };

        // 1. Initial QueryBackfillProgress must aggregate workspace `messages_stored` from channels.
        let snap = control.sync_inventory(
            &[(c1.clone(), Some("one".into()))],
            &HashMap::from([(c1.clone(), complete_span.clone())]),
            &HashMap::from([(c1.clone(), 42)]),
            false,
        );
        assert_eq!(snap.status, BackfillStatus::Complete);
        assert_eq!(snap.total_channels, 1);
        assert_eq!(snap.completed_channels, 1);
        assert_eq!(snap.messages_stored, 42);

        // 2. When a new incomplete channel joins the workspace, status must demote from Complete -> Idle.
        let snap = control.sync_inventory(
            &[
                (c1.clone(), Some("one".into())),
                (c2.clone(), Some("two".into())),
            ],
            &HashMap::from([(c1.clone(), complete_span.clone())]),
            &HashMap::from([(c1.clone(), 42), (c2.clone(), 5)]),
            false,
        );
        assert_eq!(snap.status, BackfillStatus::Idle);
        assert_eq!(snap.total_channels, 2);
        assert_eq!(snap.completed_channels, 1);
        assert_eq!(snap.messages_stored, 47);

        // 3. A channel previously marked Error recovers to Complete when its persisted span completes.
        let _ = control.update_channel(&c2, Some("two"), |c| {
            c.status = BackfillStatus::Error;
            c.last_error = Some("transient".into());
        });
        let snap = control.sync_inventory(
            &[
                (c1.clone(), Some("one".into())),
                (c2.clone(), Some("two".into())),
            ],
            &HashMap::from([
                (c1.clone(), complete_span.clone()),
                (c2.clone(), complete_span),
            ]),
            &HashMap::from([(c1, 42), (c2, 15)]),
            false,
        );
        assert_eq!(snap.status, BackfillStatus::Complete);
        assert_eq!(snap.completed_channels, 2);
        assert_eq!(snap.messages_stored, 57);
        assert_eq!(snap.channels[1].status, BackfillStatus::Complete);
        assert_eq!(snap.channels[1].last_error, None);
    }

    #[tokio::test(start_paused = true)]
    async fn history_only_walk_then_threads_backfill_walks_older_threads_and_caches_completion() {
        let fake = FakeBackend::with_history(1..=1);
        fake.push_message(Message {
            ts: Ts::from("2.0"),
            text: "older thread root".into(),
            reply_count: Some(2),
            ..Default::default()
        });
        fake.push_history(3..=6);
        fake.push_thread("2.0", 1..=2);
        let (bf, _rx) = backfill(&fake);
        let ch = ChannelId::from("C1");

        // 1. Implicit sidebar open walks all 3 pages WITHOUT threads.
        bf.clone().run(ch.clone()).await;
        let span = bf.synced.lock().unwrap()[&ch].clone();
        assert!(span.complete);
        assert!(!span.threads_complete);
        assert!(fake.reply_calls().is_empty());

        // 2. Explicit workspace backfill WITH threads must re-walk to fetch older thread 2.0.
        fake.clear_calls();
        bf.clone()
            .run_workspace(vec![(ch.clone(), Some("general".into()))], true)
            .await;
        assert_eq!(fake.calls().len(), 3);
        assert_eq!(
            fake.reply_calls().len(),
            2,
            "root + 2 replies across pages of 2"
        );
        let replies = bf
            .store
            .lock()
            .unwrap()
            .thread_replies(&TeamId::from("T1"), &ch, &Ts::from("2.0"))
            .unwrap();
        assert_eq!(replies.len(), 3, "root + 2 replies");
        assert!(bf.synced.lock().unwrap()[&ch].threads_complete);

        // 3. Running workspace backfill WITH threads again skips in 1 page (threads_complete == true).
        fake.clear_calls();
        bf.clone()
            .run_workspace(vec![(ch.clone(), Some("general".into()))], true)
            .await;
        assert_eq!(fake.calls().len(), 1);

        // 4. A new thread root arrives; implicit history-only catch-up clears threads_complete so
        // the next `--threads` run won't miss it.
        fake.push_message(Message {
            ts: Ts::from("7.0"),
            text: "new thread root".into(),
            reply_count: Some(1),
            ..Default::default()
        });
        bf.clone().run(ch.clone()).await;
        let span = bf.synced.lock().unwrap()[&ch].clone();
        assert_eq!(span.newest, Ts::from("7.0"));
        assert!(span.complete);
        assert!(!span.threads_complete);
    }

    #[tokio::test(start_paused = true)]
    async fn max_pages_preserves_prior_span_during_catchup_and_thread_rewalk() {
        let fake = FakeBackend::with_history(1..=10);
        let (bf, _rx) = backfill(&fake);
        let ch = ChannelId::from("C1");

        // 1. Stopping mid-catchup (max_pages=1 above prior newest=4.0) must NOT create a hole in `prior`.
        let prior = Synced {
            newest: Ts::from("4.0"),
            oldest: Ts::from("1.0"),
            complete: true,
            threads_complete: true,
        };
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
        };
        let stats = walk_history(
            Some(prior.clone()),
            HistoryWalk {
                include_threads: false,
                max_pages: 1,
            },
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(stats.pages_fetched, 1);
        assert!(!stats.reached_end);
        assert_eq!(stats.span, Some(prior));
        assert!(!bf.synced.lock().unwrap().contains_key(&ch));

        // 2. Stopping mid-thread-rewalk (max_pages=1 over complete history-only span) preserves
        // prior `oldest` and `complete: true` while leaving `threads_complete: false`.
        let history_only = Synced {
            newest: Ts::from("10.0"),
            oldest: Ts::from("1.0"),
            complete: true,
            threads_complete: false,
        };
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
        };
        let stats = walk_history(
            Some(history_only.clone()),
            HistoryWalk {
                include_threads: true,
                max_pages: 1,
            },
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(stats.pages_fetched, 1);
        assert!(!stats.reached_end);
        assert_eq!(stats.span, Some(history_only.clone()));
        assert_eq!(bf.synced.lock().unwrap().get(&ch), Some(&history_only));
    }

    #[tokio::test(start_paused = true)]
    async fn empty_workspace_and_empty_channel_walk_stats_complete_cleanly() {
        let fake = FakeBackend::default();
        let (bf, _rx) = backfill(&fake);

        bf.clone().run_workspace(Vec::new(), true).await;
        let snap = bf.control.snapshot();
        assert_eq!(snap.status, BackfillStatus::Idle);
        assert_eq!(snap.total_channels, 0);
        assert_eq!(snap.active_channel, None);

        let ch = ChannelId::from("C_EMPTY");
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
        };
        let stats = walk_history(
            None,
            HistoryWalk {
                include_threads: true,
                max_pages: 0,
            },
            &mut sink,
        )
        .await
        .unwrap();
        assert!(stats.reached_end, "empty channel must report reached_end");
        assert_eq!(stats.span, None);
        assert_eq!(stats.pages_fetched, 1);
    }

    #[test]
    fn decode_synced_spans_handles_legacy_and_malformed_json() {
        // Legacy persisted JSON without `threads_complete` defaults to `false`.
        let legacy = r#"{"C1":{"newest":"10.0","oldest":"1.0","complete":true}}"#;
        let decoded = decode_synced_spans(Some(legacy.to_owned()));
        assert_eq!(
            decoded.get(&ChannelId::from("C1")),
            Some(&Synced {
                newest: Ts::from("10.0"),
                oldest: Ts::from("1.0"),
                complete: true,
                threads_complete: false,
            })
        );
        // Malformed JSON falls back to an empty map cleanly.
        assert!(decode_synced_spans(Some("{not valid json".to_owned())).is_empty());
        assert!(decode_synced_spans(None).is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn backfill_pause_resume_stress_never_loses_wakeup() {
        let control = Arc::new(BackfillControl::new(TeamId::from("T1")));
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        let events = Emitter(tx);

        for _ in 0..200 {
            control.pause();
            let c1 = Arc::clone(&control);
            let e1 = events.clone();
            let waiter = tokio::spawn(async move {
                c1.wait_if_paused(&e1, None, false).await;
            });
            let c2 = Arc::clone(&control);
            let resumer = tokio::spawn(async move {
                c2.resume();
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let (w, r) = tokio::join!(waiter, resumer);
                w.expect("waiter task");
                r.expect("resumer task");
            })
            .await
            .expect("wait_if_paused must never deadlock on concurrent resume");
        }
    }
}
