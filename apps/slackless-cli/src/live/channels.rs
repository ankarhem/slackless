//! `unread` and `backfill` live channel commands.

use std::collections::HashMap;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result};
use slackless_core::api::{
    ApiError, ClientCounts, ConversationCounts, HistoryOpts, ListOpts, Page, RemoteMessagePage,
    SearchSort, SlackApi,
};
use slackless_core::backfill::{
    HistorySink, HistoryWalk, PAGE_DELAY, ReplySweepSink, SEARCH_DELAY, SweepPlan, SweepStats,
    WalkPage, sweep_replies, utc_day, wait_out_rate_limits, walk_history, walk_thread,
};
use slackless_core::store::{self, Store};
use slackless_core::types::time::now_epoch_secs;
use slackless_core::types::{ChannelId, Message, TeamId, Ts};
use slackless_core::{CoreError, NotifyLevel, Synced, read_synced_spans, write_synced_spans};

use crate::Ctx;
use crate::archive::Archive;
use crate::output;

use super::session::{
    LiveSession, api_fail, api_for, classify_api_error, display_channel, resolve_channel_with,
};
use crate::commands::CmdError;
use crate::fail;

pub(crate) struct UnreadSummary {
    pub items: Vec<serde_json::Value>,
    pub human: String,
    pub total_mentions: u32,
    pub threads_unread: bool,
}

/// Filter and format `client.counts` unread entries, suppressing muted conversations with 0 mentions.
pub(crate) fn summarize_unread<F>(
    counts: &ClientCounts,
    notify_levels: &HashMap<ChannelId, NotifyLevel>,
    label_for: F,
) -> UnreadSummary
where
    F: Fn(&ChannelId) -> String,
{
    let mut items = Vec::new();
    let mut lines = String::new();
    let mut total_mentions: u32 = 0;

    let groups: [(&str, &[ConversationCounts]); 3] = [
        ("dm", &counts.ims),
        ("mpim", &counts.mpims),
        ("channel", &counts.channels),
    ];
    for (kind, list) in groups {
        for c in list.iter().filter(|c| c.is_unread()) {
            let mentions = c.effective_mentions();
            if notify_levels.get(&c.id) == Some(&NotifyLevel::Muted) && mentions == 0 {
                continue;
            }
            total_mentions = total_mentions.saturating_add(mentions);
            let label = label_for(&c.id);
            lines.push_str(&format!(
                "{kind}\t{}\t{label}\tmentions={mentions}\n",
                c.id.as_str()
            ));
            items.push(serde_json::json!({
                "id": c.id.as_str(),
                "label": label,
                "kind": kind,
                "mentions": mentions,
                "has_unreads": c.has_unreads,
                "latest": c.latest.as_ref().map(|t| t.as_str()),
            }));
        }
    }
    let threads_unread = counts.threads.has_unreads || counts.threads.mention_count > 0;
    if items.is_empty() && !threads_unread {
        lines.push_str("all caught up\n");
    } else if threads_unread {
        lines.push_str(&format!(
            "threads\t-\tThreads\tmentions={}\n",
            counts.threads.mention_count
        ));
    }
    UnreadSummary {
        items,
        human: lines,
        total_mentions,
        threads_unread,
    }
}

pub(crate) fn format_unread_json(
    workspace: &TeamId,
    summary: &UnreadSummary,
    threads_mentions: u32,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "workspace": workspace.as_str(),
        "unread_conversations": summary.items.len(),
        "total_mentions": summary.total_mentions,
        "threads_unread": summary.threads_unread,
        "threads_mentions": threads_mentions,
        "items": summary.items,
    })
}

/// Batch-loads conversation labels for `workspace`: `#channel` for named conversations plus
/// `@<display>` for 1:1 DMs whose peer user is known in the local archive.
pub(crate) fn conversation_labels(
    archive: &Archive,
    workspace: &TeamId,
) -> HashMap<String, String> {
    let mut labels = archive.channel_names(workspace).unwrap_or_default();
    let Ok(dms) = archive.dms(workspace) else {
        return labels;
    };
    let needs_users = dms
        .iter()
        .any(|dm| !labels.contains_key(dm.id.as_str()) && dm.user.is_some());
    if !needs_users {
        return labels;
    }
    let user_names = archive.user_display_map(workspace).unwrap_or_default();
    for dm in dms {
        if labels.contains_key(dm.id.as_str()) {
            continue;
        }
        if let Some(peer) = dm.user.as_ref()
            && let Some(name) = user_names.get(peer)
            && !name.is_empty()
        {
            labels.insert(dm.id.as_str().to_owned(), format!("@{name}"));
        }
    }
    labels
}

/// `unread`: live unread channels, DMs, mentions, and threads (`client.counts`).
pub async fn run_unread(ctx: &Ctx, flag: Option<&str>) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let counts = match session.api.client_counts().await {
        Ok(c) => c,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let archive = Archive::open(&session.workspace).ok().flatten();
    let notify_levels = archive
        .as_ref()
        .and_then(|a| a.notify_levels(&session.workspace).ok())
        .unwrap_or_default();
    // Batch-load all conversation labels (channels + 1:1 DMs) instead of N+1 `resolve_channel` calls.
    let channel_names = archive
        .as_ref()
        .map(|a| conversation_labels(a, &session.workspace))
        .unwrap_or_default();
    let label_for = |id: &ChannelId| -> String {
        channel_names
            .get(id.as_str())
            .cloned()
            .unwrap_or_else(|| id.to_string())
    };
    let summary = summarize_unread(&counts, &notify_levels, label_for);
    let json = format_unread_json(&session.workspace, &summary, counts.threads.mention_count);
    output::emit(ctx.json, &json, &summary.human);
    Ok(ExitCode::SUCCESS)
}

/// Returns the next pagination cursor if non-empty and strictly different from `current`
/// (stuck-cursor guard matching `slackless_core::backfill`).
pub(crate) fn next_backfill_cursor(current: Option<&str>, next: Option<String>) -> Option<String> {
    next.filter(|c| !c.is_empty() && current != Some(c.as_str()))
}

/// One channel's outcome of a `backfill` run.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct BackfillChannelSummary {
    pub channel: String,
    pub label: String,
    pub pages: u64,
    pub messages: u64,
    pub threads: u64,
    pub replies: u64,
    /// The channel's history is in the archive back to its beginning.
    pub reached_end: bool,
}

/// What one `backfill` run did.
#[derive(Debug, Clone)]
pub(crate) struct BackfillReport<'a> {
    pub workspace: &'a TeamId,
    pub include_threads: bool,
    pub channels: &'a [BackfillChannelSummary],
    /// The reply sweep after a thread backfill: what it did, or why it was skipped. `None` when
    /// no conversation needed one.
    pub reply_sweep: Option<Result<SweepStats, String>>,
}

pub(crate) fn format_backfill_output(report: &BackfillReport<'_>) -> (serde_json::Value, String) {
    let BackfillReport {
        workspace,
        include_threads,
        channels,
        ref reply_sweep,
    } = *report;
    let total_pages: u64 = channels.iter().map(|c| c.pages).sum();
    let total_messages: u64 = channels.iter().map(|c| c.messages).sum();
    let total_threads: u64 = channels.iter().map(|c| c.threads).sum();
    let total_replies: u64 = channels.iter().map(|c| c.replies).sum();
    let completed: usize = channels.iter().filter(|c| c.reached_end).count();

    let mut human = String::new();
    for ch in channels {
        let thread_note = if include_threads {
            format!(", {} replies across {} thread(s)", ch.replies, ch.threads)
        } else {
            String::new()
        };
        human.push_str(&format!(
            "backfilled {}: {} messages across {} page(s){thread_note} (complete={})\n",
            ch.label, ch.messages, ch.pages, ch.reached_end
        ));
    }
    if channels.len() > 1 {
        human.push_str(&format!(
            "total ({}): {completed}/{} channels complete, {total_messages} messages, {total_replies} thread replies across {total_pages} page(s)\n",
            workspace.as_str(),
            channels.len()
        ));
    } else if channels.is_empty() {
        human.push_str(&format!(
            "no channels found to backfill in workspace {}\n",
            workspace.as_str()
        ));
    }

    match reply_sweep {
        Some(Ok(sweep)) => {
            let reach = match sweep.since {
                Some(since) => format!("since {}", utc_day(since)),
                None => "(no conversation swept whole)".to_owned(),
            };
            human.push_str(&format!(
                "reply sweep {reach}: {} replies across {} thread(s)\n",
                sweep.replies, sweep.threads
            ));
        }
        Some(Err(reason)) => human.push_str(&format!("reply sweep skipped: {reason}\n")),
        None => {}
    }
    let reply_sweep = match reply_sweep {
        Some(Ok(sweep)) => serde_json::json!(sweep),
        Some(Err(reason)) => serde_json::json!({ "skipped": reason }),
        None => serde_json::Value::Null,
    };

    let json = serde_json::json!({
        "ok": true,
        "workspace": workspace.as_str(),
        "include_threads": include_threads,
        "channels_count": channels.len(),
        "completed_channels": completed,
        "pages": total_pages,
        "messages": total_messages,
        "threads": total_threads,
        "replies": total_replies,
        "channels": channels,
        "reply_sweep": reply_sweep,
    });
    (json, human)
}

/// The CLI's side of a headless history walk: pages from `api`, one archive to store them in,
/// the synced spans of every channel walked so far, and Slack's Tier-3 pacing.
struct CliSink<'a> {
    api: &'a SlackApi,
    archive: &'a mut Archive,
    workspace: &'a TeamId,
    channel: &'a ChannelId,
    spans: &'a mut HashMap<ChannelId, Synced>,
    history_opts: HistoryOpts,
    page_delay: Duration,
}

impl HistorySink for CliSink<'_> {
    async fn fetch(
        &mut self,
        latest: Option<Ts>,
        cursor: Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        let opts = HistoryOpts {
            latest,
            ..self.history_opts.clone()
        };
        wait_out_rate_limits(|| {
            self.api
                .conversations_history(self.channel, &opts, cursor.clone())
        })
        .await
    }

    async fn fetch_replies(
        &mut self,
        thread_ts: Ts,
        cursor: Option<String>,
    ) -> Result<Page<Message>, ApiError> {
        let opts = HistoryOpts::default();
        wait_out_rate_limits(|| {
            self.api
                .conversations_replies(self.channel, &thread_ts, &opts, cursor.clone())
        })
        .await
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
        _epoch: Option<u64>,
        from_top: bool,
    ) -> Result<(), CoreError> {
        self.archive
            .store_mut()
            .upsert_history_page_with_verification(
                self.workspace,
                self.channel,
                &items,
                fetched_at,
                from_top,
            )?;
        Ok(())
    }

    async fn store_replies(
        &mut self,
        items: Vec<Message>,
        fetched_at: i64,
    ) -> Result<(), CoreError> {
        self.archive.store_mut().upsert_replies_page(
            self.workspace,
            self.channel,
            &items,
            fetched_at,
        )?;
        Ok(())
    }

    async fn record_span(&mut self, span: &Synced) -> Result<(), CoreError> {
        self.spans.insert(self.channel.clone(), span.clone());
        // The merged map carries what the app recorded meanwhile too.
        *self.spans = write_synced_spans(self.archive.store_mut(), self.workspace, self.spans)?;
        if let Some((oldest, newest)) = self
            .spans
            .get(self.channel)
            .and_then(|synced| synced.history.spans().first())
            .filter(|s| s.oldest.as_str() != "0" && s.newest.as_str() != "0")
            .map(|s| (s.oldest.clone(), s.newest.clone()))
        {
            self.archive.store_mut().extend_history_floor_with_span(
                self.workspace,
                self.channel,
                &oldest,
                &newest,
            )?;
        }
        Ok(())
    }

    async fn on_page(&mut self, _page: &WalkPage<'_>) -> Result<(), CoreError> {
        Ok(())
    }

    async fn await_resume(&mut self) -> Result<(), CoreError> {
        Ok(())
    }

    async fn pace(&mut self) -> Result<(), CoreError> {
        if !self.page_delay.is_zero() {
            tokio::time::sleep(self.page_delay).await;
        }
        Ok(())
    }
}

/// The CLI's side of a reply sweep: Slack's search and thread walks over `api`, paced like the
/// history walk, into one archive.
struct CliSweep<'a> {
    api: &'a SlackApi,
    archive: &'a mut Archive,
    workspace: &'a TeamId,
    spans: &'a mut HashMap<ChannelId, Synced>,
    history_opts: HistoryOpts,
}

impl ReplySweepSink for CliSweep<'_> {
    async fn search(&mut self, query: String, page: usize) -> Result<RemoteMessagePage, CoreError> {
        tokio::time::sleep(SEARCH_DELAY).await;
        Ok(wait_out_rate_limits(|| {
            self.api
                .search_modules_messages(&query, SearchSort::Timestamp, page, true)
        })
        .await?)
    }

    async fn read<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(&Store) -> store::Result<T> + Send + 'static,
    ) -> Result<T, CoreError> {
        Ok(read(self.archive.store())?)
    }

    async fn walk_thread(&mut self, channel: &ChannelId, thread_ts: &Ts) -> Result<u64, CoreError> {
        tokio::time::sleep(PAGE_DELAY).await;
        let mut sink = CliSink {
            api: self.api,
            archive: &mut *self.archive,
            workspace: self.workspace,
            channel,
            spans: &mut *self.spans,
            history_opts: self.history_opts.clone(),
            page_delay: PAGE_DELAY,
        };
        walk_thread(thread_ts, &mut sink).await
    }

    async fn history(
        &mut self,
        channel: &ChannelId,
        cursor: Option<String>,
    ) -> Result<Page<Message>, CoreError> {
        tokio::time::sleep(PAGE_DELAY).await;
        let mut sink = CliSink {
            api: self.api,
            archive: &mut *self.archive,
            workspace: self.workspace,
            channel,
            spans: &mut *self.spans,
            history_opts: self.history_opts.clone(),
            page_delay: PAGE_DELAY,
        };
        Ok(sink.fetch(None, cursor).await?)
    }
}

/// Every member channel and DM of the workspace, pulling the conversation list from Slack once
/// when the archive knows none yet.
pub(crate) async fn backfill_targets(
    session: &LiveSession,
    archive: &mut Archive,
) -> Result<Vec<(ChannelId, Option<String>)>, CmdError> {
    let mut stored: Vec<(ChannelId, Option<String>)> = archive
        .channels(&session.workspace)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.is_member && !c.is_archived)
        .map(|c| {
            let lbl = c.label();
            (c.id, Some(lbl))
        })
        .collect();
    for dm in archive.dms(&session.workspace).unwrap_or_default() {
        let lbl = dm.label();
        stored.push((dm.id, Some(lbl)));
    }
    if !stored.is_empty() {
        return Ok(stored);
    }
    // Fresh archive: paginate `users.conversations` so `--all` fetches only member channels,
    // DMs, and group DMs instead of walking 20k+ workspace public channels via `conversations.list`.
    let opts = ListOpts {
        kinds: vec![
            slackless_core::types::ConversationKind::PublicChannel,
            slackless_core::types::ConversationKind::PrivateChannel,
            slackless_core::types::ConversationKind::Im,
            slackless_core::types::ConversationKind::Mpim,
        ],
        exclude_archived: true,
        limit: Some(200),
    };
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
    let mut convs = Vec::new();
    for _ in 0..100 {
        let page =
            match wait_out_rate_limits(|| session.api.users_conversations(&opts, cursor.clone()))
                .await
            {
                Ok(page) => page,
                Err(err) => {
                    let (code, msg) = classify_api_error(&err);
                    return Err(CmdError::new(code, msg));
                }
            };
        convs.extend(page.items);
        match next_backfill_cursor(cursor.as_deref(), page.next_cursor) {
            Some(next) if seen_cursors.insert(next.clone()) => cursor = Some(next),
            _ => break,
        }
    }
    if convs.is_empty() {
        return Ok(stored);
    }
    // `users.conversations` returns only conversations the user belongs to and may omit
    // `is_member: true` on channel payloads; stamp membership before persisting locally.
    for conv in &mut convs {
        conv.is_member = true;
    }
    archive
        .store_mut()
        .upsert_conversations(&session.workspace, &convs)
        .map_err(|err| {
            CmdError::store(
                err,
                format!("storing conversations for {}", session.workspace),
            )
        })?;
    Ok(convs
        .into_iter()
        .filter(|c| (c.is_member || c.is_im || c.is_mpim) && !c.is_archived)
        .map(|c| {
            let name = c.name.as_deref().map(|n| format!("#{n}"));
            (c.id, name)
        })
        .collect())
}

/// `backfill [<CHANNEL> | --all] [--threads] [--pages N] [--page-size N]`
/// Walks `conversations.history` (and optionally `conversations.replies`) for one channel or
/// every member conversation in the workspace through the core walk: pages inside a synced span
/// are skipped, and every page is committed before the next is fetched.
pub async fn run_backfill(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: Option<&str>,
    all: bool,
    include_threads: bool,
    max_pages: usize,
    page_size: u32,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let mut archive = Archive::open_or_create_rw(&session.workspace)?;
    let workspace = session.workspace.clone();
    let mut spans = read_synced_spans(archive.store(), &workspace).unwrap_or_else(|err| {
        eprintln!(
            "slackless: could not read the stored backfill progress of {workspace} ({err}); walking from the newest page"
        );
        HashMap::new()
    });
    let targets: Vec<(ChannelId, Option<String>)> = match channel_arg {
        Some(arg) if !all => vec![resolve_channel_with(Some(&archive), &workspace, arg)],
        _ => match backfill_targets(&session, &mut archive).await {
            Ok(targets) => targets,
            Err(err) => return Ok(fail(ctx, err.code, &err.message)),
        },
    };
    let history_opts = HistoryOpts {
        limit: Some(page_size),
        ..HistoryOpts::default()
    };
    let walk = HistoryWalk {
        include_threads,
        max_pages,
    };
    let multi_target = targets.len() > 1;
    // Conversations walked to the beginning this run: a walk cut short (`--pages`, an error)
    // leaves the sweep alone.
    let mut walked_through = Vec::new();
    let mut summaries = Vec::with_capacity(targets.len());
    for (channel, label) in targets {
        let prior = spans.get(&channel).cloned();
        let mut sink = CliSink {
            api: &session.api,
            archive: &mut archive,
            workspace: &workspace,
            channel: &channel,
            spans: &mut spans,
            history_opts: history_opts.clone(),
            page_delay: PAGE_DELAY,
        };
        let stats = match walk_history(prior, walk, &mut sink).await {
            Ok(stats) => stats,
            Err(CoreError::Api(err))
                if multi_target
                    && !err.is_auth_expired()
                    && matches!(err, slackless_core::api::ApiError::Slack(_)) =>
            {
                eprintln!(
                    "slackless: skipping {}: {err}",
                    display_channel(&channel, label.as_deref())
                );
                continue;
            }
            Err(CoreError::Api(err)) => return Ok(api_fail(ctx, &err)),
            Err(CoreError::Store(err)) => {
                return Err(anyhow::Error::new(err).context("storing the backfilled history"));
            }
            Err(CoreError::Cancelled) => return Err(anyhow::anyhow!("the backfill was cancelled")),
        };
        if stats.reached_end {
            walked_through.push(channel.clone());
        }
        summaries.push(BackfillChannelSummary {
            channel: channel.as_str().to_owned(),
            label: display_channel(&channel, label.as_deref()),
            pages: stats.pages_fetched,
            messages: stats.messages_stored,
            threads: stats.threads_fetched,
            replies: stats.replies_stored,
            reached_end: stats.reached_end,
        });
    }

    // New replies to threads walked earlier reach the archive only through the sweep.
    let started = now_epoch_secs();
    let plan = include_threads
        .then(|| SweepPlan::new(&spans, walked_through, started))
        .flatten();
    let reply_sweep = match plan {
        None => None,
        Some(plan) => {
            let mut sink = CliSweep {
                api: &session.api,
                archive: &mut archive,
                workspace: &workspace,
                spans: &mut spans,
                history_opts: history_opts.clone(),
            };
            match sweep_replies(&mut sink, &workspace, &plan).await {
                Ok(swept) => {
                    swept.mark(&mut spans, started);
                    write_synced_spans(archive.store_mut(), &workspace, &spans)
                        .context("recording the reply sweep")?;
                    Some(Ok(swept.stats))
                }
                Err(CoreError::Api(err)) if err.is_auth_expired() => {
                    return Ok(api_fail(ctx, &err));
                }
                // A search Slack refuses (a restricted team, say) leaves the history as walked;
                // the next run sweeps again.
                Err(CoreError::Api(err)) => {
                    eprintln!("slackless: skipped the reply sweep: {err}");
                    Some(Err(err.to_string()))
                }
                Err(CoreError::Store(err)) => {
                    return Err(anyhow::Error::new(err).context("storing swept thread replies"));
                }
                Err(CoreError::Cancelled) => {
                    return Err(anyhow::anyhow!("the reply sweep was cancelled"));
                }
            }
        }
    };

    let (json, human) = format_backfill_output(&BackfillReport {
        workspace: &workspace,
        include_threads,
        channels: &summaries,
        reply_sweep,
    });
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_string_contains, method as http_method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn cli_sink_backfill_extends_history_floor_across_pages_and_respects_from_top() {
        let server = MockServer::start().await;
        Mock::given(http_method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_BF"))
            .and(body_string_contains("cursor=p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000200.000100", "text": "m2"},
                    {"type": "message", "ts": "1700000100.000100", "text": "m1"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(http_method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_BF"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000400.000100", "text": "m4"},
                    {"type": "message", "ts": "1700000300.000100", "text": "m3"}
                ],
                "response_metadata": {"next_cursor": "p2"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_BF");
        let mut archive = Archive::from_store(Store::open_in_memory().expect("in-memory store"));
        let mut spans = HashMap::new();

        let mut sink = CliSink {
            api: &api,
            archive: &mut archive,
            workspace: &ws,
            channel: &ch,
            spans: &mut spans,
            history_opts: HistoryOpts::default(),
            page_delay: Duration::ZERO,
        };
        let stats = walk_history(
            None,
            HistoryWalk {
                include_threads: false,
                max_pages: 0,
            },
            &mut sink,
        )
        .await
        .expect("walk history");
        assert_eq!(stats.pages_fetched, 2);
        assert!(stats.reached_end);

        let floor = archive
            .store()
            .history_floor_state(&ws, &ch)
            .expect("read floor")
            .expect("floor present");
        assert_eq!(floor.floor, Ts::from("1700000100.000100"));
        assert_eq!(floor.tail, Ts::from("1700000400.000100"));
        assert!(floor.tail_verified);

        // A non-top store_page call on a fresh channel must NOT mark tail_verified = true.
        let ch_nontop = ChannelId::from("C_NONTOP");
        let mut sink_nontop = CliSink {
            api: &api,
            archive: &mut archive,
            workspace: &ws,
            channel: &ch_nontop,
            spans: &mut spans,
            history_opts: HistoryOpts::default(),
            page_delay: Duration::ZERO,
        };
        sink_nontop
            .store_page(
                vec![Message {
                    ts: Ts::from("1700000150.000100"),
                    text: "older".to_owned(),
                    ..Message::default()
                }],
                1_700_000_500,
                None,
                false,
            )
            .await
            .expect("store non-top page");
        let nontop_floor = archive
            .store()
            .history_floor_state(&ws, &ch_nontop)
            .expect("read nontop floor")
            .expect("nontop floor present");
        assert!(!nontop_floor.tail_verified);
    }

    #[tokio::test]
    async fn backfill_targets_paginates_users_conversations_and_marks_member_channels() {
        use slackless_core::types::UserId;

        let server = MockServer::start().await;
        // Page 2 matched first (more specific cursor matcher).
        Mock::given(http_method("POST"))
            .and(path("/api/users.conversations"))
            .and(body_string_contains("cursor=p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channels": [
                    { "id": "C_PRIV", "name": "secret", "is_channel": true, "is_private": true },
                    { "id": "C_ARCH", "name": "old", "is_channel": true, "is_archived": true }
                ],
                "response_metadata": { "next_cursor": "" }
            })))
            .expect(1)
            .mount(&server)
            .await;
        // Page 1 omits `is_member` on `C_PUB` (real `users.conversations` behavior).
        Mock::given(http_method("POST"))
            .and(path("/api/users.conversations"))
            .and(body_string_contains("exclude_archived=true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channels": [
                    { "id": "C_PUB", "name": "general", "is_channel": true },
                    { "id": "D_DM1", "is_im": true, "user": "U2" }
                ],
                "response_metadata": { "next_cursor": "p2" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let ws = TeamId::from("T1");
        let session = LiveSession {
            api,
            workspace: ws.clone(),
            user_id: UserId::from("U1"),
        };
        let mut archive = Archive::from_store(Store::open_in_memory().expect("in-memory store"));

        let targets = backfill_targets(&session, &mut archive)
            .await
            .expect("backfill targets");
        let target_ids: Vec<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(target_ids, vec!["C_PUB", "D_DM1", "C_PRIV"]);

        // Stored channels must have `is_member = true` so subsequent runs reuse the local archive
        // without hitting the network again.
        let cached = backfill_targets(&session, &mut archive)
            .await
            .expect("cached backfill targets");
        let cached_ids: Vec<&str> = cached.iter().map(|(id, _)| id.as_str()).collect();
        assert!(cached_ids.contains(&"C_PUB"));
        assert!(cached_ids.contains(&"C_PRIV"));
        assert!(cached_ids.contains(&"D_DM1"));
        assert!(!cached_ids.contains(&"C_ARCH"));
    }

    #[test]
    fn unread_conversation_labels_resolve_one_to_one_dms_via_local_archive() {
        use slackless_core::types::{Conversation, Profile, User, UserId};

        let ws = TeamId::from("T1");
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_users(
                &ws,
                &[
                    User {
                        id: UserId::from("U1"),
                        name: "alice".into(),
                        profile: Profile {
                            display_name: Some("Alice Display".into()),
                            ..Profile::default()
                        },
                        ..User::default()
                    },
                    User {
                        id: UserId::from("U2"),
                        name: "bob".into(),
                        ..User::default()
                    },
                ],
            )
            .expect("upsert users");
        store
            .upsert_conversations(
                &ws,
                &[
                    Conversation {
                        id: ChannelId::from("C_ENG"),
                        name: Some("engineering".into()),
                        is_channel: true,
                        is_member: true,
                        ..Conversation::default()
                    },
                    Conversation {
                        id: ChannelId::from("D_ALICE"),
                        is_im: true,
                        user: Some(UserId::from("U1")),
                        ..Conversation::default()
                    },
                    Conversation {
                        id: ChannelId::from("D_BOB"),
                        is_im: true,
                        user: Some(UserId::from("U2")),
                        ..Conversation::default()
                    },
                    Conversation {
                        id: ChannelId::from("D_UNKNOWN"),
                        is_im: true,
                        user: Some(UserId::from("U999")),
                        ..Conversation::default()
                    },
                    Conversation {
                        id: ChannelId::from("G_MPIM"),
                        name: Some("mpdm-alice--bob-1".into()),
                        is_mpim: true,
                        ..Conversation::default()
                    },
                ],
            )
            .expect("upsert conversations");
        let archive = Archive::from_store(store);

        let labels = conversation_labels(&archive, &ws);
        let counts = ClientCounts {
            ims: vec![
                ConversationCounts {
                    id: ChannelId::from("D_ALICE"),
                    dm_count: 1,
                    has_unreads: true,
                    ..ConversationCounts::default()
                },
                ConversationCounts {
                    id: ChannelId::from("D_BOB"),
                    dm_count: 2,
                    has_unreads: true,
                    ..ConversationCounts::default()
                },
                ConversationCounts {
                    id: ChannelId::from("D_UNKNOWN"),
                    dm_count: 1,
                    has_unreads: true,
                    ..ConversationCounts::default()
                },
            ],
            mpims: vec![ConversationCounts {
                id: ChannelId::from("G_MPIM"),
                has_unreads: true,
                ..ConversationCounts::default()
            }],
            channels: vec![ConversationCounts {
                id: ChannelId::from("C_ENG"),
                has_unreads: true,
                ..ConversationCounts::default()
            }],
            ..ClientCounts::default()
        };

        let summary = summarize_unread(&counts, &HashMap::new(), |id| {
            labels
                .get(id.as_str())
                .cloned()
                .unwrap_or_else(|| id.to_string())
        });
        let label_by_id: HashMap<&str, &str> = summary
            .items
            .iter()
            .filter_map(|v| Some((v["id"].as_str()?, v["label"].as_str()?)))
            .collect();
        assert_eq!(label_by_id.get("D_ALICE"), Some(&"@Alice Display"));
        assert_eq!(label_by_id.get("D_BOB"), Some(&"@bob"));
        assert_eq!(label_by_id.get("D_UNKNOWN"), Some(&"D_UNKNOWN"));
        assert_eq!(label_by_id.get("G_MPIM"), Some(&"#mpdm-alice--bob-1"));
        assert_eq!(label_by_id.get("C_ENG"), Some(&"#engineering"));
        assert!(
            summary
                .human
                .contains("dm\tD_ALICE\t@Alice Display\tmentions=1\n")
        );
        assert!(summary.human.contains("dm\tD_BOB\t@bob\tmentions=2\n"));
    }
}
