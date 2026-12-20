//! Paged `conversations.*` fetches into the store: background history backfill walks
//! `conversations.history` (and optionally `conversations.replies` for threads) so a
//! conversation's history stays available locally even after Slack stops serving it, with
//! structured per-channel / per-workspace progress reporting and pause/resume controls.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

use crate::Event;
use crate::api::SearchSort;
use crate::api::{ApiError, Page};
use crate::backend::Backend;
use crate::client::{CoreError, Emitter, SharedStore, with_store};
use crate::outbox::is_transient_send_error;
use crate::store::Store;
use crate::types::time::now_epoch_secs;
use crate::types::{ChannelId, Message, TeamId, Ts};
use crate::unfurl::Unfurls;

mod sweep;

pub use sweep::{
    ReplySweepSink, SEARCH_DELAY, SWEEP_EPOCH_SECS, SweepPlan, SweepStats, Swept, sweep_replies,
    utc_day,
};

/// Pause between history pages. `conversations.history` is Tier 3 (~50 requests/minute).
pub const PAGE_DELAY: Duration = Duration::from_millis(1200);
/// How many times a foreground fetch waits out a rate limit (on top of the API client's own
/// retries); background walks wait as long as Slack asks.
const MAX_RATE_LIMIT_WAITS: u32 = 5;
/// First wait after a network or Slack-side failure in a background walk; every further failure
/// doubles it, up to [`RETRY_BACKOFF_MAX`].
const RETRY_BACKOFF_MIN: Duration = Duration::from_secs(2);
const RETRY_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// `local_state` key persisting known backfill spans per workspace so restarts skip completed
/// history walks.
pub const BACKFILL_SYNCED_KEY: &str = "backfill_synced_spans";
/// `local_state` key holding `"true"` while the user has the archive backfill paused, so a
/// launch starts it paused.
pub const BACKFILL_PAUSED_KEY: &str = "backfill_paused";

/// Where [`HistorySpan::empty`] sits.
const EMPTY_HISTORY_TS: &str = "0";

/// A contiguous stretch of a conversation's history.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HistorySpan {
    pub newest: Ts,
    pub oldest: Ts,
    /// `oldest` is the beginning of the conversation.
    pub complete: bool,
}

impl HistorySpan {
    /// The stretch of a history that held nothing: at the lowest timestamp, below every message
    /// Slack could ever show, so for a conversation that never held anything no later page
    /// joins it before reaching the beginning.
    fn empty() -> Self {
        Self {
            newest: Ts::from(EMPTY_HISTORY_TS),
            oldest: Ts::from(EMPTY_HISTORY_TS),
            complete: true,
        }
    }

    fn contains(&self, ts: &Ts) -> bool {
        self.oldest <= *ts && *ts <= self.newest
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.oldest <= other.newest && other.oldest <= self.newest
    }

    /// Widens `self` by `other`, which overlaps or adjoins it.
    fn join(&mut self, other: &Self) {
        if other.newest > self.newest {
            self.newest = other.newest.clone();
        }
        if other.oldest < self.oldest {
            self.oldest = other.oldest.clone();
        }
        self.complete |= other.complete;
    }
}

/// Stretches of a conversation's history, newest first, none overlapping another. A walk cut
/// short before it reaches what earlier walks covered keeps its own stretch on top, so nothing it
/// fetched is fetched again.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
pub struct Coverage(Vec<HistorySpan>);

/// Read back through [`Coverage::insert`], so a stored list out of order or overlapping (edited
/// by hand, say) still makes a sound one.
impl<'de> serde::Deserialize<'de> for Coverage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut coverage = Self::default();
        for span in Vec::<HistorySpan>::deserialize(deserializer)? {
            coverage.insert(span);
        }
        Ok(coverage)
    }
}

impl Coverage {
    pub fn spans(&self) -> &[HistorySpan] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// One stretch from the newest message known to the beginning of the conversation.
    pub fn complete(&self) -> bool {
        matches!(self.0.as_slice(), [only] if only.complete)
    }

    pub fn newest(&self) -> Option<&Ts> {
        self.0.first().map(|s| &s.newest)
    }

    pub fn oldest(&self) -> Option<&Ts> {
        self.0.last().map(|s| &s.oldest)
    }

    fn contains(&self, ts: &Ts) -> bool {
        self.0.iter().any(|s| s.contains(ts))
    }

    /// Adds `span`, joining every stretch it overlaps. A stretch reaching the beginning of
    /// history drops whatever lies below it: those messages are gone from Slack.
    fn insert(&mut self, mut span: HistorySpan) {
        // Newest first and disjoint: joining a stretch may raise `span.newest`, but never up to
        // one it already passed, so one pass is enough.
        self.0.retain(|s| {
            let overlaps = s.overlaps(&span);
            if overlaps {
                span.join(s);
            }
            !overlaps
        });
        let at = self
            .0
            .iter()
            .position(|s| s.newest < span.newest)
            .unwrap_or(self.0.len());
        self.0.insert(at, span);
        if let Some(beginning) = self.0.iter().position(|s| s.complete) {
            self.0.truncate(beginning + 1);
        }
    }

    /// Takes in `other`, another account of the same conversation, losing nothing either holds.
    fn absorb(&mut self, other: &Self) {
        for span in &other.0 {
            self.insert(span.clone());
        }
    }
}

/// What the store holds of one conversation, for walks to resume from.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "StoredSynced")]
pub struct Synced {
    /// Its history in the store.
    pub history: Coverage,
    /// The stretches whose thread roots have all had their replies walked.
    #[serde(skip_serializing_if = "Coverage::is_empty")]
    pub threads: Coverage,
    /// Every reply posted before this instant (unix seconds) to a thread walked so far is stored:
    /// the start of the last reply sweep (which searched every thread of the conversation), or of
    /// a thread walk that walked every root from scratch. `None` until either has happened, as
    /// for threads a build without the sweep walked. A claim about the whole conversation, so two
    /// accounts merge to the later one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swept: Option<i64>,
}

impl Synced {
    /// The whole history is in the store.
    pub fn complete(&self) -> bool {
        self.history.complete()
    }

    /// Every thread root in the history has had its replies walked.
    pub fn threads_complete(&self) -> bool {
        self.threads.complete() && self.threads.newest() >= self.history.newest()
    }

    /// The newest message the store holds; none for a history that held nothing.
    pub fn newest(&self) -> Option<&Ts> {
        self.history
            .newest()
            .filter(|ts| ts.as_str() != EMPTY_HISTORY_TS)
    }

    /// The oldest message the store holds; none for a history that held nothing.
    pub fn oldest(&self) -> Option<&Ts> {
        self.history
            .spans()
            .iter()
            .rev()
            .find(|s| s.newest.as_str() != EMPTY_HISTORY_TS)
            .map(|s| &s.oldest)
            .filter(|ts| ts.as_str() != EMPTY_HISTORY_TS)
    }

    fn is_empty(&self) -> bool {
        self.history.is_empty() && self.threads.is_empty()
    }

    /// Takes in `other`, another account of the same conversation (a concurrent walk's, or the
    /// stored one), losing nothing either holds.
    fn absorb(&mut self, other: &Self) {
        self.history.absorb(&other.history);
        self.threads.absorb(&other.threads);
        self.swept = self.swept.max(other.swept);
    }
}

impl From<HistorySpan> for Synced {
    fn from(span: HistorySpan) -> Self {
        Self {
            history: Coverage(vec![span]),
            threads: Coverage::default(),
            swept: None,
        }
    }
}

/// [`Synced`] as stored: coverage, or the single span (with its `threads_complete` flag) that
/// earlier builds kept.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum StoredSynced {
    Coverage {
        history: Coverage,
        #[serde(default)]
        threads: Coverage,
        #[serde(default)]
        swept: Option<i64>,
    },
    Span {
        newest: Ts,
        oldest: Ts,
        complete: bool,
        #[serde(default)]
        threads_complete: bool,
    },
}

impl From<StoredSynced> for Synced {
    fn from(stored: StoredSynced) -> Self {
        match stored {
            StoredSynced::Coverage {
                history,
                threads,
                swept,
            } => Self {
                history,
                threads,
                swept,
            },
            StoredSynced::Span {
                newest,
                oldest,
                complete,
                threads_complete,
            } => {
                let mut synced = Self::from(HistorySpan {
                    newest,
                    oldest,
                    complete,
                });
                if threads_complete {
                    synced.threads = synced.history.clone();
                }
                synced
            }
        }
    }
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

/// Totals of a finished [`walk_history`], with what the store holds of the channel as the walk
/// left it.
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
    /// What the store holds of the channel as this page left it, once it holds anything.
    pub span: Option<&'a Synced>,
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
    /// at and announcing the change; `Err` stops the walk. `epoch` is the websocket connection
    /// epoch the request started in ([`HistorySink::conn_epoch`]); a page whose request predates
    /// the latest connect must not mark the tail verified.
    fn store(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
        epoch: Option<u64>,
    ) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Like [`Self::store`], also passing whether the page was fetched from the top of history
    /// (`latest.is_none() && cursor.is_none()`): non-top pages must never mark the tail verified.
    fn store_page(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
        epoch: Option<u64>,
        _from_top: bool,
    ) -> impl Future<Output = Result<(), CoreError>> + Send {
        self.store(items, fetched_at, epoch)
    }
    /// The websocket connection epoch when a page request starts, when this walk shares the
    /// app's websocket. `None` for a headless walk whose pages may always verify the tail.
    fn conn_epoch(&self) -> Option<u64> {
        None
    }
    /// Stores one replies page requested at `fetched_at`.
    fn store_replies(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> impl Future<Output = Result<(), CoreError>> + Send;
    /// Records what the store now holds of the channel, so a later run skips it.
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

/// Walks one conversation's `conversations.history` newest-first through `sink`, resuming from
/// what `prior` records: a history walk from the stored history, a thread walk from the stretches
/// whose threads are walked. It fetches from the top until it reaches a covered stretch, jumps
/// below it, and so on to the beginning. Every page is stored, and its progress recorded, before
/// the next is fetched, so a walk cut short anywhere resumes where it stopped.
pub async fn walk_history<S: HistorySink>(
    prior: Option<Synced>,
    opts: HistoryWalk,
    sink: &mut S,
) -> Result<WalkStats, CoreError> {
    let mut synced = prior.unwrap_or_default();
    // A thread walk starting on unwalked threads walks every root it meets: once it reaches the
    // beginning, every reply posted before it began is stored.
    let fresh_threads = (opts.include_threads && synced.threads.is_empty()).then(now_epoch_secs);
    // What earlier walks covered: its threads are walked already, and the walk jumps past it.
    let resume = if opts.include_threads {
        synced.threads.clone()
    } else {
        synced.history.clone()
    };
    let mut below = resume.spans();
    let mut stats = WalkStats {
        pages_fetched: 0,
        messages_stored: 0,
        threads_fetched: 0,
        replies_stored: 0,
        span: None,
        reached_end: false,
    };
    // The contiguous stretch this walk covered from the top, joined with every covered stretch
    // it reached.
    let mut walked: Option<HistorySpan> = None;
    let mut latest: Option<Ts> = None;
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut first = true;
    loop {
        if opts.max_pages > 0 && stats.pages_fetched >= opts.max_pages as u64 {
            stats.span = (!synced.is_empty()).then_some(synced);
            return Ok(stats);
        }
        sink.await_resume().await?;
        if !std::mem::take(&mut first) {
            sink.pace().await?;
            sink.await_resume().await?;
        }
        let from_top = latest.is_none() && cursor.is_none();
        let fetched_at = now_epoch_secs();
        let epoch = sink.conn_epoch();
        let page = sink.fetch(latest.clone(), cursor.clone()).await?;
        let next = match page.next_cursor.clone() {
            // Paging on would loop, and stopping must not pass for the end of history.
            Some(c) if !seen_cursors.insert(c.clone()) => {
                return Err(ApiError::Slack("repeated_cursor".to_owned()).into());
            }
            next => next,
        };
        let tss = || page.items.iter().map(|m| &m.ts);
        let page_span = tss()
            .max()
            .zip(tss().min())
            .map(|(newest, oldest)| HistorySpan {
                newest: newest.clone(),
                oldest: oldest.clone(),
                complete: false,
            });
        let ended = next.is_none();
        let thread_roots: Vec<Ts> = if opts.include_threads {
            page.items
                .iter()
                .filter(|m| m.reply_count.unwrap_or(0) > 0 && !resume.contains(&m.ts))
                .map(|m| m.ts.clone())
                .collect()
        } else {
            Vec::new()
        };
        let messages = page.items.len() as u64;
        sink.store_page(page.items, fetched_at, epoch, from_top)
            .await?;
        stats.pages_fetched += 1;
        stats.messages_stored += messages;

        let mut threads = 0u64;
        let mut replies = 0u64;
        for thread_ts in thread_roots {
            sink.await_resume().await?;
            sink.pace().await?;
            sink.await_resume().await?;
            match walk_thread(&thread_ts, sink).await {
                Ok(stored) => {
                    replies += stored;
                    threads += 1;
                }
                // One thread can't keep the conversation's archive from ever completing.
                Err(e) if refused_for_good(&e) => {
                    tracing::warn!(%thread_ts, %e, "skipped a thread Slack refused");
                }
                Err(e) => return Err(e),
            }
        }
        stats.threads_fetched += threads;
        stats.replies_stored += replies;

        let mut jumped = false;
        if let Some(page_span) = &page_span {
            let w = walked.get_or_insert_with(|| page_span.clone());
            w.join(page_span);
            // Join every covered stretch the walk reached; it continues below them.
            while let [reached, rest @ ..] = below
                && w.oldest <= reached.newest
            {
                w.join(reached);
                below = rest;
                jumped = true;
            }
        }
        if ended {
            // Nothing older exists: whatever lay below is gone from Slack, and a history that
            // held nothing is covered all the same.
            below = &[];
            walked.get_or_insert_with(HistorySpan::empty).complete = true;
        }
        // Nothing newer than the top of history exists: stretches stored above it hold messages
        // deleted since. Do not widen an empty history sentinel, or `Synced::newest`/`oldest`
        // will report a phantom timestamp for an emptied channel.
        if from_top
            && let Some(w) = &mut walked
            && w.oldest.as_str() != EMPTY_HISTORY_TS
            && let Some(top) = synced.history.newest().filter(|top| **top > w.newest)
        {
            w.newest = top.clone();
        }
        let finished = ended || walked.as_ref().is_some_and(|w| w.complete);
        let before = synced.clone();
        if let Some(w) = &walked {
            let mut covered = Coverage(below.to_vec());
            covered.insert(w.clone());
            if opts.include_threads {
                synced.threads = covered.clone();
                if ended && w.oldest.as_str() == EMPTY_HISTORY_TS {
                    synced.history = covered;
                } else {
                    synced.history.insert(w.clone());
                }
            } else {
                synced.history = covered;
            }
        }
        if finished {
            synced.swept = synced.swept.max(fresh_threads);
        }
        if synced != before {
            sink.record_span(&synced).await?;
        }
        sink.on_page(&WalkPage {
            messages,
            threads,
            replies,
            span: (!synced.is_empty()).then_some(&synced),
            finished,
        })
        .await?;
        if finished {
            stats.reached_end = true;
            stats.span = (!synced.is_empty()).then_some(synced);
            return Ok(stats);
        }
        if jumped {
            // Everything from the top down to `walked.oldest` is covered: continue below it.
            latest = walked.as_ref().map(|w| w.oldest.clone());
            cursor = None;
            seen_cursors.clear();
        } else {
            cursor = next;
        }
    }
}

/// Fetches one thread's whole `conversations.replies` history through `sink`, storing every
/// page before fetching the next (so a cancelled fetch keeps what it stored), and returns the
/// replies stored. Read-only on Slack: it never moves the user's read cursor.
pub async fn walk_thread<S: HistorySink>(thread_ts: &Ts, sink: &mut S) -> Result<u64, CoreError> {
    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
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
        let next = match page.next_cursor {
            // Paging on would loop, and stopping must not pass for the end of the thread.
            Some(c) if !seen_cursors.insert(c.clone()) => {
                return Err(ApiError::Slack("repeated_cursor".to_owned()).into());
            }
            next => next,
        };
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
    /// Highest message timestamp actually returned by Slack during this walk. Used to bound
    /// `extend_history_floor_with_span` so a widened deleted-message ceiling in `Synced` never
    /// pushes `history_floor.tail` past the real top of history or unverifies `tail_verified`.
    fetched_newest: Option<Ts>,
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

    fn background(&self) -> Background<'_> {
        if self.explicit {
            Background::Archive {
                row: Some(self.channel),
            }
        } else {
            Background::ChannelOpen
        }
    }
}

/// Who a background request works for, which decides what holds it back.
#[derive(Clone, Copy)]
enum Background<'a> {
    /// The archive backfill: it yields to channel opens and to the user's pause, which marks
    /// `row` (the conversation it works on, if one) paused.
    Archive { row: Option<&'a ChannelId> },
    /// A walk of a conversation the user opened: nothing holds it.
    ChannelOpen,
}

impl<B: Backend> HistorySink for BackfillSink<'_, B> {
    fn conn_epoch(&self) -> Option<u64> {
        Some(self.backfill.conn_epoch.load(Ordering::SeqCst))
    }
    async fn fetch(
        &mut self,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        self.backfill
            .settle(self.background(), || {
                self.backfill.backend.history_page(
                    self.channel.clone(),
                    latest.clone(),
                    cursor.clone(),
                )
            })
            .await
    }

    async fn fetch_replies(
        &mut self,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        let fetch = || {
            self.backfill.backend.replies_page(
                self.channel.clone(),
                thread_ts.clone(),
                cursor.clone(),
            )
        };
        // An archive walk waits failures out; a thread opened on demand reports them.
        if self.explicit {
            self.backfill.settle(self.background(), fetch).await
        } else {
            wait_out_rate_limits(fetch).await
        }
    }

    async fn store(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
        epoch: Option<u64>,
    ) -> Result<(), CoreError> {
        self.store_page(items, fetched_at, epoch, true).await
    }

    async fn store_page(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
        epoch: Option<u64>,
        from_top: bool,
    ) -> Result<(), CoreError> {
        let page_newest = items.iter().map(|m| &m.ts).max().cloned();
        if from_top {
            self.fetched_newest = page_newest;
        } else if let Some(newest) = page_newest
            && self.fetched_newest.as_ref().is_none_or(|cur| newest > *cur)
        {
            self.fetched_newest = Some(newest);
        }
        self.backfill
            .store_history_page(self.channel, items, fetched_at, epoch, from_top)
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
        let emptied = self.fetched_newest.is_none() && span.complete() && span.newest().is_none();
        let top_span = {
            let mut synced = self.backfill.lock();
            let entry = synced
                .entry(self.channel.clone())
                .and_modify(|stored| {
                    if emptied {
                        *stored = span.clone();
                    } else {
                        stored.absorb(span);
                    }
                })
                .or_insert_with(|| span.clone());
            entry
                .history
                .spans()
                .first()
                .filter(|s| {
                    s.oldest.as_str() != EMPTY_HISTORY_TS && s.newest.as_str() != EMPTY_HISTORY_TS
                })
                .map(|s| (s.oldest.clone(), s.newest.clone()))
        };
        if let Some((oldest, span_newest)) = top_span
            && let Some(fetched_newest) = &self.fetched_newest
        {
            let newest = if fetched_newest < &span_newest {
                fetched_newest.clone()
            } else {
                span_newest
            };
            if oldest <= newest {
                let ws = self.backfill.workspace.clone();
                let ch = self.channel.clone();
                with_store(&self.backfill.store, move |store| {
                    store.extend_history_floor_with_span(&ws, &ch, &oldest, &newest)
                })
                .await?;
            }
        }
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
                if let Some(span) = page.span {
                    c.newest_ts = span.newest().cloned();
                    c.oldest_ts = span.oldest().cloned();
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
        self.backfill.hold(self.background()).await;
        Ok(())
    }

    async fn pace(&mut self) -> Result<(), CoreError> {
        tokio::time::sleep(if self.explicit {
            self.backfill.archive_delay()
        } else {
            self.backfill.page_delay
        })
        .await;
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

impl WorkspaceBackfillProgress {
    /// The status to show: a pause can outlive the run it held (it is kept across launches).
    pub fn shown_status(&self) -> BackfillStatus {
        if self.paused {
            BackfillStatus::Paused
        } else {
            self.status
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
    /// Channel-open walks running now ([`Self::channel_walk`]); archive walks yield to them.
    channel_walks: Arc<AtomicUsize>,
    /// Woken when the websocket (re)connects, ending outage backoffs early.
    reconnected: Arc<Notify>,
}

/// A running channel-open walk, counted until dropped ([`BackfillControl::channel_walk`]).
pub(crate) struct ChannelWalk(BackfillControl);

impl Drop for ChannelWalk {
    fn drop(&mut self) {
        if self.0.channel_walks.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.notify.notify_waiters();
        }
    }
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
            channel_walks: Arc::new(AtomicUsize::new(0)),
            reconnected: Arc::new(Notify::new()),
        }
    }

    /// Counts a channel-open walk as running until the returned guard drops.
    pub(crate) fn channel_walk(&self) -> ChannelWalk {
        self.channel_walks.fetch_add(1, Ordering::AcqRel);
        ChannelWalk(self.clone())
    }

    fn has_channel_walks(&self) -> bool {
        self.channel_walks.load(Ordering::Acquire) > 0
    }

    /// Parks an archive walk while a channel-open walk runs: that one loads what the user is
    /// looking at, and both draw on one Tier-3 budget.
    pub(crate) async fn yield_to_channel_walks(&self) {
        while self.has_channel_walks() {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Registered before the re-check, so a walk ending in between still wakes us.
            notified.as_mut().enable();
            if !self.has_channel_walks() {
                break;
            }
            notified.await;
        }
    }

    /// Slack is reachable again: retries backing off from an outage go at once.
    pub(crate) fn connection_restored(&self) {
        self.reconnected.notify_waiters();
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
        let mut p = self.lock();
        self.paused.store(true, Ordering::Release);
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
        let snap = {
            let mut p = self.lock();
            self.paused.store(false, Ordering::Release);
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
        enum Action {
            Wait(Option<WorkspaceBackfillProgress>),
            Resume(Option<WorkspaceBackfillProgress>),
        }

        if !self.is_paused() {
            return;
        }
        let mut announced_paused = false;
        loop {
            let action = {
                let mut p = self.lock();
                if self.is_paused() {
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
                    let snap = if !announced_paused {
                        announced_paused = true;
                        Some(p.clone())
                    } else {
                        None
                    };
                    Action::Wait(snap)
                } else if !announced_paused {
                    // Resumed before entering the paused snapshot: avoid emitting a spurious
                    // `Paused` update.
                    Action::Resume(None)
                } else {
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
                    Action::Resume(Some(p.clone()))
                }
            };
            match action {
                Action::Resume(snap) => {
                    if emit_progress && let Some(resumed) = snap {
                        events.emit(Event::BackfillProgress(resumed));
                    }
                    return;
                }
                Action::Wait(snap) => {
                    if emit_progress && let Some(paused) = snap {
                        events.emit(Event::BackfillProgress(paused));
                    }
                }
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
        threads: bool,
    ) -> WorkspaceBackfillProgress {
        // An archive that includes threads is done with a conversation once its threads are.
        let done = |s: &Synced| {
            if threads {
                s.threads_complete()
            } else {
                s.complete()
            }
        };
        let mut p = self.lock();
        let existing: HashMap<ChannelId, ChannelBackfillProgress> = p
            .channels
            .drain(..)
            .map(|c| (c.channel.clone(), c))
            .collect();
        for (id, name) in channels {
            let span = synced.get(id);
            let complete = span.is_some_and(done);
            let stored_count = msg_counts.get(id).copied().unwrap_or(0);
            let mut entry = existing
                .get(id)
                .cloned()
                .unwrap_or_else(|| ChannelBackfillProgress {
                    channel: id.clone(),
                    channel_name: name.clone(),
                    status: if complete {
                        BackfillStatus::Complete
                    } else {
                        BackfillStatus::Idle
                    },
                    pages_fetched: 0,
                    messages_stored: stored_count,
                    threads_fetched: 0,
                    replies_stored: 0,
                    oldest_ts: span.and_then(Synced::oldest).cloned(),
                    newest_ts: span.and_then(Synced::newest).cloned(),
                    complete,
                    last_error: None,
                });
            if entry.channel_name.is_none() {
                entry.channel_name = name.clone();
            }
            if let Some(span) = span {
                entry.oldest_ts = span.oldest().cloned();
                entry.newest_ts = span.newest().cloned();
            }
            // A fresh run judges from the stored spans alone.
            entry.complete = complete || (!mark_running && entry.complete);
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
    /// without clobbering any newer run that has already claimed `run_id`. The user's pause
    /// outlives runs: only they lift it.
    pub(crate) fn abort_run(
        &self,
        run_id: u64,
        channel: Option<&ChannelId>,
    ) -> Option<WorkspaceBackfillProgress> {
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
        p.active_channel = None;
        Self::recompute_totals(&mut p);
        p.status = if p.total_channels > 0 && p.completed_channels == p.total_channels {
            BackfillStatus::Complete
        } else {
            BackfillStatus::Idle
        };
        Some(p.clone())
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

/// Slack refuses a thread for good (gone since, or out of reach): a retry would only fail
/// again. A transient answer is not: whoever got it fails, unrecorded, so a later run retries.
fn refused_for_good(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::Api(api @ ApiError::Slack(code))
            if code != "repeated_cursor" && !is_transient_send_error(api)
    )
}

/// Takes `other` into `map`, losing nothing either holds.
fn absorb_all(map: &mut HashMap<ChannelId, Synced>, other: HashMap<ChannelId, Synced>) {
    for (channel, span) in other {
        map.entry(channel)
            .and_modify(|held| held.absorb(&span))
            .or_insert(span);
    }
}

/// Persist [`Synced`] backfill spans for `workspace` into SQLite `local_state`, layered over the
/// spans already stored there: a map that a failed load left without some channels must never
/// erase them. Fails without writing when the stored value cannot be read. Returns the merged
/// map: everything any writer (another process included) has recorded.
pub fn write_synced_spans(
    store: &mut Store,
    workspace: &TeamId,
    spans: &HashMap<ChannelId, Synced>,
) -> crate::store::Result<HashMap<ChannelId, Synced>> {
    // One write transaction: the CLI and the app can both be writing, and neither may overwrite
    // what the other recorded between its read and its write.
    let mut merged = HashMap::new();
    store.update_local(workspace, BACKFILL_SYNCED_KEY, |stored| {
        merged = decode_synced_spans(stored);
        for (channel, span) in spans {
            merged
                .entry(channel.clone())
                .and_modify(|stored| stored.absorb(span))
                .or_insert_with(|| span.clone());
        }
        Ok(serde_json::to_string(&merged)?)
    })?;
    Ok(merged)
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
    /// Connection epoch shared with the client (see `Core::conn_epoch`): a page whose request
    /// began before the latest websocket connect must not mark the tail verified.
    pub conn_epoch: Arc<AtomicU64>,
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
        let _walking = self.control.channel_walk();
        if let Err(e) = self.walk(&channel, None, false, false).await {
            self.events.report(&format!("backfill {channel}"), e);
        }
    }

    /// Explicit archive backfill for a single channel, optionally walking `conversations.replies`
    /// for every thread root encountered (`include_threads`) and emitting live
    /// [`Event::BackfillProgress`] updates. Returns whether other walks may follow: not once the
    /// front-end stopped listening or the session expired.
    pub async fn run_with_options(
        self,
        channel: ChannelId,
        channel_name: Option<String>,
        include_threads: bool,
    ) -> bool {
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

        let walked = self
            .walk(&channel, channel_name.as_deref(), include_threads, true)
            .await;
        let result = match walked {
            Ok(()) if include_threads => {
                self.sweep_replies(&HashSet::from([channel.clone()])).await
            }
            other => other,
        };
        match result {
            Ok(()) => {
                guard.finished = true;
                if let Some(done) = self.control.finish_run(run_id, false) {
                    self.events.emit(Event::BackfillProgress(done));
                }
                true
            }
            Err(CoreError::Cancelled) => {
                guard.finished = true;
                if let Some(done) = self.control.abort_run(run_id, Some(&channel)) {
                    self.events.emit(Event::BackfillProgress(done));
                }
                false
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
                let goes_on = !matches!(e, CoreError::Api(ApiError::AuthExpired(_)));
                self.events.report(&format!("backfill {channel}"), e);
                goes_on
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

        let (ws, synced) = (self.workspace.clone(), Arc::clone(&self.synced));
        let msg_counts = with_store(&self.store, move |s| {
            // What another process (the CLI) recorded since this one last read joins its view
            // before the run orders its queue.
            match read_synced_spans(s, &ws) {
                Ok(stored) => {
                    absorb_all(
                        &mut synced.lock().unwrap_or_else(PoisonError::into_inner),
                        stored,
                    );
                }
                Err(err) => tracing::warn!(%err, "could not read the stored backfill progress"),
            }
            s.channel_message_counts(&ws)
        })
        .await
        .unwrap_or_default();
        let spans = self.lock().clone();
        let initial =
            self.control
                .sync_inventory(&channels, &spans, &msg_counts, true, include_threads);
        self.events.emit(Event::BackfillProgress(initial));

        // Unfinished conversations first: a restarted walk resumes where it stopped before it
        // catches up the finished ones (one page each).
        let mut queue = channels;
        queue.sort_by_key(|(id, _)| {
            spans.get(id).is_some_and(|s| {
                if include_threads {
                    s.threads_complete()
                } else {
                    s.complete()
                }
            })
        });
        let mut had_error = false;
        // Conversations whose walk finished this run: their thread coverage is current.
        let mut walked = HashSet::new();
        for (channel, name) in queue {
            // Spaced from whatever request came before, a previous run's included.
            tokio::time::sleep(self.archive_delay()).await;
            self.hold(Background::Archive {
                row: Some(&channel),
            })
            .await;
            let started = self.control.begin_channel(&channel, name.as_deref());
            self.events.emit(Event::BackfillProgress(started));

            match self
                .walk(&channel, name.as_deref(), include_threads, true)
                .await
            {
                Ok(()) => {
                    walked.insert(channel);
                }
                Err(e) => {
                    had_error = true;
                    if self
                        .step_failed(&mut guard, e, Some((&channel, name.as_deref())))
                        .is_break()
                    {
                        return;
                    }
                }
            }
        }
        if include_threads && let Err(e) = self.sweep_replies(&walked).await {
            let _ = self.step_failed(&mut guard, e, None);
            return;
        }

        guard.finished = true;
        if let Some(done) = self.control.finish_run(run_id, had_error) {
            self.events.emit(Event::BackfillProgress(done));
        }
    }

    /// Settles a failed step of a workspace run (one conversation's walk, `row`, or the reply
    /// sweep): an expired session or a front-end that stopped listening ends the run (`Break`);
    /// anything else marks the row failed, and the run goes on. The progress rows show it, and the
    /// run repeats every launch, so nothing is toasted.
    fn step_failed(
        &self,
        guard: &mut BackfillRunGuard,
        err: CoreError,
        row: Option<(&ChannelId, Option<&str>)>,
    ) -> std::ops::ControlFlow<()> {
        let mark_failed = |error: String| {
            row.map(|(channel, name)| {
                self.control.update_channel(channel, name, |c| {
                    c.status = BackfillStatus::Error;
                    c.last_error = Some(error);
                })
            })
        };
        match err {
            CoreError::Api(ApiError::AuthExpired(code)) => {
                mark_failed(code.clone());
                guard.finished = true;
                if let Some(done) = self.control.finish_run(guard.run_id, true) {
                    self.events.emit(Event::BackfillProgress(done));
                }
                self.events.emit(Event::AuthExpired(code));
                std::ops::ControlFlow::Break(())
            }
            CoreError::Cancelled => {
                guard.finished = true;
                if let Some(done) = self.control.abort_run(guard.run_id, row.map(|(c, _)| c)) {
                    self.events.emit(Event::BackfillProgress(done));
                }
                std::ops::ControlFlow::Break(())
            }
            e => {
                if let Some(snap) = mark_failed(e.to_string()) {
                    self.events.emit(Event::BackfillProgress(snap));
                }
                let channel = row.map(|(c, _)| c.as_str());
                tracing::warn!(?channel, %e, "archive backfill step failed");
                std::ops::ControlFlow::Continue(())
            }
        }
    }

    /// Sweeps the replies posted to the walked threads of `targets` since each one's last sweep
    /// (see [`sweep_replies`]), then records the sweep's start for every conversation it
    /// searched. Only an expired session or a cancel fails it: a search Slack refuses (a
    /// restricted team, say) is logged, and the next run sweeps again.
    async fn sweep_replies(&self, targets: &HashSet<ChannelId>) -> Result<(), CoreError> {
        let started = now_epoch_secs();
        let Some(plan) = SweepPlan::new(&self.lock(), targets.iter().cloned(), started) else {
            return Ok(());
        };
        let snap = self.control.set_active_channel(None);
        self.events.emit(Event::BackfillProgress(snap));
        match sweep::sweep_replies(&mut BackfillSweep(self), &self.workspace, &plan).await {
            Ok(swept) => {
                swept.mark(&mut self.lock(), started);
                self.persist_synced().await;
                Ok(())
            }
            Err(e @ (CoreError::Api(ApiError::AuthExpired(_)) | CoreError::Cancelled)) => Err(e),
            Err(e) => {
                tracing::warn!(%e, "reply sweep failed");
                Ok(())
            }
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
            fetched_newest: None,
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
        let (synced, ws) = (Arc::clone(&self.synced), self.workspace.clone());
        // Snapshot under the store lock: concurrent walks' writes land in order, the last one
        // with the newest map.
        if let Err(err) = with_store(&self.store, move |s| {
            let spans = synced
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let merged = write_synced_spans(s, &ws, &spans)?;
            // What another process (the CLI) recorded joins this one's view.
            absorb_all(
                &mut synced.lock().unwrap_or_else(PoisonError::into_inner),
                merged,
            );
            Ok(())
        })
        .await
        {
            tracing::warn!(%err, "failed to persist backfill synced spans");
        }
    }

    /// Pause between the requests of an archive backfill: 2.5 page delays, so the walk spends at
    /// most 40% of each Tier-3 budget and opening channels keeps the rest.
    fn archive_delay(&self) -> Duration {
        self.page_delay * 5 / 2
    }

    /// Holds archive work back while a channel-open walk runs or the user has it paused.
    async fn hold(&self, who: Background<'_>) {
        let Background::Archive { row } = who else {
            return;
        };
        loop {
            self.control.yield_to_channel_walks().await;
            self.control.wait_if_paused(&self.events, row, true).await;
            // A channel open may have started during the pause.
            if !self.control.has_channel_walks() {
                return;
            }
        }
    }

    /// Runs `fetch` until it succeeds or fails for good. A background request has nobody waiting
    /// on it and ends when its task is aborted, so a rate limit waits Slack's `retry_after` (at
    /// least [`RETRY_BACKOFF_MIN`]) however often it recurs, and a network or Slack-side failure
    /// ([`is_transient_send_error`]) backs off from [`RETRY_BACKOFF_MIN`] to
    /// [`RETRY_BACKOFF_MAX`], or until the websocket reconnects. Between attempts archive work
    /// [holds](Self::hold), so a pause stops retries too.
    async fn settle<T, Fut>(
        &self,
        who: Background<'_>,
        mut fetch: impl FnMut() -> Fut,
    ) -> Result<T, ApiError>
    where
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let mut backoff = RETRY_BACKOFF_MIN;
        loop {
            match fetch().await {
                // `Retry-After: 0` must not turn an endless retry into a busy loop.
                Err(ApiError::RateLimited { retry_after }) => {
                    tokio::time::sleep(retry_after.max(RETRY_BACKOFF_MIN)).await;
                }
                Err(err) if is_transient_send_error(&err) => {
                    tracing::debug!(%err, ?backoff, "backfill request failed; retrying");
                    tokio::select! {
                        () = tokio::time::sleep(backoff) => {}
                        () = self.control.reconnected.notified() => {}
                    }
                    backoff = (backoff * 2).min(RETRY_BACKOFF_MAX);
                }
                other => return other,
            }
            self.hold(who).await;
        }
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
            fetched_newest: None,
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
        epoch: Option<u64>,
        from_top: bool,
    ) -> Result<(), CoreError> {
        self.unfurls.resolve(items.iter());
        let (ws, target) = (self.workspace.clone(), channel.clone());
        let conn_epoch = Arc::clone(&self.conn_epoch);
        let tombstoned = with_store(&self.store, move |store| {
            let may_verify_tail =
                from_top && epoch.is_none_or(|e| conn_epoch.load(Ordering::SeqCst) == e);
            store.upsert_history_page_with_verification(
                &ws,
                &target,
                &items,
                fetched_at,
                may_verify_tail,
            )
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

/// The app's side of a reply sweep: searches and thread walks paced like the archive walk,
/// holding for the user's pause and channel opens, and ending once nobody listens.
struct BackfillSweep<'a, B: Backend>(&'a Backfill<B>);

impl<B: Backend> ReplySweepSink for BackfillSweep<'_, B> {
    async fn search(
        &mut self,
        query: String,
        page: usize,
    ) -> Result<crate::api::RemoteMessagePage, CoreError> {
        let bf = self.0;
        if bf.events.is_closed() {
            return Err(CoreError::Cancelled);
        }
        tokio::time::sleep(bf.archive_delay()).await;
        let who = Background::Archive { row: None };
        bf.hold(who).await;
        Ok(bf
            .settle(who, || {
                bf.backend
                    .search_remote_messages(query.clone(), SearchSort::Timestamp, page, true)
            })
            .await?)
    }

    async fn read<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(&Store) -> crate::store::Result<T> + Send + 'static,
    ) -> Result<T, CoreError> {
        with_store(&self.0.store, move |s| read(s)).await
    }

    async fn walk_thread(&mut self, channel: &ChannelId, thread_ts: &Ts) -> Result<u64, CoreError> {
        let bf = self.0;
        if bf.events.is_closed() {
            return Err(CoreError::Cancelled);
        }
        tokio::time::sleep(bf.archive_delay()).await;
        let mut sink = BackfillSink {
            backfill: bf,
            channel,
            channel_name: None,
            explicit: true,
            fetched_newest: None,
        };
        let replies = walk_thread(thread_ts, &mut sink).await?;
        let snap = bf.control.update_channel(channel, None, |c| {
            c.threads_fetched += 1;
            c.replies_stored += replies;
        });
        bf.events.emit(Event::BackfillProgress(snap));
        Ok(replies)
    }

    async fn history(
        &mut self,
        channel: &ChannelId,
        cursor: Option<String>,
    ) -> Result<Page<Message>, CoreError> {
        let bf = self.0;
        if bf.events.is_closed() {
            return Err(CoreError::Cancelled);
        }
        tokio::time::sleep(bf.archive_delay()).await;
        let mut sink = BackfillSink {
            backfill: bf,
            channel,
            channel_name: None,
            explicit: true,
            fetched_newest: None,
        };
        sink.await_resume().await?;
        Ok(sink.fetch(None, cursor).await?)
    }
}

/// Runs `fetch` until it stops hitting a rate limit, waiting Slack's `retry_after` (at least
/// [`RETRY_BACKOFF_MIN`]) each time (on top of the API client's own retries; at most
/// [`MAX_RATE_LIMIT_WAITS`] waits).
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
                tokio::time::sleep(retry_after.max(RETRY_BACKOFF_MIN)).await;
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sweep::{self, DAY_SECS, SEARCH_PAGE_CAP, search_before_day};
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
            conn_epoch: Arc::new(AtomicU64::new(0)),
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

    /// Messages `newest.0` down to `oldest.0`.
    fn stretch(newest: u32, oldest: u32, complete: bool) -> HistorySpan {
        HistorySpan {
            newest: Ts::from(format!("{newest}.0")),
            oldest: Ts::from(format!("{oldest}.0")),
            complete,
        }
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
            Synced::from(HistorySpan {
                newest: Ts::from("7.0"),
                oldest: Ts::from("1.0"),
                complete: true,
            })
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
            bf.synced.lock().unwrap()[&ChannelId::from("C1")].newest(),
            Some(&Ts::from("10.0"))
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
            Synced::from(HistorySpan {
                newest: Ts::from("9.0"),
                oldest: Ts::from("6.0"),
                complete: false,
            }),
        );

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 9);
        let calls = fake.calls();
        // Newest page overlaps immediately, then the walk jumps below 6.0.
        assert_eq!(calls[0].0, None);
        assert_eq!(calls[1], (Some(Ts::from("6.0")), None));
        assert!(bf.synced.lock().unwrap()[&ChannelId::from("C1")].complete());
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
        let (bf, mut rx) = backfill(&fake);

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(fake.calls().len(), 2);
        // A repeated cursor stops the walk without passing for the end of history.
        assert!(!bf.synced.lock().unwrap()[&ChannelId::from("C1")].complete());
        assert!(
            drain(&mut rx)
                .iter()
                .any(|e| matches!(e, Event::Error(msg) if msg.contains("repeated_cursor")))
        );

        let thread_err = bf
            .fetch_thread(ChannelId::from("C1"), Ts::from("6.0"))
            .await
            .expect_err("repeated cursor in walk_thread must return an error");
        assert!(
            matches!(
                thread_err,
                CoreError::Api(ApiError::Slack(ref code)) if code == "repeated_cursor"
            ),
            "expected repeated_cursor error from walk_thread, got {thread_err:?}"
        );
        assert_eq!(fake.reply_calls().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn walk_outlasts_more_rate_limits_than_a_foreground_fetch() {
        let fake = FakeBackend::with_history(1..=3);
        fake.rate_limit_next(MAX_RATE_LIMIT_WAITS * 2);
        let (bf, mut rx) = backfill(&fake);

        bf.clone().run(ChannelId::from("C1")).await;
        assert_eq!(stored_ts(&bf.store).len(), 3);
        assert_eq!(fake.calls().len(), MAX_RATE_LIMIT_WAITS as usize * 2 + 2);
        assert!(drain(&mut rx).iter().all(|e| !matches!(e, Event::Error(_))));
    }

    /// Eight failures, then success: a rate limit waits its `retry_after`, an outage backs off
    /// 2s, 4s, ... capped at 60s, and a permanent error returns at once.
    #[tokio::test(start_paused = true)]
    async fn background_retry_outlasts_throttling_and_outages_but_not_permanent_errors() {
        /// The failure, and how long it was retried for (`None`: returned at once).
        type Case = (fn() -> ApiError, Option<u64>);
        const OUTAGE: u64 = 2 + 4 + 8 + 16 + 32 + 60 + 60 + 60;
        let cases: [Case; 7] = [
            (
                || ApiError::RateLimited {
                    retry_after: Duration::from_secs(30),
                },
                Some(8 * 30),
            ),
            (
                || ApiError::RateLimited {
                    retry_after: Duration::ZERO,
                },
                Some(8 * 2),
            ),
            (
                || ApiError::Status {
                    status: 503,
                    body: String::new(),
                },
                Some(OUTAGE),
            ),
            (|| ApiError::Slack("internal_error".into()), Some(OUTAGE)),
            (|| ApiError::Slack("channel_not_found".into()), None),
            (|| ApiError::AuthExpired("invalid_auth".into()), None),
            (
                || ApiError::Status {
                    status: 400,
                    body: String::new(),
                },
                None,
            ),
        ];
        let (bf, _rx) = backfill(&FakeBackend::default());
        for (error, retried_for_secs) in cases {
            let started = tokio::time::Instant::now();
            let mut attempts = 0u32;
            let result = bf
                .settle(Background::ChannelOpen, || {
                    attempts += 1;
                    let attempt = attempts;
                    async move {
                        if attempt > 8 {
                            Ok(attempt)
                        } else {
                            Err(error())
                        }
                    }
                })
                .await;
            let elapsed = started.elapsed().as_secs();
            match retried_for_secs {
                Some(secs) => {
                    assert_eq!(result.ok(), Some(9), "{:?}", error());
                    assert_eq!(elapsed, secs, "{:?}", error());
                }
                None => {
                    assert!(result.is_err(), "{:?}", error());
                    assert_eq!((attempts, elapsed), (1, 0), "{:?}", error());
                }
            }
        }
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
            Synced::from(HistorySpan {
                newest: Ts::from("6.0"),
                oldest: Ts::from("5.0"),
                complete: false,
            }),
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
            Synced::from(HistorySpan {
                newest: Ts::from("12.0"),
                oldest: Ts::from("1.0"),
                complete: true,
            })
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
            bf.synced.lock().unwrap()[&ChannelId::from("C1")].complete(),
            "an empty history is covered"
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
        let c2_span = Synced::from(HistorySpan {
            newest: Ts::from("50.0"),
            oldest: Ts::from("40.0"),
            complete: true,
        });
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
            Some(&Synced::from(HistorySpan {
                newest: Ts::from("7.0"),
                oldest: Ts::from("1.0"),
                complete: true,
            }))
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
            conn_epoch: Arc::new(AtomicU64::new(0)),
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
        assert!(snap.paused, "the user's pause outlives the run");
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
        assert!(snap.paused, "the user's pause outlives the run");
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
            drain(&mut rx).iter().all(|e| !matches!(e, Event::Error(_))),
            "the progress rows carry the error; the every-launch run raises no toast"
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
        let complete_span = Synced::from(HistorySpan {
            newest: Ts::from("10.0"),
            oldest: Ts::from("1.0"),
            complete: true,
        });

        // 1. Initial QueryBackfillProgress must aggregate workspace `messages_stored` from channels.
        let snap = control.sync_inventory(
            &[(c1.clone(), Some("one".into()))],
            &HashMap::from([(c1.clone(), complete_span.clone())]),
            &HashMap::from([(c1.clone(), 42)]),
            false,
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
        assert!(span.complete());
        assert!(!span.threads_complete());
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
        assert!(bf.synced.lock().unwrap()[&ch].threads_complete());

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
        assert_eq!(span.newest(), Some(&Ts::from("7.0")));
        assert!(span.complete());
        assert!(!span.threads_complete());
    }

    #[tokio::test(start_paused = true)]
    async fn max_pages_preserves_prior_span_during_catchup_and_thread_rewalk() {
        let fake = FakeBackend::with_history(1..=10);
        let (bf, _rx) = backfill(&fake);
        let ch = ChannelId::from("C1");

        // 1. Stopping mid-catchup (max_pages=1 above prior newest=4.0) keeps `prior` and the page
        // it fetched, as its own stretch on top: no hole, and nothing to fetch again.
        let prior = Synced::from(stretch(4, 1, true));
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
            fetched_newest: None,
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
        let caught_up = Synced {
            history: Coverage(vec![stretch(10, 9, false), stretch(4, 1, true)]),
            ..prior
        };
        assert_eq!(stats.span, Some(caught_up.clone()));
        assert_eq!(bf.synced.lock().unwrap().get(&ch), Some(&caught_up));

        // 2. Stopping mid-thread-walk (max_pages=1 over a complete history-only span) keeps the
        // history span and records how far the thread walk got.
        let history_only = Synced::from(stretch(10, 1, true));
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
            fetched_newest: None,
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
        let walked = Synced {
            threads: Coverage(vec![stretch(10, 9, false)]),
            ..history_only
        };
        assert_eq!(stats.span, Some(walked.clone()));
        assert_eq!(bf.synced.lock().unwrap().get(&ch), Some(&walked));
    }

    /// Restarts cut walks short at any page; each walk resumes from what the last one recorded.
    /// Across history-only and thread walks, fresh or over a history-only span, every walk ends
    /// complete, fetches each thread once, and spends exactly one extra page per resume.
    #[tokio::test(start_paused = true)]
    async fn sliced_walks_resume_where_they_stopped() {
        for include_threads in [false, true] {
            for prior in ["fresh", "history", "gapped", "legacy"] {
                for slice in 2..=4 {
                    let fake = FakeBackend::default();
                    for i in 1..=12u32 {
                        fake.push_message(Message {
                            ts: Ts::from(format!("{i}.0")),
                            reply_count: (i % 3 == 0).then_some(1),
                            ..Default::default()
                        });
                    }
                    fake.push_thread("3.0", 1..=1);
                    let (bf, _rx) = backfill(&fake);
                    let ch = ChannelId::from("C1");
                    match prior {
                        "history" => {
                            bf.clone().run(ch.clone()).await;
                            fake.clear_calls();
                        }
                        "gapped" => {
                            // Stretches earlier walks left, gaps between: 10..9, 5..4, 2..1.
                            let held = Coverage(vec![
                                stretch(10, 9, false),
                                stretch(5, 4, false),
                                stretch(2, 1, true),
                            ]);
                            let mut store = bf.store.lock().unwrap();
                            for m in fake.messages().iter().filter(|m| held.contains(&m.ts)) {
                                store.upsert_message(&bf.workspace, &ch, m).unwrap();
                            }
                            bf.synced.lock().unwrap().insert(
                                ch.clone(),
                                Synced {
                                    history: held,
                                    threads: Coverage::default(),
                                    swept: None,
                                },
                            );
                        }
                        "legacy" => {
                            // A build without the sweep walked it all, threads too.
                            bf.clone().run(ch.clone()).await;
                            fake.clear_calls();
                            let mut synced = bf.synced.lock().unwrap();
                            let walked = synced.get_mut(&ch).unwrap();
                            walked.threads = walked.history.clone();
                        }
                        _ => {}
                    }
                    let case = format!("threads={include_threads} prior={prior} slice={slice}");

                    let mut walks = 0;
                    loop {
                        walks += 1;
                        assert!(walks <= 12, "{case}: never finishes");
                        let prior = bf.synced.lock().unwrap().get(&ch).cloned();
                        let mut sink = BackfillSink {
                            backfill: &bf,
                            channel: &ch,
                            channel_name: None,
                            explicit: false,
                            fetched_newest: None,
                        };
                        let opts = HistoryWalk {
                            include_threads,
                            max_pages: slice,
                        };
                        if walk_history(prior, opts, &mut sink)
                            .await
                            .unwrap()
                            .reached_end
                        {
                            break;
                        }
                    }

                    let span = bf.synced.lock().unwrap()[&ch].clone();
                    let legacy = prior == "legacy";
                    assert!(span.complete(), "{case}");
                    assert_eq!(span.threads_complete(), include_threads || legacy, "{case}");
                    // A walk cut short vouches for nothing: other threads may predate it.
                    assert_eq!(span.swept, None, "{case}");
                    let stored = stored_ts(&bf.store);
                    assert!(
                        (1..=12).all(|i| stored.contains(&format!("{i}.0"))),
                        "{case}"
                    );
                    let mut roots: Vec<Ts> = fake.reply_calls().into_iter().map(|c| c.0).collect();
                    roots.sort();
                    roots.dedup();
                    assert_eq!(
                        fake.reply_calls().len(),
                        roots.len(),
                        "{case}: a thread refetched"
                    );
                    let walked_roots = if include_threads && !legacy { 4 } else { 0 };
                    assert_eq!(roots.len(), walked_roots, "{case}");
                    let calls = fake.calls().len();
                    match (prior, include_threads) {
                        ("history", false) | ("legacy", _) => assert_eq!(calls, walks, "{case}"),
                        // Jumping past the stretches it reaches: the four pages they leave
                        // uncovered, plus a page per resume.
                        ("gapped", false) => assert_eq!(calls, 4 + walks, "{case}"),
                        _ => assert_eq!(calls, 6 + walks - 1, "{case}"),
                    }
                }
            }
        }
    }

    /// Outages back off until the websocket reconnects, and a pause holds retries too.
    #[tokio::test(start_paused = true)]
    async fn archive_retries_wake_on_reconnect_and_hold_while_paused() {
        let (bf, mut rx) = backfill(&FakeBackend::default());
        let ch = ChannelId::from("C1");
        let attempts = std::cell::Cell::new(0u32);
        let started = tokio::time::Instant::now();
        let archive = Background::Archive { row: Some(&ch) };
        let fetch = bf.settle(archive, || {
            attempts.set(attempts.get() + 1);
            let attempt = attempts.get();
            async move {
                if attempt > 1 {
                    Ok(())
                } else {
                    Err(ApiError::Status {
                        status: 503,
                        body: String::new(),
                    })
                }
            }
        });
        let drive = async {
            bf.control.pause();
            tokio::time::sleep(Duration::from_millis(500)).await;
            bf.control.connection_restored();
            tokio::time::sleep(Duration::from_millis(100)).await;
            // The backoff (2s) ended at the reconnect, and the walk now holds on the pause.
            assert!(
                drain(&mut rx)
                    .iter()
                    .any(|e| matches!(e, Event::BackfillProgress(p) if p.paused))
            );
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(attempts.get(), 1, "no retry while paused");
            bf.control.resume();
        };
        let (result, ()) = tokio::join!(fetch, drive);
        assert!(result.is_ok());
        assert_eq!(attempts.get(), 2);
        assert!(started.elapsed() < Duration::from_secs(601));
    }

    #[tokio::test(start_paused = true)]
    async fn archive_walk_waits_for_channel_open_walks() {
        let fake = FakeBackend::with_history(1..=3);
        let (bf, _rx) = backfill(&fake);
        let channel_open = bf.control.channel_walk();
        let task = tokio::spawn(
            bf.clone()
                .run_workspace(vec![(ChannelId::from("C1"), None)], false),
        );
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(fake.calls().is_empty(), "the open channel has the budget");
        drop(channel_open);
        task.await.unwrap();
        assert_eq!(stored_ts(&bf.store).len(), 3);
    }

    #[test]
    fn absorb_joins_overlaps_keeps_disjoint_stretches_and_drops_what_history_ended_above() {
        // (stored, incoming, result)
        let cases = [
            (
                vec![stretch(10, 5, false)],
                vec![stretch(12, 8, false)],
                vec![stretch(12, 5, false)],
            ),
            (
                vec![stretch(10, 5, false)],
                vec![stretch(6, 1, true)],
                vec![stretch(10, 1, true)],
            ),
            (
                vec![stretch(10, 1, true)],
                vec![stretch(12, 11, false)],
                vec![stretch(12, 11, false), stretch(10, 1, true)],
            ),
            (
                vec![stretch(10, 5, false)],
                vec![stretch(12, 11, true)],
                vec![stretch(12, 11, true)],
            ),
            (
                vec![
                    stretch(20, 18, false),
                    stretch(9, 7, false),
                    stretch(3, 1, true),
                ],
                vec![stretch(19, 8, false)],
                vec![stretch(20, 7, false), stretch(3, 1, true)],
            ),
            (
                vec![stretch(12, 11, true)],
                vec![stretch(10, 5, false)],
                vec![stretch(12, 11, true)],
            ),
            (
                vec![stretch(20, 18, false), stretch(9, 7, false)],
                vec![stretch(8, 5, false)],
                vec![stretch(20, 18, false), stretch(9, 5, false)],
            ),
        ];
        for (stored, incoming, result) in cases {
            let as_synced = |spans: &[HistorySpan]| Synced {
                history: Coverage(spans.to_vec()),
                threads: Coverage(spans.to_vec()),
                swept: None,
            };
            let mut merged = as_synced(&stored);
            merged.absorb(&as_synced(&incoming));
            assert_eq!(merged, as_synced(&result), "{stored:?} + {incoming:?}");
        }
        // The later sweep wins, whichever account carries it.
        for (stored, incoming) in [(Some(5), None), (None, Some(5)), (Some(3), Some(5))] {
            let mut merged = Synced {
                swept: stored,
                ..Synced::default()
            };
            merged.absorb(&Synced {
                swept: incoming,
                ..Synced::default()
            });
            assert_eq!(merged.swept, Some(5), "{stored:?} + {incoming:?}");
        }
    }

    /// A long absence leaves a multi-page gap above the stored history. A catch-up cut short
    /// keeps what it fetched, so the next walk skips those pages: 5 requests here, where starting
    /// the catch-up over would take 6.
    #[tokio::test(start_paused = true)]
    async fn catch_up_cut_short_keeps_what_it_fetched() {
        let fake = FakeBackend::with_history(1..=6);
        let (bf, _rx) = backfill(&fake);
        let ch = ChannelId::from("C1");
        bf.clone().run(ch.clone()).await;
        fake.push_history(7..=14);
        let walk = |max_pages| {
            let bf = &bf;
            let ch = &ch;
            async move {
                let prior = bf.synced.lock().unwrap().get(ch).cloned();
                let mut sink = BackfillSink {
                    backfill: bf,
                    channel: ch,
                    channel_name: None,
                    explicit: false,
                    fetched_newest: None,
                };
                let opts = HistoryWalk {
                    include_threads: false,
                    max_pages,
                };
                walk_history(prior, opts, &mut sink).await.unwrap()
            }
        };

        assert!(!walk(2).await.reached_end);
        assert_eq!(
            bf.synced.lock().unwrap()[&ch].history,
            Coverage(vec![stretch(14, 11, false), stretch(6, 1, true)])
        );

        fake.push_history(15..=16);
        fake.clear_calls();
        assert!(walk(0).await.reached_end);
        assert_eq!(fake.calls().len(), 5);
        assert!(bf.synced.lock().unwrap()[&ch].complete());
        assert_eq!(stored_ts(&bf.store).len(), 16);
    }

    #[tokio::test(start_paused = true)]
    async fn reply_sweep_walks_only_threads_missing_new_replies() {
        let fake = FakeBackend::with_history(1..=1);
        fake.push_message(Message {
            ts: Ts::from("2.0"),
            reply_count: Some(1),
            ..Default::default()
        });
        fake.push_thread("2.0", 1..=1);
        let (bf, _rx) = backfill(&fake);
        let ch = ChannelId::from("C1");
        let targets = vec![(ch.clone(), Some("general".to_owned()))];
        let swept_at = || bf.synced.lock().unwrap().get(&ch).and_then(|s| s.swept);

        // 1. The first run walks every thread; its sweep looks back and finds nothing.
        bf.clone().run_workspace(targets.clone(), true).await;
        let first = swept_at().expect("the sweep records when it ran");
        let searches = fake.search_calls();
        assert_eq!(searches.len(), 1);
        assert!(
            searches[0].0.starts_with("is:thread in:<#C1> after:"),
            "{searches:?}"
        );
        // Every thread was walked from scratch in this run: the sweep reaches back to the walk.
        assert!(!searches[0].0.contains("after:2026-11-16"), "{searches:?}");
        let replies_before = fake.reply_calls().len();

        // 2. While slackless was closed, a reply landed in thread 2.0. Search also finds a reply
        // the store already holds, and one in a conversation the archive leaves out.
        fake.push_thread("2.0", 2..=2);
        let held = Message {
            ts: Ts::from("9.0.1"),
            thread_ts: Some(Ts::from("9.0")),
            ..Default::default()
        };
        bf.store
            .lock()
            .unwrap()
            .upsert_message(&bf.workspace, &ch, &held)
            .unwrap();
        let hit = |channel: &str, ts: &str, thread: &str| crate::api::RemoteMessageHit {
            channel: ChannelId::from(channel),
            channel_name: None,
            message: Message {
                ts: Ts::from(ts),
                thread_ts: Some(Ts::from(thread)),
                ..Default::default()
            },
        };
        // Search may name a reply's thread only in its permalink.
        let mut new_reply = hit("C1", "2.0.2", "2.0");
        new_reply.message.thread_ts = None;
        new_reply.message.permalink =
            Some("https://acme.slack.com/archives/C1/p2000002?thread_ts=2.0&cid=C1".to_owned());
        // Its hits are older than the last sweep: one page is enough, whatever else Slack has.
        fake.set_search(
            vec![vec![
                new_reply,
                hit("C1", "9.0.1", "9.0"),
                hit("C_ELSEWHERE", "5.0.1", "5.0"),
            ]],
            5,
        );
        bf.clone().run_workspace(targets.clone(), true).await;
        assert_eq!(fake.search_calls().len(), searches.len() + 1);

        let walked: HashSet<Ts> = fake.reply_calls()[replies_before..]
            .iter()
            .map(|(thread, _)| thread.clone())
            .collect();
        assert_eq!(walked, HashSet::from([Ts::from("2.0")]));
        let thread = bf
            .store
            .lock()
            .unwrap()
            .thread_replies(&bf.workspace, &ch, &Ts::from("2.0"))
            .unwrap();
        assert!(thread.iter().any(|m| m.message.ts == Ts::from("2.0.2")));
        assert!(swept_at().is_some_and(|at| at >= first));

        // 3. Threads a build without the sweep walked carry no mark: the next sweep reaches back to
        // slackless's first day (less the index lag and the time-zone margin), then marks them.
        let legacy = {
            let mut synced = bf.synced.lock().unwrap();
            synced.get_mut(&ch).unwrap().swept = None;
            serde_json::to_string(&*synced).unwrap()
        };
        bf.store
            .lock()
            .unwrap()
            .set_local(&bf.workspace, BACKFILL_SYNCED_KEY, &legacy)
            .unwrap();
        bf.clone().run_workspace(targets, true).await;
        let window = fake.search_calls().last().unwrap().0.clone();
        assert!(window.contains("after:2026-11-16"), "{window}");
        assert!(swept_at().is_some(), "the sweep marks what it covered");

        // 4. A thread backfill of just this conversation sweeps it too.
        let searched = fake.search_calls().len();
        bf.clone().run_with_options(ch.clone(), None, true).await;
        assert_eq!(fake.search_calls().len(), searched + 1);
    }

    /// A conversation far behind the rest is searched alone over the rest of its window instead
    /// of widening the shared search; one search can't name (a DM whose peer is unknown) has its
    /// history walked instead, and one whose history Slack refuses is never counted as swept.
    #[tokio::test(start_paused = true)]
    async fn an_outlier_is_searched_alone_and_only_covered_conversations_count() {
        let fake = FakeBackend::default();
        let (bf, _rx) = backfill(&fake);
        fake.set_search(vec![vec![]], 1);
        fake.set_history_slack_error(ChannelId::from("D_GONE"), "channel_not_found");
        let recent = 1_800_000_000; // 2027-01-15T08:00Z
        let plan = SweepPlan {
            targets: HashMap::from([
                (ChannelId::from("C1"), recent),
                (ChannelId::from("C2"), recent),
                (ChannelId::from("C3"), recent),
                (ChannelId::from("C4"), recent),
                (ChannelId::from("C5"), recent),
                (ChannelId::from("C_OLD"), SWEEP_EPOCH_SECS),
                (ChannelId::from("D_UNKNOWN"), SWEEP_EPOCH_SECS - DAY_SECS),
                // Reaching furthest back, but never covered: the sweep doesn't report it.
                (ChannelId::from("D_GONE"), SWEEP_EPOCH_SECS - 2 * DAY_SECS),
            ]),
        };

        let swept = sweep::sweep_replies(&mut BackfillSweep(&bf), &bf.workspace, &plan)
            .await
            .unwrap();
        let queries: Vec<String> = fake.search_calls().into_iter().map(|(q, _)| q).collect();
        // Shared from the median reach (less the index lag and the time-zone margin), then the
        // outlier alone, up to where the shared search began.
        assert_eq!(
            queries,
            [
                "is:thread after:2027-01-13",
                "is:thread in:<#C_OLD> after:2026-11-16 before:2027-01-17",
            ]
        );
        assert_eq!(
            swept.covered,
            HashSet::from(
                ["C1", "C2", "C3", "C4", "C5", "C_OLD", "D_UNKNOWN"].map(ChannelId::from)
            )
        );
        // The two DMs search can't name were walked instead, one history pass each.
        assert_eq!(fake.calls().len(), 2);
        assert_eq!(swept.stats.since, Some(SWEEP_EPOCH_SECS - DAY_SECS));
    }

    /// A thread Slack refuses for good (deleted since, or out of reach) is skipped: the walk still
    /// reaches the beginning and covers the conversation's threads. A transient answer fails the
    /// walk instead, so nothing claims the thread was walked.
    #[tokio::test(start_paused = true)]
    async fn a_thread_slack_refuses_for_good_does_not_stop_the_walk() {
        // (Slack's answer for the thread, whether the walk carries on past it)
        for (code, carries_on) in [("thread_not_found", true), ("internal_error", false)] {
            let fake = FakeBackend::with_history(1..=3);
            fake.push_message(Message {
                ts: Ts::from("4.0"),
                reply_count: Some(2),
                ..Default::default()
            });
            fake.refuse_replies(code);
            let (bf, _rx) = backfill(&fake);
            let ch = ChannelId::from("C1");
            let mut sink = BackfillSink {
                backfill: &bf,
                channel: &ch,
                channel_name: None,
                explicit: false,
                fetched_newest: None,
            };
            let opts = HistoryWalk {
                include_threads: true,
                max_pages: 0,
            };
            let walked = walk_history(None, opts, &mut sink).await;
            assert_eq!(walked.is_ok(), carries_on, "{code}");
            let Ok(stats) = walked else { continue };
            assert!(stats.span.is_some_and(|s| s.threads_complete()), "{code}");

            // A sweep finding a new reply there skips the thread too, and still counts the
            // conversation searched.
            let reply = Message {
                ts: Ts::from("4.9"),
                thread_ts: Some(Ts::from("4.0")),
                ..Default::default()
            };
            let hit = crate::api::RemoteMessageHit {
                channel: ch.clone(),
                channel_name: None,
                message: reply,
            };
            fake.set_search(vec![vec![hit]], 1);
            let plan = SweepPlan {
                targets: HashMap::from([(ch.clone(), SWEEP_EPOCH_SECS)]),
            };
            let swept = sweep::sweep_replies(&mut BackfillSweep(&bf), &bf.workspace, &plan)
                .await
                .unwrap();
            assert_eq!(swept.covered, HashSet::from([ch.clone()]), "{code}");
        }
    }

    /// What another process (the CLI) records joins the app's view: a launch run fetches nothing
    /// the CLI archived, and the app's next write takes in what it recorded meanwhile.
    #[tokio::test(start_paused = true)]
    async fn the_app_takes_in_coverage_another_process_recorded() {
        let fake = FakeBackend::with_history(1..=6);
        let (bf, _rx) = backfill(&fake);
        let cli_archives = |ch: &str| {
            write_synced_spans(
                &mut bf.store.lock().unwrap(),
                &bf.workspace,
                &HashMap::from([(ChannelId::from(ch), Synced::from(stretch(6, 1, true)))]),
            )
            .unwrap();
        };

        // Archived before the run: only the newest page, which reaches what the CLI stored.
        cli_archives("C1");
        bf.clone()
            .run_workspace(vec![(ChannelId::from("C1"), None)], false)
            .await;
        assert_eq!(fake.calls().len(), 1);

        cli_archives("C_CLI");
        bf.clone().run(ChannelId::from("C2")).await;
        let synced = bf.synced.lock().unwrap();
        assert!(
            synced
                .get(&ChannelId::from("C_CLI"))
                .is_some_and(Synced::complete)
        );
    }

    /// Days too dense for Slack to page through: the shared search narrows once, can't narrow
    /// further, so each conversation is searched on its own, and that ends too.
    #[tokio::test(start_paused = true)]
    async fn capped_reply_search_narrows_by_day_then_searches_each_conversation() {
        // (seconds between hits, passes as (conversation searched alone, narrowed)). Hits an
        // hour apart narrow once; Slack answers the same again, so the search ends. Hits too close
        // to narrow go straight to the conversations, searched in order.
        type Passes = &'static [(Option<&'static str>, bool)];
        let cases: [(i64, Passes); 2] = [
            (
                3600,
                &[
                    (None, false),
                    (None, true),
                    (Some("C1"), false),
                    (Some("C1"), true),
                    (Some("C2"), false),
                    (Some("C2"), true),
                ],
            ),
            (
                0,
                &[(None, false), (Some("C1"), false), (Some("C2"), false)],
            ),
        ];
        for (spread, shape) in cases {
            let fake = FakeBackend::default();
            let (bf, _rx) = backfill(&fake);
            // One hit a page, and Slack claims more pages than it pages through.
            let newest = 1_700_000_000;
            let pages = (0..SEARCH_PAGE_CAP as i64)
                .map(|p| {
                    vec![crate::api::RemoteMessageHit {
                        channel: ChannelId::from("C_ELSEWHERE"),
                        channel_name: None,
                        message: Message {
                            ts: Ts::from(format!("{}.000100", newest - p * spread)),
                            ..Default::default()
                        },
                    }]
                })
                .collect();
            fake.set_search(pages, 2 * SEARCH_PAGE_CAP);
            // Threads with a reply since the reach (…00), quiet since (…01), of unknown activity
            // (…02), with a reply an hour before it, inside the index lag (…04), and a message
            // no one replied to (…03).
            let parent = |ts: &str, replies: u32, latest: Option<&str>| Message {
                ts: Ts::from(ts),
                reply_count: Some(replies),
                latest_reply: latest.map(Ts::from),
                ..Default::default()
            };
            for m in [
                parent("1698000000.000100", 2, Some("1699500000.000100")),
                parent("1698000001.000100", 2, Some("1698500000.000100")),
                parent("1698000002.000100", 2, None),
                parent("1698000003.000100", 0, None),
                parent("1698000004.000100", 2, Some("1698996400.000100")),
            ] {
                fake.push_message(m);
            }
            let plan = SweepPlan {
                targets: HashMap::from([
                    (ChannelId::from("C2"), 1_699_000_000),
                    (ChannelId::from("C1"), 1_699_000_000),
                ]),
            };

            // A stop rule that never fires fails here instead of hanging.
            let mut sink = BackfillSweep(&bf);
            let sweep = sweep::threads_missing_replies(&mut sink, &bf.workspace, &plan);
            let (missing, covered) =
                tokio::time::timeout(Duration::from_secs(DAY_SECS as u64), sweep)
                    .await
                    .expect("the search never ends")
                    .unwrap();
            // Too busy for search even alone: each walks every thread active in its window.
            let missing: HashSet<(ChannelId, Ts)> = missing.into_iter().collect();
            let expected: HashSet<(ChannelId, Ts)> = ["C1", "C2"]
                .into_iter()
                .flat_map(|c| {
                    [
                        "1698000000.000100",
                        "1698000002.000100",
                        "1698000004.000100",
                    ]
                    .map(|ts| (ChannelId::from(c), Ts::from(ts)))
                })
                .collect();
            assert_eq!(missing, expected, "spread={spread}");
            assert_eq!(
                fake.calls().len(),
                6,
                "spread={spread}: the whole history of each"
            );
            assert_eq!(covered.len(), 2, "spread={spread}: both were checked whole");
            let searches = fake.search_calls();
            let passes: Vec<&[(String, usize)]> = searches.chunks(SEARCH_PAGE_CAP).collect();
            assert_eq!(passes.len(), shape.len(), "spread={spread}");
            let oldest = newest - (SEARCH_PAGE_CAP as i64 - 1) * spread;
            let below = format!("before:{}", search_before_day(oldest).0);
            for (pass, &(alone, narrowed)) in passes.iter().zip(shape) {
                for (query, _) in pass.iter() {
                    let scoped = match alone {
                        Some(c) => query.contains(&format!("in:<#{c}>")),
                        None => !query.contains("in:<"),
                    };
                    assert!(scoped, "spread={spread} {alone:?}: {query}");
                    assert_eq!(query.contains(&below), narrowed, "spread={spread}: {query}");
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_walk_keeps_the_recorded_thread_progress() {
        let fake = FakeBackend::with_history(1..=6);
        let (bf, _rx) = backfill(&fake);
        let ch = ChannelId::from("C1");
        let threads = Coverage(vec![stretch(6, 3, false)]);
        bf.synced.lock().unwrap().insert(
            ch.clone(),
            Synced {
                history: threads.clone(),
                threads: threads.clone(),
                swept: None,
            },
        );

        // A channel open that read its prior before the archive walk recorded anything.
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
            fetched_newest: None,
        };
        let opts = HistoryWalk {
            include_threads: false,
            max_pages: 0,
        };
        walk_history(None, opts, &mut sink).await.unwrap();

        let span = bf.synced.lock().unwrap()[&ch].clone();
        assert_eq!(span.history, Coverage(vec![stretch(6, 1, true)]));
        assert_eq!(span.threads, threads);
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
        assert!(fake.search_calls().is_empty(), "no conversations, no sweep");

        let ch = ChannelId::from("C_EMPTY");
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
            fetched_newest: None,
        };
        // Never held anything, or emptied on Slack since a walk left a stretch: either way the
        // whole (empty) history is covered.
        let mut nothing = None;
        for prior in [None, Some(Synced::from(stretch(9, 5, false)))] {
            let stats = walk_history(
                prior.clone(),
                HistoryWalk {
                    include_threads: true,
                    max_pages: 0,
                },
                &mut sink,
            )
            .await
            .unwrap();
            assert!(stats.reached_end, "{prior:?}");
            assert_eq!(stats.pages_fetched, 1, "{prior:?}");
            let span = stats.span.expect("an empty history is covered");
            assert!(
                span.complete() && span.threads_complete(),
                "{prior:?}: {span:?}"
            );
            if prior.is_none() {
                assert_eq!(span.newest(), None, "no message to show");
                nothing = Some(span);
            }
        }

        // Messages that turn up later in a conversation that held nothing (a clock ahead of
        // Slack's, say) may be older than that walk: the next one still pages to the beginning.
        for i in 1..=4u32 {
            fake.push_message(Message {
                ts: Ts::from(format!("{i}.0")),
                ..Default::default()
            });
        }
        fake.clear_calls();
        let opts = HistoryWalk {
            include_threads: false,
            max_pages: 0,
        };
        let stats = walk_history(nothing, opts, &mut sink).await.unwrap();
        assert_eq!(fake.calls().len(), 2, "both pages");
        let stored = bf
            .store
            .lock()
            .unwrap()
            .channel_message_count(&bf.workspace, &ch);
        assert_eq!(stored.unwrap(), 4);
        assert!(stats.span.is_some_and(|s| s.complete()));

        // A stretch above the marker (messages since, a walk cut short) shows its oldest.
        let above = Synced {
            history: Coverage(vec![stretch(9, 5, false), HistorySpan::empty()]),
            ..Synced::default()
        };
        assert_eq!(above.oldest(), Some(&Ts::from("5.0")));
    }

    #[test]
    fn decode_synced_spans_handles_legacy_and_malformed_json() {
        // Legacy persisted JSON without `threads_complete` defaults to `false`.
        let legacy = r#"{"C1":{"newest":"10.0","oldest":"1.0","complete":true}}"#;
        let decoded = decode_synced_spans(Some(legacy.to_owned()));
        assert_eq!(
            decoded.get(&ChannelId::from("C1")),
            Some(&Synced::from(HistorySpan {
                newest: Ts::from("10.0"),
                oldest: Ts::from("1.0"),
                complete: true,
            }))
        );
        // `threads_complete` from before thread spans reads as every thread in the span walked.
        let flagged =
            r#"{"C1":{"newest":"10.0","oldest":"1.0","complete":true,"threads_complete":true}}"#;
        let span = decode_synced_spans(Some(flagged.to_owned()))[&ChannelId::from("C1")].clone();
        assert!(span.threads_complete());
        let encoded =
            serde_json::to_string(&HashMap::from([(ChannelId::from("C1"), &span)])).unwrap();
        assert_eq!(
            decode_synced_spans(Some(encoded))[&ChannelId::from("C1")],
            span
        );
        // Malformed JSON falls back to an empty map cleanly.
        assert!(decode_synced_spans(Some("{not valid json".to_owned())).is_empty());
        assert!(decode_synced_spans(None).is_empty());

        // BackfillControl::update_channel creates/updates per-channel entries, fills missing names,
        // recomputes workspace totals, and tracks set_active_channel.
        let ctrl = BackfillControl::new(TeamId::from("T1"));
        let ch = ChannelId::from("C_NEW");
        let snap1 = ctrl.update_channel(&ch, None, |c| {
            c.pages_fetched = 2;
            c.messages_stored = 50;
            c.threads_fetched = 3;
            c.replies_stored = 12;
        });
        assert_eq!(snap1.channels.len(), 1);
        assert_eq!(snap1.channels[0].channel_name, None);
        assert_eq!((snap1.pages_fetched, snap1.messages_stored), (2, 50));

        let snap2 = ctrl.update_channel(&ch, Some("#general"), |c| {
            c.complete = true;
            c.status = BackfillStatus::Complete;
        });
        assert_eq!(snap2.channels[0].channel_name.as_deref(), Some("#general"));
        assert_eq!(snap2.completed_channels, 1);

        let snap3 = ctrl.set_active_channel(Some(ch.clone()));
        assert_eq!(snap3.active_channel.as_ref(), Some(&ch));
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

    #[tokio::test(start_paused = true)]
    async fn run_channel_records_error_and_handles_cancelled_events_channel() {
        let fake = FakeBackend::default();
        fake.set_history_slack_error(ChannelId::from("C_ERR"), "not_in_channel");
        let (bf, mut rx) = backfill(&fake);
        bf.clone()
            .run_with_options(ChannelId::from("C_ERR"), Some("secret".into()), false)
            .await;
        let snap = bf.control.snapshot();
        let entry = snap
            .channels
            .iter()
            .find(|c| c.channel == ChannelId::from("C_ERR"))
            .expect("channel progress entry");
        assert_eq!(entry.status, BackfillStatus::Error);
        assert!(
            entry
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("not_in_channel")),
            "unexpected last_error: {:?}",
            entry.last_error
        );
        let mut saw_error_event = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, Event::Error { .. }) {
                saw_error_event = true;
            }
        }
        assert!(
            saw_error_event,
            "expected Event::Error for failed channel backfill"
        );

        let fake2 = FakeBackend::with_history(1..=10);
        let (bf2, rx2) = backfill(&fake2);
        drop(rx2);
        bf2.clone()
            .run_with_options(ChannelId::from("C1"), None, false)
            .await;
        assert!(
            stored_ts(&bf2.store).len() < 10,
            "cancelled backfill must abort before completing all pages"
        );
        assert_ne!(
            bf2.control.snapshot().status,
            BackfillStatus::Running,
            "cancelled backfill must not remain in Running status"
        );
    }

    #[tokio::test]
    async fn walk_history_marks_only_top_page_as_from_top_and_non_top_never_verifies_tail() {
        struct RecordingSink {
            pages: Vec<Page<Message>>,
            from_top_flags: Vec<bool>,
        }

        impl HistorySink for RecordingSink {
            async fn fetch(
                &mut self,
                _latest: Option<Ts>,
                _cursor: Option<String>,
            ) -> Result<Page<Message>, ApiError> {
                Ok(self.pages.remove(0))
            }

            async fn fetch_replies(
                &mut self,
                _thread_ts: Ts,
                _cursor: Option<String>,
            ) -> Result<Page<Message>, ApiError> {
                Ok(Page {
                    items: Vec::new(),
                    next_cursor: None,
                })
            }

            async fn store(
                &mut self,
                _items: Vec<Message>,
                _fetched_at: i64,
                _epoch: Option<u64>,
            ) -> Result<(), CoreError> {
                Ok(())
            }

            async fn store_page(
                &mut self,
                _items: Vec<Message>,
                _fetched_at: i64,
                _epoch: Option<u64>,
                from_top: bool,
            ) -> Result<(), CoreError> {
                self.from_top_flags.push(from_top);
                Ok(())
            }

            async fn store_replies(
                &mut self,
                _items: Vec<Message>,
                _fetched_at: i64,
            ) -> Result<(), CoreError> {
                Ok(())
            }

            async fn record_span(&mut self, _span: &Synced) -> Result<(), CoreError> {
                Ok(())
            }

            async fn on_page(&mut self, _page: &WalkPage<'_>) -> Result<(), CoreError> {
                Ok(())
            }

            async fn await_resume(&mut self) -> Result<(), CoreError> {
                Ok(())
            }

            async fn pace(&mut self) -> Result<(), CoreError> {
                Ok(())
            }
        }

        let mk = |n: i64| Message {
            ts: Ts::from(format!("{}.000100", 1_700_000_000 + n * 10)),
            text: format!("m-{n}"),
            ..Default::default()
        };
        let mut sink = RecordingSink {
            pages: vec![
                Page {
                    items: vec![mk(30), mk(29)],
                    next_cursor: Some("cur-1".into()),
                },
                Page {
                    items: vec![mk(28), mk(27)],
                    next_cursor: Some("cur-2".into()),
                },
                Page {
                    items: vec![mk(10), mk(9)],
                    next_cursor: None,
                },
            ],
            from_top_flags: Vec::new(),
        };
        let prior = Synced::from(HistorySpan {
            newest: mk(28).ts.clone(),
            oldest: mk(20).ts.clone(),
            complete: false,
        });
        let stats = walk_history(
            Some(prior),
            HistoryWalk {
                include_threads: false,
                max_pages: 0,
            },
            &mut sink,
        )
        .await
        .unwrap();
        assert_eq!(stats.pages_fetched, 3);
        assert_eq!(
            sink.from_top_flags,
            vec![true, false, false],
            "only the initial unanchored top page may have from_top = true"
        );

        // Verify Backfill::store_history_page with from_top = false never flips tail_verified = true.
        let fake = FakeBackend::default();
        let (bf, _rx) = backfill(&fake);
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_NONTOP");
        {
            let mut s = bf.store.lock().unwrap();
            s.upsert_history_page(&ws, &ch, &[mk(10), mk(20)], 1_700_000_500)
                .unwrap();
            s.mark_history_tails_unverified(&ws).unwrap();
        }
        let epoch = Some(bf.conn_epoch.load(Ordering::SeqCst));
        bf.store_history_page(&ch, vec![mk(5), mk(20)], 1_700_000_600, epoch, false)
            .await
            .unwrap();
        let st = bf
            .store
            .lock()
            .unwrap()
            .history_floor_state(&ws, &ch)
            .unwrap()
            .expect("floor state");
        assert_eq!(st.floor, mk(5).ts);
        assert_eq!(st.tail, mk(20).ts);
        assert!(
            !st.tail_verified,
            "non-top backfill page must not mark tail verified"
        );

        bf.store_history_page(&ch, vec![mk(18), mk(20)], 1_700_000_700, epoch, true)
            .await
            .unwrap();
        assert!(
            bf.store
                .lock()
                .unwrap()
                .history_floor_state(&ws, &ch)
                .unwrap()
                .expect("verified state")
                .tail_verified,
            "top backfill page in matching epoch should verify tail"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn wait_if_paused_keeps_atomic_and_progress_paused_state_consistent_across_rapid_transitions()
     {
        let control = Arc::new(BackfillControl::new(TeamId::from("T1")));
        let ch = ChannelId::from("C_PAUSE_RACE");
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let events = Emitter(tx);
        control.begin_channel(&ch, Some("race"));

        // Deterministic check: wait_if_paused emits Paused while parked and Running on resume,
        // matching atomic state at each step.
        {
            control.pause();
            let c_wait = Arc::clone(&control);
            let e_wait = events.clone();
            let ch_wait = ch.clone();
            let waiter = tokio::spawn(async move {
                c_wait.wait_if_paused(&e_wait, Some(&ch_wait), true).await;
            });
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.next())
                .await
                .expect("paused event")
                .expect("stream open");
            match ev {
                Event::BackfillProgress(p) => {
                    assert!(p.paused);
                    assert_eq!(p.status, BackfillStatus::Paused);
                }
                other => panic!("expected BackfillProgress(Paused), got {other:?}"),
            }
            control.resume();
            tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
                .await
                .expect("waiter resumed")
                .expect("waiter join");
            let ev = tokio::time::timeout(std::time::Duration::from_secs(2), rx.next())
                .await
                .expect("resumed event")
                .expect("stream open");
            match ev {
                Event::BackfillProgress(p) => {
                    assert!(!p.paused);
                    assert_eq!(p.status, BackfillStatus::Running);
                }
                other => panic!("expected BackfillProgress(Running), got {other:?}"),
            }
        }

        for _ in 0..150 {
            control.pause();
            let c_wait = Arc::clone(&control);
            let e_wait = events.clone();
            let ch_wait = ch.clone();
            let waiter = tokio::spawn(async move {
                c_wait.wait_if_paused(&e_wait, Some(&ch_wait), true).await;
            });

            // Rapidly flip resume -> pause to trigger post-wait / pre-wait lock races.
            let c_flip = Arc::clone(&control);
            let flipper = tokio::spawn(async move {
                c_flip.resume();
                c_flip.pause();
            });
            flipper.await.expect("flipper task");

            // While paused, atomic state and snapshot must agree.
            assert_eq!(
                control.is_paused(),
                control.snapshot().paused,
                "atomic paused flag and snapshot.paused must agree while paused"
            );
            assert!(control.is_paused());

            // Final resume releases the waiter cleanly.
            control.resume();
            tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
                .await
                .expect("waiter must resume without deadlock")
                .expect("waiter join");

            let snap = control.snapshot();
            assert_eq!(control.is_paused(), snap.paused);
            assert!(!snap.paused);
            assert_eq!(snap.status, BackfillStatus::Running);
        }

        // Every emitted BackfillProgress snapshot must be internally consistent with its paused flag.
        while let Ok(ev) = rx.try_recv() {
            if let Event::BackfillProgress(p) = ev {
                if p.paused {
                    assert_ne!(
                        p.status,
                        BackfillStatus::Running,
                        "paused snapshot must not report Running status"
                    );
                } else {
                    assert_ne!(
                        p.status,
                        BackfillStatus::Paused,
                        "unpaused snapshot must not report Paused status"
                    );
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn walk_history_deleted_messages_keep_empty_span_clean_and_tail_verified() {
        let ch = ChannelId::from("C_DEL");
        let prior = Synced::from(HistorySpan {
            newest: Ts::from("20.0"),
            oldest: Ts::from("10.0"),
            complete: true,
        });

        // (a) All messages deleted on Slack: `(newest, oldest)` must be `(None, None)` and
        //     `complete()` must stay true for both history-only and thread walks.
        for include_threads in [false, true] {
            let fake_empty = FakeBackend::default();
            let (bf, _rx) = backfill(&fake_empty);
            bf.synced
                .lock()
                .expect("synced lock")
                .insert(ch.clone(), prior.clone());
            let mut sink = BackfillSink {
                backfill: &bf,
                channel: &ch,
                channel_name: None,
                explicit: false,
                fetched_newest: None,
            };
            let stats = walk_history(
                Some(prior.clone()),
                HistoryWalk {
                    include_threads,
                    max_pages: 0,
                },
                &mut sink,
            )
            .await
            .expect("empty walk");
            let span = stats.span.expect("empty span");
            assert!(span.complete(), "include_threads={include_threads}");
            assert_eq!(
                (span.newest(), span.oldest()),
                (None, None),
                "emptied channel must not widen HistorySpan::empty() (include_threads={include_threads})"
            );
            let stored_span = bf.synced.lock().expect("synced lock")[&ch].clone();
            assert_eq!(
                (stored_span.newest(), stored_span.oldest()),
                (None, None),
                "recorded synced span must report (None, None) for emptied channel"
            );
        }

        // (b) Only the newest message (20.0) deleted on Slack (10.0..=19.0 remain): walking with
        //     `include_threads: true` triggers `record_span` -> `extend_history_floor_with_span`,
        //     which must use the actual fetched top `19.0` (not deleted ceiling `20.0`) so
        //     `tail_verified` stays `true` with `tail == 19.0`.
        let fake_partial = FakeBackend::with_history(10..=19);
        let (bf, _rx) = backfill(&fake_partial);
        bf.synced
            .lock()
            .expect("synced lock")
            .insert(ch.clone(), prior.clone());
        let mut sink = BackfillSink {
            backfill: &bf,
            channel: &ch,
            channel_name: None,
            explicit: false,
            fetched_newest: None,
        };
        let stats = walk_history(
            Some(prior),
            HistoryWalk {
                include_threads: true,
                max_pages: 0,
            },
            &mut sink,
        )
        .await
        .expect("partial deletion walk");
        assert!(stats.reached_end);
        let floor = bf
            .store
            .lock()
            .expect("store lock")
            .history_floor_state(&bf.workspace, &ch)
            .expect("read floor state")
            .expect("floor state present");
        assert_eq!(floor.floor, Ts::from("10.0"));
        assert_eq!(floor.tail, Ts::from("19.0"));
        assert!(
            floor.tail_verified,
            "deleting newest message 20.0 must not unverify tail_verified"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wait_out_rate_limits_floors_zero_retry_after_and_honors_longer_waits() {
        // Retry-After: 0 must be floored to RETRY_BACKOFF_MIN so callers never tight-loop.
        let started = tokio::time::Instant::now();
        let mut attempts = 0u32;
        let out = wait_out_rate_limits(|| {
            attempts += 1;
            let n = attempts;
            async move {
                if n <= 2 {
                    Err(ApiError::RateLimited {
                        retry_after: Duration::ZERO,
                    })
                } else {
                    Ok("recovered")
                }
            }
        })
        .await
        .expect("should recover after floored waits");
        assert_eq!(out, "recovered");
        assert_eq!(attempts, 3);
        assert_eq!(started.elapsed(), RETRY_BACKOFF_MIN * 2);

        // Longer Retry-After durations remain intact without truncation.
        let started_long = tokio::time::Instant::now();
        let mut long_attempts = 0u32;
        let out_long = wait_out_rate_limits(|| {
            long_attempts += 1;
            let n = long_attempts;
            async move {
                if n == 1 {
                    Err(ApiError::RateLimited {
                        retry_after: Duration::from_secs(7),
                    })
                } else {
                    Ok(7u32)
                }
            }
        })
        .await
        .expect("should recover after 7s wait");
        assert_eq!(out_long, 7);
        assert_eq!(started_long.elapsed(), Duration::from_secs(7));
    }
}
