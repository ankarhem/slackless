//! The reply sweep. Replies to threads the archive already walked reach the store only live, so
//! those posted while nothing was listening are found through Slack's search and their threads
//! walked again. The app runs it after its thread backfill, the CLI after `backfill --threads`,
//! each through its own [`ReplySweepSink`].

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use crate::api::{ApiError, Page, RemoteMessageHit, RemoteMessagePage};
use crate::client::CoreError;
use crate::store::Store;
use crate::types::time::civil_from_days;
use crate::types::{ChannelId, Message, TeamId, Ts};

use super::{Synced, refused_for_good};

/// Slackless's first build (2026-11-19T00:00Z). No stored thread coverage predates it, so
/// threads nothing has vouched for yet are swept from here.
pub const SWEEP_EPOCH_SECS: i64 = 1_795_046_400;
/// Pause between sweep searches outside the app: 40% of `search.modules.messages`' Tier 3, as
/// the app's archive walk paces itself.
pub const SEARCH_DELAY: Duration = Duration::from_secs(3);
/// How long Slack search may take to index a reply: a sweep also covers this much of the time
/// before the instant it reaches back to.
const SEARCH_INDEX_LAG_SECS: i64 = 6 * 60 * 60;
/// Slack answers at most this many pages of one search.
pub(super) const SEARCH_PAGE_CAP: usize = 100;
pub(super) const DAY_SECS: i64 = 24 * 60 * 60;

/// What a reply sweep needs from whoever runs it: Slack's search, the store, and thread walks,
/// each paced and guarded the way that caller works.
pub trait ReplySweepSink {
    /// Page `page` of the `search.modules.messages` search `query`, newest first, within the
    /// conversations the user is in, after pacing and waiting out rate limits.
    fn search(
        &mut self,
        query: String,
        page: usize,
    ) -> impl Future<Output = Result<RemoteMessagePage, CoreError>> + Send;
    /// Runs `read` against the store.
    fn read<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(&Store) -> crate::store::Result<T> + Send + 'static,
    ) -> impl Future<Output = Result<T, CoreError>> + Send;
    /// Walks thread `thread_ts` of `channel` into the store; the messages it stored.
    fn walk_thread(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
    ) -> impl Future<Output = Result<u64, CoreError>> + Send;
    /// The `conversations.history` page of `channel` at `cursor` (newest first), after pacing
    /// and waiting out rate limits; nothing is stored.
    fn history(
        &mut self,
        channel: &ChannelId,
        cursor: Option<String>,
    ) -> impl Future<Output = Result<Page<Message>, CoreError>> + Send;
}

/// The conversations a sweep covers, each with the instant (unix seconds) its search must reach
/// back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepPlan {
    pub targets: HashMap<ChannelId, i64>,
}

impl SweepPlan {
    /// The sweep over `targets` that `synced` calls for at `now` (unix seconds): each one with
    /// walked threads, reaching back to where its [`Synced::swept`] vouches (never past `now`),
    /// or to [`SWEEP_EPOCH_SECS`] when nothing does yet. `None` when no target has walked
    /// threads: a later walk fetches all their replies.
    pub fn new(
        synced: &HashMap<ChannelId, Synced>,
        targets: impl IntoIterator<Item = ChannelId>,
        now: i64,
    ) -> Option<Self> {
        let targets: HashMap<ChannelId, i64> = targets
            .into_iter()
            .filter_map(|id| {
                let s = synced.get(&id).filter(|s| !s.threads.is_empty())?;
                let since = s.swept.unwrap_or(SWEEP_EPOCH_SECS).min(now);
                Some((id, since))
            })
            .collect();
        (!targets.is_empty()).then_some(Self { targets })
    }

    /// Where the search shared by every target starts: the median reach, so a few conversations
    /// far behind the rest are searched alone rather than widening everyone's window.
    fn shared_since(&self) -> i64 {
        let mut reaches: Vec<i64> = self.targets.values().copied().collect();
        reaches.sort_unstable();
        reaches[(reaches.len() - 1) / 2]
    }
}

/// Totals of one [`sweep_replies`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct SweepStats {
    /// The furthest back (unix seconds) it swept a conversation whole; `None` when it swept none
    /// whole.
    pub since: Option<i64>,
    /// Threads walked because they held a reply the store lacked.
    pub threads: u64,
    /// Messages those walks stored.
    pub replies: u64,
}

/// What one [`sweep_replies`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swept {
    pub stats: SweepStats,
    /// The targets whose whole window was searched (or, for one search can't name or page
    /// through, whose every thread active in it was noted): only these may be marked swept.
    pub covered: HashSet<ChannelId>,
}

impl Swept {
    /// Records in `synced` that every reply posted before `started` (unix seconds, read before
    /// the sweep's first search) to a covered conversation's threads is stored.
    pub fn mark(&self, synced: &mut HashMap<ChannelId, Synced>, started: i64) {
        for id in &self.covered {
            if let Some(s) = synced.get_mut(id) {
                s.swept = s.swept.max(Some(started));
            }
        }
    }
}

/// Walks the threads of `plan.targets` holding a reply, posted since each one's reach, that the
/// store lacks. A thread Slack answers an error for (deleted since, or out of reach) is skipped;
/// any other failure stops the sweep, which its caller then leaves unrecorded.
pub async fn sweep_replies<S: ReplySweepSink>(
    sink: &mut S,
    workspace: &TeamId,
    plan: &SweepPlan,
) -> Result<Swept, CoreError> {
    let (missing, covered) = threads_missing_replies(sink, workspace, plan).await?;
    let mut stats = SweepStats {
        since: covered
            .iter()
            .filter_map(|id| plan.targets.get(id))
            .copied()
            .min(),
        ..SweepStats::default()
    };
    for (channel, thread_ts) in missing {
        match sink.walk_thread(&channel, &thread_ts).await {
            Ok(replies) => {
                stats.threads += 1;
                stats.replies += replies;
            }
            Err(e) if refused_for_good(&e) => {
                tracing::warn!(%channel, %thread_ts, %e, "reply sweep skipped a thread");
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Swept { stats, covered })
}

/// One sweep's searches and what they found so far.
struct Sweep<'a> {
    workspace: &'a TeamId,
    targets: &'a HashMap<ChannelId, i64>,
    /// Threads holding a reply the store lacks, in the order found, each once.
    missing: Vec<(ChannelId, Ts)>,
    noted: HashMap<ChannelId, HashSet<Ts>>,
}

impl Sweep<'_> {
    fn note(&mut self, channel: ChannelId, thread: Ts) {
        if self
            .noted
            .entry(channel.clone())
            .or_default()
            .insert(thread.clone())
        {
            self.missing.push((channel, thread));
        }
    }
}

/// One `is:thread` search: within `scope` (every conversation when `None`), reaching back to
/// `until` and, when `before` is set, up to that day.
struct Search<'a> {
    scope: Option<&'a str>,
    until: i64,
    before: Option<String>,
}

/// How one search ended.
enum Searched {
    /// Its hits reached `until`, or ran out.
    Done,
    /// Slack's page cap cut it off: the newest and oldest hits it reached (unix seconds).
    Capped { newest: i64, oldest: i64 },
}

/// The threads of `plan.targets` with a reply since their reach that the store lacks, and the
/// targets whose whole window was searched. One conversation is searched on its own; several
/// share one search from the median reach, those reaching further back searching the rest of
/// their window alone, and every one alone when Slack's page cap leaves days the shared search
/// can't narrow to. One search can't name, or can't page through even alone, has its history
/// walked instead.
pub(super) async fn threads_missing_replies<S: ReplySweepSink>(
    sink: &mut S,
    workspace: &TeamId,
    plan: &SweepPlan,
) -> Result<(Vec<(ChannelId, Ts)>, HashSet<ChannelId>), CoreError> {
    let mut sweep = Sweep {
        workspace,
        targets: &plan.targets,
        missing: Vec::new(),
        noted: HashMap::new(),
    };
    let mut covered = HashSet::new();
    // (conversation, reach, the instant a shared search already covers it from)
    let mut alone: Vec<(ChannelId, i64, Option<i64>)> = Vec::new();
    if plan.targets.len() > 1 {
        let shared = plan.shared_since();
        let search = Search {
            scope: None,
            until: shared - SEARCH_INDEX_LAG_SECS,
            before: None,
        };
        let paged_through = search_threads(sink, &mut sweep, search).await?;
        for (id, &since) in &plan.targets {
            match (paged_through, since >= shared) {
                (true, true) => {
                    covered.insert(id.clone());
                }
                (true, false) => alone.push((id.clone(), since, Some(shared))),
                (false, _) => alone.push((id.clone(), since, None)),
            }
        }
    } else {
        alone.extend(
            plan.targets
                .iter()
                .map(|(id, &since)| (id.clone(), since, None)),
        );
    }
    alone.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    if alone.is_empty() {
        return Ok((sweep.missing, covered));
    }
    let ws = workspace.clone();
    let ids: Vec<ChannelId> = alone.iter().map(|(id, ..)| id.clone()).collect();
    let scopes = sink
        .read(move |s| {
            ids.into_iter()
                .map(|id| Ok(search_scope(&id, s.conversation(&ws, &id)?.as_ref())))
                .collect::<crate::store::Result<Vec<_>>>()
        })
        .await?;
    for ((id, since, shared), scope) in alone.into_iter().zip(scopes) {
        // Search and history alike reach back by the index lag: a reply the last sweep's search
        // couldn't see yet is found here.
        let until = since - SEARCH_INDEX_LAG_SECS;
        if let Some(scope) = &scope {
            let search = Search {
                scope: Some(scope),
                until,
                before: shared.map(|at| search_before_day(at).0),
            };
            if search_threads(sink, &mut sweep, search).await? {
                covered.insert(id);
                continue;
            }
        }
        // Search can't name it (a DM whose peer the store doesn't know) or page through it even
        // alone: walk every thread active in its window instead, and count it only once that
        // pass is through.
        match reconcile_threads(sink, &mut sweep, &id, until).await {
            Ok(()) => {
                covered.insert(id);
            }
            Err(e @ (CoreError::Api(ApiError::AuthExpired(_)) | CoreError::Cancelled)) => {
                return Err(e);
            }
            Err(e) => tracing::warn!(channel = %id, %e, "reply sweep left a conversation unswept"),
        }
    }
    Ok((sweep.missing, covered))
}

/// How a search names `channel` (`in:<#C…>`, a DM by its peer `in:<@U…>`), or `None` for a DM
/// whose peer the store doesn't know: search can't name it, so its history is walked instead.
fn search_scope(
    channel: &ChannelId,
    conversation: Option<&crate::types::Conversation>,
) -> Option<String> {
    match conversation {
        Some(dm) if dm.is_im => dm.user.as_ref().map(|peer| format!("in:<@{peer}>")),
        Some(_) => Some(format!("in:<#{channel}>")),
        // Unknown to the store: only a DM id can't be named without its peer.
        None => (!channel.as_str().starts_with('D')).then(|| format!("in:<#{channel}>")),
    }
}

/// Runs `search` newest first back to its `until`, narrowing by day while Slack's page cap cuts
/// it short. False when a few days hold more than Slack pages through.
async fn search_threads<S: ReplySweepSink>(
    sink: &mut S,
    sweep: &mut Sweep<'_>,
    search: Search<'_>,
) -> Result<bool, CoreError> {
    let after = search_after_day(search.until);
    let mut before = search.before;
    loop {
        let mut query = match search.scope {
            Some(scope) => format!("is:thread {scope} after:{after}"),
            None => format!("is:thread after:{after}"),
        };
        if let Some(day) = &before {
            query.push_str(" before:");
            query.push_str(day);
        }
        let Searched::Capped { newest, oldest } =
            search_pages(sink, sweep, &query, search.until).await?
        else {
            return Ok(true);
        };
        // Narrow to end on the oldest hit's day. A window sure to reach past every hit this
        // search saw would only repeat it; one ending no earlier than the last never finishes.
        let (below, ends_from) = search_before_day(oldest);
        if newest < ends_from || before.as_ref().is_some_and(|day| below >= *day) {
            let before = before.as_deref().unwrap_or("now");
            match search.scope {
                Some(scope) => tracing::warn!(
                    scope,
                    %after,
                    before,
                    "reply sweep can't page through a conversation's search window: paging its \
                     whole history for the threads active since"
                ),
                // Each conversation is searched next: nothing is lost yet.
                None => tracing::debug!(%after, before, "reply sweep shared search too dense"),
            }
            return Ok(false);
        }
        before = Some(below);
    }
}

/// Pages one search newest first, noting the threads with a reply the store lacks, until its
/// hits reach `until` (unix seconds) or run out, or Slack's page cap cuts it off.
async fn search_pages<S: ReplySweepSink>(
    sink: &mut S,
    sweep: &mut Sweep<'_>,
    query: &str,
    until: i64,
) -> Result<Searched, CoreError> {
    let mut fetched = 0usize;
    let mut observed: Option<(i64, i64)> = None;
    let mut page = 1;
    loop {
        let hits = sink.search(query.to_owned(), page).await?;
        fetched += hits.hits.len();
        // Slack may count no more pages than it pages through: at the cap, the total tells.
        let more = page < hits.page_count || (page >= SEARCH_PAGE_CAP && fetched < hits.total);
        let stamps = || hits.hits.iter().filter_map(|hit| hit.message.ts.secs());
        let page_newest = stamps().max();
        let page_oldest = stamps().min();
        if let (Some(pn), Some(po)) = (page_newest, page_oldest) {
            observed = Some(match observed {
                Some((n, o)) => (n.max(pn), o.min(po)),
                None => (pn, po),
            });
        }
        note_missing(sink, sweep, hits.hits).await?;
        if !more || page_oldest.is_some_and(|o| o < until) {
            return Ok(Searched::Done);
        }
        if page >= SEARCH_PAGE_CAP {
            return Ok(match observed {
                Some((newest, oldest)) => Searched::Capped { newest, oldest },
                None => Searched::Done,
            });
        }
        page += 1;
    }
}

/// Notes the threads of `hits` (in the sweep's targets, not noted yet) that hold a reply the
/// store lacks; live updates stored most of them.
async fn note_missing<S: ReplySweepSink>(
    sink: &mut S,
    sweep: &mut Sweep<'_>,
    hits: Vec<RemoteMessageHit>,
) -> Result<(), CoreError> {
    let candidates: Vec<(ChannelId, Ts, Ts)> = hits
        .into_iter()
        .filter(|hit| sweep.targets.contains_key(&hit.channel))
        .map(|hit| (hit_thread(&hit.message), hit))
        .filter(|(thread, hit)| {
            !sweep
                .noted
                .get(&hit.channel)
                .is_some_and(|noted| noted.contains(thread))
        })
        .map(|(thread, hit)| (hit.channel, thread, hit.message.ts))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let ws = sweep.workspace.clone();
    let missing = sink
        .read(move |s| {
            let mut missing = Vec::new();
            for (channel, thread, reply) in candidates {
                if !s.has_message(&ws, &channel, &reply)? {
                    missing.push((channel, thread));
                }
            }
            Ok(missing)
        })
        .await?;
    for (channel, thread) in missing {
        sweep.note(channel, thread);
    }
    Ok(())
}

/// Notes, without search, every thread of `channel` with a reply since `until` (unix seconds):
/// pages its whole history and keeps each parent whose latest reply is that recent, or unknown.
/// For a conversation too busy for Slack's search to page through. The stored parent can't
/// stand in for its replies: history pages and live updates refresh it without them.
async fn reconcile_threads<S: ReplySweepSink>(
    sink: &mut S,
    sweep: &mut Sweep<'_>,
    channel: &ChannelId,
    until: i64,
) -> Result<(), CoreError> {
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();
    loop {
        let page = sink.history(channel, cursor).await?;
        for parent in page.items {
            let active = parent
                .latest_reply
                .as_ref()
                .and_then(Ts::secs)
                .is_none_or(|latest| latest >= until);
            if parent.reply_count.unwrap_or(0) > 0 && active {
                sweep.note(channel.clone(), parent.ts);
            }
        }
        cursor = match page.next_cursor {
            None => return Ok(()),
            // Paging on would loop, and stopping must not pass for having seen every thread.
            Some(next) if !seen_cursors.insert(next.clone()) => {
                return Err(ApiError::Slack("repeated_cursor".to_owned()).into());
            }
            next => next,
        };
    }
}

/// The UTC day `secs` (unix seconds) falls on, as Slack's search dates write it.
pub fn utc_day(secs: i64) -> String {
    let (year, month, day) = civil_from_days(secs.div_euclid(DAY_SECS));
    format!("{year:04}-{month:02}-{day:02}")
}

// Slack reads search dates in the user's time zone (UTC-12 to UTC+14) and leaves the named day
// out: two days' margin keeps the instant asked for inside, wherever the user is.

/// The `after:` day of a search for everything since `secs` (unix seconds).
fn search_after_day(secs: i64) -> String {
    utc_day(secs - 2 * DAY_SECS)
}

/// The `before:` day of a search for everything up to `secs` (unix seconds), that instant
/// included, and the earliest instant that search may end (for a user at UTC+14).
pub(super) fn search_before_day(secs: i64) -> (String, i64) {
    let day = secs + 2 * DAY_SECS;
    (
        utc_day(day),
        day.div_euclid(DAY_SECS) * DAY_SECS - 14 * 60 * 60,
    )
}

/// The thread a search hit belongs to: its `thread_ts`, the one its permalink names, or itself.
fn hit_thread(message: &Message) -> Ts {
    message
        .thread_ts
        .clone()
        .or_else(|| {
            let permalink = message.permalink.as_deref()?;
            permalink
                .split(['?', '&', '#'])
                .find_map(|pair| pair.strip_prefix("thread_ts="))
                .filter(|ts| !ts.is_empty())
                .map(Ts::from)
        })
        .unwrap_or_else(|| message.ts.clone())
}

#[cfg(test)]
mod tests {
    use super::super::{Coverage, HistorySpan};
    use super::*;

    /// Slack reads search dates in the user's time zone and leaves the named day out: for any
    /// zone from UTC-12 to UTC+14, `after:` must start no later, and `before:` end no earlier,
    /// than the instant asked for.
    #[test]
    fn search_days_keep_the_instant_inside_in_every_time_zone() {
        let day_start = |day: &str| {
            let mut parts = day.split('-').map(|p| p.parse::<i64>().unwrap());
            let (y, m, d) = (
                parts.next().unwrap(),
                parts.next().unwrap(),
                parts.next().unwrap(),
            );
            crate::types::time::days_from_civil(y, m as u32, d as u32) * DAY_SECS
        };
        let midnight = 1_765_670_400; // 2025-12-14T00:00Z
        for instant in [midnight + 30 * 60, midnight + 23 * 3600 + 30 * 60] {
            for zone_hours in [-12i64, -8, 0, 2, 9, 14] {
                let zone = zone_hours * 3600;
                // `after:D` keeps local day D+1 on; `before:D` ends where local day D begins.
                let after_from = day_start(&search_after_day(instant)) + DAY_SECS - zone;
                let (before_day, ends_from) = search_before_day(instant);
                let before_until = day_start(&before_day) - zone;
                assert!(after_from <= instant, "after: {instant} UTC{zone_hours:+}");
                assert!(
                    before_until > instant,
                    "before: {instant} UTC{zone_hours:+}"
                );
                assert!(
                    ends_from <= before_until,
                    "earliest end: {instant} UTC{zone_hours:+}"
                );
            }
        }
    }

    /// A sweep reaches back to each conversation's last sweep, never past now; threads nothing
    /// has vouched for (walked by a build without the sweep) to the epoch; conversations with no
    /// walked threads are left to the walk that fetches all their replies.
    #[test]
    fn sweep_plan_reaches_back_to_each_last_sweep_or_the_epoch() {
        let walked = Coverage(vec![HistorySpan {
            newest: Ts::from("20.0"),
            oldest: Ts::from("1.0"),
            complete: true,
        }]);
        let synced = |threads: bool, swept: Option<i64>| Synced {
            history: walked.clone(),
            threads: if threads {
                walked.clone()
            } else {
                Coverage::default()
            },
            swept,
        };
        const NOW: i64 = 1_900_000_000;
        let map = HashMap::from([
            (ChannelId::from("SWEPT"), synced(true, Some(1_800_000_000))),
            (ChannelId::from("LEGACY"), synced(true, None)),
            (ChannelId::from("FUTURE"), synced(true, Some(2_000_000_000))),
            (ChannelId::from("HISTORY"), synced(false, None)),
        ]);
        type Case = (&'static [&'static str], &'static [(&'static str, i64)]);
        // (targets, expected reach per covered target; none expected means no sweep)
        let cases: [Case; 4] = [
            (&["SWEPT"], &[("SWEPT", 1_800_000_000)]),
            (
                &["SWEPT", "LEGACY", "FUTURE"],
                &[
                    ("SWEPT", 1_800_000_000),
                    ("LEGACY", SWEEP_EPOCH_SECS),
                    ("FUTURE", NOW),
                ],
            ),
            (&["SWEPT", "HISTORY"], &[("SWEPT", 1_800_000_000)]),
            (&["HISTORY", "UNKNOWN"], &[]),
        ];
        for (targets, reaches) in cases {
            let plan = SweepPlan::new(&map, targets.iter().copied().map(ChannelId::from), NOW);
            let expected = (!reaches.is_empty()).then(|| SweepPlan {
                targets: reaches
                    .iter()
                    .map(|&(id, since)| (ChannelId::from(id), since))
                    .collect(),
            });
            assert_eq!(plan, expected, "{targets:?}");
        }
    }

    #[tokio::test]
    async fn empty_intermediate_search_page_continues_to_later_pages() {
        struct MockSweepSink {
            store: Store,
            pages: Vec<Vec<RemoteMessageHit>>,
            page_count: usize,
            total: usize,
            requested_pages: Vec<usize>,
        }

        impl ReplySweepSink for MockSweepSink {
            async fn search(
                &mut self,
                _query: String,
                page: usize,
            ) -> Result<RemoteMessagePage, CoreError> {
                self.requested_pages.push(page);
                let hits = self.pages.get(page - 1).cloned().unwrap_or_default();
                Ok(RemoteMessagePage {
                    hits,
                    total: self.total,
                    page,
                    page_count: self.page_count,
                })
            }

            async fn read<T: Send + 'static>(
                &mut self,
                read: impl FnOnce(&Store) -> crate::store::Result<T> + Send + 'static,
            ) -> Result<T, CoreError> {
                read(&self.store).map_err(CoreError::Store)
            }

            async fn walk_thread(
                &mut self,
                _channel: &ChannelId,
                _thread_ts: &Ts,
            ) -> Result<u64, CoreError> {
                Ok(0)
            }

            async fn history(
                &mut self,
                _channel: &ChannelId,
                _cursor: Option<String>,
            ) -> Result<Page<Message>, CoreError> {
                Ok(Page {
                    items: Vec::new(),
                    next_cursor: None,
                })
            }
        }

        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C1");
        let since = 1_800_000_000_i64;
        let page1_ts = Ts::from("1800000300.000100");
        let page3_root = Ts::from("1800000100.000100");
        let page3_reply = Ts::from("1800000200.000100");

        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_message(
                &ws,
                &ch,
                &Message {
                    ts: page1_ts.clone(),
                    thread_ts: Some(Ts::from("1800000050.000100")),
                    ..Default::default()
                },
            )
            .expect("seed page1 hit");

        let mut sink = MockSweepSink {
            store,
            pages: vec![
                // Page 1: non-empty hit already in store, newer than `until`.
                vec![RemoteMessageHit {
                    channel: ch.clone(),
                    channel_name: None,
                    message: Message {
                        ts: page1_ts,
                        thread_ts: Some(Ts::from("1800000050.000100")),
                        ..Default::default()
                    },
                }],
                // Page 2: empty intermediate page while `page_count = 3`.
                Vec::new(),
                // Page 3: missing reply that must still be discovered and noted.
                vec![RemoteMessageHit {
                    channel: ch.clone(),
                    channel_name: None,
                    message: Message {
                        ts: page3_reply,
                        thread_ts: Some(page3_root.clone()),
                        ..Default::default()
                    },
                }],
            ],
            page_count: 3,
            total: 2,
            requested_pages: Vec::new(),
        };
        let plan = SweepPlan {
            targets: HashMap::from([(ch.clone(), since)]),
        };

        let (missing, covered) = threads_missing_replies(&mut sink, &ws, &plan)
            .await
            .expect("sweep succeeds");
        assert_eq!(
            sink.requested_pages,
            vec![1, 2, 3],
            "empty intermediate page 2 must not stop paging before page 3"
        );
        assert_eq!(
            missing,
            vec![(ch.clone(), page3_root)],
            "missing reply on page 3 must have its thread noted"
        );
        assert!(covered.contains(&ch));
    }
}
