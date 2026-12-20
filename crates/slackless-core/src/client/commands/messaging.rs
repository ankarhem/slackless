//! Messaging, reactions, slash commands, block actions, read markers, threads, drafts,
//! scheduled messages, pins, bookmarks, and saved/Later command handlers.

use super::super::*;
use super::offline::{
    OfflineQueueFlush, count_valid_offline_mutations, enqueue_and_flush_outbox,
    has_active_outbox_reaction, is_message_mutation_superseded, park_transient_send,
    record_message_mutation_seq,
};
use crate::api::{
    ActionContainer, ActivityEntry, AttachmentActionPayload, DraftHandle, MessageContent,
    SavedMark, new_client_msg_id,
};
use crate::outbox::{OutboxPayload, is_transient_send_error};
use crate::reducer::{update_conversation_last_read, update_conversation_last_read_monotonic};

/// Prune idle `draft_locks` entries once the per-target lock map exceeds this threshold.
const DRAFT_LOCKS_PRUNE_THRESHOLD: usize = 64;

/// RAII guard decrementing `Core::draft_in_flight[key]` unconditionally when a `sync_draft`
/// task exits (normal return, early return, error, cancellation, or panic).
struct DraftInFlightGuard {
    map: Arc<Mutex<HashMap<DraftKey, usize>>>,
    key: DraftKey,
}

impl Drop for DraftInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = guard.get_mut(&self.key) {
            if *count <= 1 {
                guard.remove(&self.key);
            } else {
                *count -= 1;
            }
        }
    }
}

impl<B: Backend> Core<B> {
    pub(super) fn open_thread(&self, channel: ChannelId, thread_ts: Ts) {
        let backfill = self.backfill.clone();
        self.spawn("conversations.replies", async move {
            backfill.fetch_thread(channel, thread_ts).await
        });
    }

    pub(super) fn send_message(
        &self,
        channel: ChannelId,
        content: MessageContent,
        thread_ts: Option<Ts>,
        broadcast: bool,
    ) {
        let ctx = self.ctx();
        // Minted before the first attempt so it and any outbox retry share one id: Slack then
        // drops a retry of a post it accepted before the connection failed.
        let client_msg_id = new_client_msg_id();
        let flush = self.outbox_flush();
        self.spawn("chat.postMessage", async move {
            // Preserve strict FIFO ordering per conversation/thread: if an earlier send to the
            // same target is still pending/sending in the durable outbox, queue behind it instead
            // of racing ahead over HTTP.
            let (ws_chk, ch_chk, th_chk) =
                (ctx.workspace.clone(), channel.clone(), thread_ts.clone());
            let has_queued = with_store(&ctx.store, move |s| {
                s.has_active_outbox_for_target(&ws_chk, &ch_chk, th_chk.as_ref())
            })
            .await
            .unwrap_or(false);
            if has_queued {
                let payload = if thread_ts.is_some() {
                    OutboxPayload::Reply {
                        content,
                        broadcast,
                        client_msg_id: Some(client_msg_id),
                    }
                } else {
                    OutboxPayload::Message {
                        content,
                        client_msg_id: Some(client_msg_id),
                    }
                };
                enqueue_and_flush_outbox(&flush, channel, thread_ts, payload).await?;
                return Ok(());
            }
            let outcome = post_message_and_store(
                &ctx,
                channel.clone(),
                content.clone(),
                thread_ts.clone(),
                broadcast,
                Some(client_msg_id.clone()),
            )
            .await;
            match outcome {
                Ok(()) => Ok(()),
                Err(CoreError::Api(ref err)) if is_transient_send_error(err) => {
                    let payload = if thread_ts.is_some() {
                        OutboxPayload::Reply {
                            content,
                            broadcast,
                            client_msg_id: Some(client_msg_id),
                        }
                    } else {
                        OutboxPayload::Message {
                            content,
                            client_msg_id: Some(client_msg_id),
                        }
                    };
                    park_transient_send(&flush, channel, thread_ts, payload, err).await?;
                    Ok(())
                }
                Err(err) => Err(err),
            }
        });
    }

    // Edits, deletions and reactions reach the store through their websocket echo
    // (`message_changed`, `message_deleted`, `reaction_*`), which carries the edit ts.
    pub(super) fn edit_message(&self, channel: ChannelId, ts: Ts, content: MessageContent) {
        let ctx = self.ctx();
        let offline_flush = self.offline_queue_flush();
        let latest = Arc::clone(&self.message_mutation_latest);
        let my_seq = record_message_mutation_seq(
            &self.message_mutation_seq,
            &self.message_mutation_latest,
            &channel,
            &ts,
            &["EditMessage"],
        );
        self.spawn("chat.update", async move {
            let ws_max = ctx.workspace.clone();
            let offline_max_id = with_store(&ctx.store, move |s| s.max_offline_id(&ws_max))
                .await
                .ok();
            match ctx
                .backend
                .update_message(channel.clone(), ts.clone(), content.clone())
                .await
            {
                Ok(_) => {
                    prune_superseded_offline_message_mutations(
                        &offline_flush,
                        channel,
                        ts,
                        &["EditMessage"],
                        offline_max_id,
                    )
                    .await;
                    Ok(())
                }
                Err(ref err) if is_transient_send_error(err) => {
                    if !is_message_mutation_superseded(
                        &latest,
                        &channel,
                        &ts,
                        "EditMessage",
                        my_seq,
                    ) {
                        park_transient_offline_mutation(
                            &offline_flush,
                            QueuedMutation::EditMessage {
                                channel,
                                ts,
                                content,
                            },
                        )
                        .await;
                    }
                    Ok(())
                }
                Err(err) => Err(err.into()),
            }
        });
    }

    pub(super) fn delete_message(&self, channel: ChannelId, ts: Ts) {
        let ctx = self.ctx();
        let offline_flush = self.offline_queue_flush();
        let latest = Arc::clone(&self.message_mutation_latest);
        let my_seq = record_message_mutation_seq(
            &self.message_mutation_seq,
            &self.message_mutation_latest,
            &channel,
            &ts,
            &["EditMessage", "SetPinned", "DeleteMessage"],
        );
        self.spawn("chat.delete", async move {
            let ws_max = ctx.workspace.clone();
            let offline_max_id = with_store(&ctx.store, move |s| s.max_offline_id(&ws_max))
                .await
                .ok();
            match ctx
                .backend
                .delete_message(channel.clone(), ts.clone())
                .await
            {
                Ok(()) => {
                    prune_superseded_offline_message_mutations(
                        &offline_flush,
                        channel,
                        ts,
                        &["EditMessage", "SetPinned", "DeleteMessage"],
                        offline_max_id,
                    )
                    .await;
                    Ok(())
                }
                Err(ref err) if is_transient_send_error(err) => {
                    if !is_message_mutation_superseded(
                        &latest,
                        &channel,
                        &ts,
                        "DeleteMessage",
                        my_seq,
                    ) {
                        park_transient_offline_mutation(
                            &offline_flush,
                            QueuedMutation::DeleteMessage { channel, ts },
                        )
                        .await;
                    }
                    Ok(())
                }
                Err(err) => Err(err.into()),
            }
        });
    }

    pub(super) fn add_reaction(&self, channel: ChannelId, ts: Ts, name: String) {
        let ctx = self.ctx();
        let flush = self.outbox_flush();
        self.spawn("reactions.add", async move {
            let (ws_chk, ch_chk, ts_chk, name_chk) = (
                ctx.workspace.clone(),
                channel.clone(),
                ts.clone(),
                name.clone(),
            );
            let has_queued = with_store(&ctx.store, move |s| {
                has_active_outbox_reaction(s, &ws_chk, &ch_chk, &ts_chk, &name_chk)
            })
            .await
            .unwrap_or(false);
            if has_queued {
                enqueue_and_flush_outbox(
                    &flush,
                    channel,
                    None,
                    OutboxPayload::ReactionAdd { ts, name },
                )
                .await?;
                return Ok(());
            }
            match ctx
                .backend
                .add_reaction(channel.clone(), ts.clone(), name.clone())
                .await
            {
                Ok(()) => Ok(()),
                Err(ref err) if is_transient_send_error(err) => {
                    park_transient_send(
                        &flush,
                        channel,
                        None,
                        OutboxPayload::ReactionAdd { ts, name },
                        err,
                    )
                    .await?;
                    Ok(())
                }
                Err(err) => Err(err.into()),
            }
        });
    }

    pub(super) fn remove_reaction(&self, channel: ChannelId, ts: Ts, name: String) {
        let ctx = self.ctx();
        let flush = self.outbox_flush();
        self.spawn("reactions.remove", async move {
            let (ws_chk, ch_chk, ts_chk, name_chk) = (
                ctx.workspace.clone(),
                channel.clone(),
                ts.clone(),
                name.clone(),
            );
            let has_queued = with_store(&ctx.store, move |s| {
                has_active_outbox_reaction(s, &ws_chk, &ch_chk, &ts_chk, &name_chk)
            })
            .await
            .unwrap_or(false);
            if has_queued {
                enqueue_and_flush_outbox(
                    &flush,
                    channel,
                    None,
                    OutboxPayload::ReactionRemove { ts, name },
                )
                .await?;
                return Ok(());
            }
            match ctx
                .backend
                .remove_reaction(channel.clone(), ts.clone(), name.clone())
                .await
            {
                Ok(()) => Ok(()),
                Err(ref err) if is_transient_send_error(err) => {
                    park_transient_send(
                        &flush,
                        channel,
                        None,
                        OutboxPayload::ReactionRemove { ts, name },
                        err,
                    )
                    .await?;
                    Ok(())
                }
                Err(err) => Err(err.into()),
            }
        });
    }

    pub(super) fn run_command(
        &self,
        channel: ChannelId,
        command: String,
        args: String,
        thread_ts: Option<Ts>,
        app_id: Option<String>,
    ) {
        /// Maximum time to wait for Slack's `chat.command` dispatch before surfacing a clear
        /// timeout failure (`F-COLLAB-685`).
        const SLASH_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

        let token = self.mint_client_token();
        let ctx = self.ctx();
        self.spawn("chat.command", async move {
            let fut = ctx.backend.run_command_with_token(
                (channel.clone(), thread_ts.clone(), ctx.workspace),
                (command.clone(), args, app_id),
                token,
            );
            let ran = match tokio::time::timeout(SLASH_COMMAND_TIMEOUT, fut).await {
                Ok(res) => res,
                Err(_) => {
                    ctx.events.emit(Event::CommandFailed {
                        command,
                        error: "command_timeout".to_owned(),
                    });
                    return Ok(());
                }
            };
            match ran {
                Ok(resp) => {
                    if let Some(text) = resp
                        .text
                        .map(|t| t.trim().to_owned())
                        .filter(|t| !t.is_empty())
                    {
                        ctx.events.emit(Event::CommandResponse {
                            channel,
                            command,
                            response_type: resp.response_type,
                            text,
                            thread_ts,
                        });
                    }
                    Ok(())
                }
                Err(ApiError::Slack(error)) => {
                    ctx.events.emit(Event::CommandFailed { command, error });
                    Ok(())
                }
                Err(ApiError::Http(err)) if err.is_timeout() => {
                    ctx.events.emit(Event::CommandFailed {
                        command,
                        error: "command_timeout".to_owned(),
                    });
                    Ok(())
                }
                Err(ApiError::RateLimited { .. }) => {
                    ctx.events.emit(Event::CommandFailed {
                        command,
                        error: "rate_limited".to_owned(),
                    });
                    Ok(())
                }
                Err(err) if err.is_auth_expired() => Err(err.into()),
                Err(err) => {
                    ctx.events.emit(Event::CommandFailed {
                        command,
                        error: err.to_string(),
                    });
                    Ok(())
                }
            }
        });
    }

    pub(super) fn block_action(
        &self,
        bot: BotId,
        app_id: String,
        team: Option<TeamId>,
        action: serde_json::Value,
        container: ActionContainer,
    ) {
        let token = self.mint_client_token();
        let ctx = self.ctx();
        self.spawn("blocks.actions", async move {
            let team = team.unwrap_or(ctx.workspace);
            Ok(ctx
                .backend
                .block_action_with_token(bot, app_id, team, action, container, token)
                .await?)
        });
    }

    pub(super) fn attachment_action(&self, service_id: BotId, payload: AttachmentActionPayload) {
        let token = self.mint_client_token();
        let ctx = self.ctx();
        self.spawn("chat.attachmentAction", async move {
            Ok(ctx
                .backend
                .attachment_action_with_token(service_id, payload, token)
                .await?)
        });
    }

    pub(super) fn mark_read(&self, channel: ChannelId, ts: Ts) {
        self.mark_conversation_cursor(channel, ts, false);
    }

    pub(super) fn mark_unread(&self, channel: ChannelId, ts: Ts) {
        self.mark_conversation_cursor(channel, ts, true);
    }

    fn mark_conversation_cursor(&self, channel: ChannelId, ts: Ts, allow_rewind: bool) {
        if self.stealth_mode.load(Ordering::Relaxed) {
            return;
        }
        let ctx = self.ctx();
        let offline_flush = self.offline_queue_flush();
        let stealth_mode = Arc::clone(&self.stealth_mode);
        let my_seq = self.mark_read_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mark_read_latest = Arc::clone(&self.mark_read_latest);
        {
            mark_read_latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(channel.clone(), my_seq);
        }
        self.spawn_ordered(&self.sections_order, "conversations.mark", async move {
            fn is_superseded(
                latest: &Mutex<HashMap<ChannelId, u64>>,
                channel: &ChannelId,
                my_seq: u64,
            ) -> bool {
                latest
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(channel)
                    .copied()
                    != Some(my_seq)
            }
            if is_superseded(&mark_read_latest, &channel, my_seq) {
                return Ok(());
            }
            let offline_max_id = if !allow_rewind {
                let retry_gen = offline_flush.retry.generation();
                let (ws_chk, ch_chk, ts_chk) = (ctx.workspace.clone(), channel.clone(), ts.clone());
                let latest_chk = Arc::clone(&mark_read_latest);
                let pre_check = with_store(&ctx.store, move |s| {
                    let max_id = s.max_offline_id(&ws_chk)?;
                    let already = s
                        .conversation(&ws_chk, &ch_chk)?
                        .and_then(|conv| conv.last_read)
                        .is_some_and(|cur| cur >= ts_chk);
                    let cleared_remaining =
                        if already && !is_superseded(&latest_chk, &ch_chk, my_seq) {
                            clear_offline_read_markers_for_channel_in_store(
                                s,
                                &ws_chk,
                                &ch_chk,
                                Some(max_id),
                            )?
                        } else {
                            None
                        };
                    Ok((already, cleared_remaining, max_id))
                })
                .await
                .ok();
                if let Some((true, cleared_remaining, _)) = pre_check {
                    if let Some(remaining) = cleared_remaining {
                        ctx.events.emit(Event::OfflineQueueChanged(remaining));
                        if remaining == 0 {
                            offline_flush.retry.reset_if_unchanged(retry_gen);
                        }
                    }
                    return Ok(());
                }
                pre_check.map(|(_, _, max_id)| max_id)
            } else {
                let ws_max = ctx.workspace.clone();
                with_store(&ctx.store, move |s| s.max_offline_id(&ws_max))
                    .await
                    .ok()
            };
            if is_superseded(&mark_read_latest, &channel, my_seq) {
                return Ok(());
            }
            match ctx.backend.mark_read(channel.clone(), ts.clone()).await {
                Ok(()) => {}
                Err(ref err) if is_transient_send_error(err) => {
                    // Park transient network/5xx/429 failures in SQLite `offline_queue` and arm
                    // bounded-backoff auto-retry while connected, unless a newer mark superseded
                    // this one or Stealth Mode was enabled while in flight.
                    if !is_superseded(&mark_read_latest, &channel, my_seq)
                        && !stealth_mode.load(Ordering::Relaxed)
                    {
                        let mutation = if allow_rewind {
                            QueuedMutation::MarkUnread {
                                channel: channel.clone(),
                                ts: ts.clone(),
                            }
                        } else {
                            QueuedMutation::MarkRead {
                                channel: channel.clone(),
                                ts: ts.clone(),
                            }
                        };
                        let payload = serde_json::to_string(&mutation).unwrap_or_default();
                        let ws = ctx.workspace.clone();
                        let ch_db = channel.clone();
                        match with_store(&ctx.store, move |s| {
                            s.replace_offline_read_marker_for_channel(&ws, &ch_db, &payload)?;
                            count_valid_offline_mutations(s, &ws)
                        })
                        .await
                        {
                            Ok(remaining) => {
                                ctx.events.emit(Event::OfflineQueueChanged(remaining));
                                offline_flush.retry.ensure_scheduled(offline_flush.clone());
                            }
                            Err(store_err) => {
                                tracing::warn!(
                                    %channel,
                                    %store_err,
                                    "failed to park transient conversations.mark in offline_queue"
                                );
                            }
                        }
                    }
                    return Ok(());
                }
                Err(err) => return Err(err.into()),
            }
            let superseded = is_superseded(&mark_read_latest, &channel, my_seq);
            if superseded && !allow_rewind {
                return Ok(());
            }
            let clear_offline_max_id = if superseded { None } else { offline_max_id };
            persist_mark_read(
                &ctx,
                channel,
                ts,
                allow_rewind,
                clear_offline_max_id,
                Some(&offline_flush.retry),
            )
            .await;
            Ok(())
        });
    }

    pub(super) fn mark_thread_read(&self, channel: ChannelId, thread_ts: Ts, ts: Ts) {
        if self.stealth_mode.load(Ordering::Relaxed) {
            return;
        }
        let ctx = self.ctx();
        self.spawn("subscriptions.thread.mark", async move {
            match ctx
                .backend
                .mark_thread_read(channel.clone(), thread_ts.clone(), ts)
                .await
            {
                Ok(()) => Ok(()),
                Err(ApiError::Slack(code)) if code == "message_not_found" => {
                    tracing::debug!(
                        %channel,
                        %thread_ts,
                        "subscriptions.thread.mark: message_not_found; ignoring"
                    );
                    Ok(())
                }
                Err(e) => Err(e.into()),
            }
        });
    }

    pub(super) fn mark_all_read(&self) {
        if self.stealth_mode.load(Ordering::Relaxed) {
            return;
        }
        let ctx = self.ctx();
        let offline_retry = self.offline_retry.clone();
        self.spawn_ordered(&self.sections_order, "users.markAllRead", async move {
            let ws_max = ctx.workspace.clone();
            let offline_max_id = with_store(&ctx.store, move |s| s.max_offline_id(&ws_max))
                .await
                .ok();
            ctx.backend.mark_all_read().await?;
            let counts = ctx.backend.counts().await?;
            let updates: HashMap<ChannelId, (Option<Ts>, Option<Ts>, u32, bool)> = counts
                .channels
                .iter()
                .chain(&counts.ims)
                .chain(&counts.mpims)
                .map(|entry| {
                    (
                        entry.id.clone(),
                        (
                            entry.last_read.clone(),
                            entry.latest.clone(),
                            entry.effective_mentions(),
                            entry.is_unread(),
                        ),
                    )
                })
                .collect();
            let retry_gen = offline_retry.generation();
            let ws = ctx.workspace.clone();
            match with_store(&ctx.store, move |s| {
                let mut changed_ids = Vec::new();
                for mut conv in s.conversations(&ws)? {
                    let mut changed = false;
                    if let Some((last_read, latest, mentions, is_unread)) = updates.get(&conv.id) {
                        if let Some(lt) = latest
                            && conv.latest.as_ref().is_none_or(|cur| lt > cur.ts())
                        {
                            conv.latest = Some(crate::types::conversation::Latest::Ts(lt.clone()));
                            changed = true;
                        }
                        let target_last_read = last_read.clone().or_else(|| {
                            (!is_unread)
                                .then(|| conv.latest.as_ref().map(|l| l.ts().clone()))
                                .flatten()
                        });
                        if let Some(lr) = target_last_read
                            && conv.last_read.as_ref().is_none_or(|cur| lr > *cur)
                        {
                            conv.last_read = Some(lr);
                            changed = true;
                        }
                        let target_unread_display = if *is_unread && *mentions == 0 {
                            None
                        } else {
                            Some(*mentions)
                        };
                        if conv.unread_count_display != target_unread_display {
                            conv.unread_count_display = target_unread_display;
                            changed = true;
                        }
                        let target_unread = if *is_unread { None } else { Some(0) };
                        if conv.unread_count != target_unread {
                            conv.unread_count = target_unread;
                            changed = true;
                        }
                    } else {
                        if conv.unread_count != Some(0) {
                            conv.unread_count = Some(0);
                            changed = true;
                        }
                        if conv.unread_count_display != Some(0) {
                            conv.unread_count_display = Some(0);
                            changed = true;
                        }
                        if let Some(latest_ts) = conv.latest.as_ref().map(|l| l.ts().clone())
                            && conv.last_read.as_ref().is_none_or(|cur| latest_ts > *cur)
                        {
                            conv.last_read = Some(latest_ts);
                            changed = true;
                        }
                    }
                    if changed {
                        s.upsert_conversation(&ws, &conv)?;
                        changed_ids.push(conv.id);
                    }
                }
                let cleared = if let Some(max_id) = offline_max_id {
                    s.delete_offline_read_markers_for_workspace(&ws, Some(max_id))?
                } else {
                    0
                };
                let remaining = if cleared > 0 {
                    Some(count_valid_offline_mutations(s, &ws)?)
                } else {
                    None
                };
                Ok((changed_ids, remaining))
            })
            .await
            {
                Ok((changed_ids, remaining)) => {
                    if !changed_ids.is_empty() {
                        ctx.events.emit(Event::Conversations(changed_ids));
                    }
                    if let Some(remaining) = remaining {
                        ctx.events.emit(Event::OfflineQueueChanged(remaining));
                        if remaining == 0 {
                            offline_retry.reset_if_unchanged(retry_gen);
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to persist conversations after users.markAllRead");
                }
            }
            ctx.events.emit(Event::Counts(Box::new(counts)));
            Ok(())
        });
    }

    pub(super) fn set_thread_subscribed(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        last_read: Ts,
        subscribed: bool,
    ) {
        let ctx = self.ctx();
        let backfill = self.backfill.clone();
        let method = if subscribed {
            "subscriptions.thread.add"
        } else {
            "subscriptions.thread.remove"
        };
        self.spawn(method, async move {
            ctx.backend
                .set_thread_subscribed(channel.clone(), thread_ts.clone(), last_read, subscribed)
                .await?;
            // The stored root still carries the old follow flag.
            backfill.fetch_thread(channel, thread_ts).await
        });
    }

    pub(super) fn fetch_threads(&self) {
        let ctx = self.ctx();
        self.spawn("subscriptions.thread.getView", async move {
            let view = Box::new(ctx.backend.threads_view().await?);
            ctx.events.emit(Event::ThreadsView(view));
            Ok(())
        });
    }

    pub(super) fn mark_activity(&self, entries: Vec<ActivityEntry>, read: bool) {
        let ctx = self.ctx();
        self.spawn("activity.mark", async move {
            if read {
                ctx.backend.activity_mark_read(entries).await?
            } else {
                ctx.backend.activity_mark_unread(entries).await?
            }
            Ok(())
        });
    }

    pub(super) fn archive_activity(&self, entries: Vec<ActivityEntry>) {
        let ctx = self.ctx();
        self.spawn("activity.archive", async move {
            ctx.backend.activity_archive(entries).await?;
            Ok(())
        });
    }

    pub(super) fn send_typing(&self, channel: ChannelId, thread_ts: Option<Ts>) {
        if self.stealth_mode.load(Ordering::Relaxed) {
            return;
        }
        if let Some(Err(e)) = self.rtm.as_ref().map(|r| r.user_typing(channel, thread_ts)) {
            self.events.emit(Event::Error(format!("typing: {e}")));
        }
    }

    pub(super) fn load_pins(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("pins.list", async move {
            let pins = ctx.backend.pins(channel.clone()).await;
            answer_load(&ctx.events, pins, |pins| Event::PinsLoaded {
                channel,
                pins,
            })
        });
    }

    pub(super) fn set_pinned(&self, channel: ChannelId, ts: Ts, pinned: bool) {
        let ctx = self.ctx();
        let offline_flush = self.offline_queue_flush();
        let latest = Arc::clone(&self.message_mutation_latest);
        let my_seq = record_message_mutation_seq(
            &self.message_mutation_seq,
            &self.message_mutation_latest,
            &channel,
            &ts,
            &["SetPinned"],
        );
        let method = if pinned { "pins.add" } else { "pins.remove" };
        self.spawn(method, async move {
            let ws_max = ctx.workspace.clone();
            let offline_max_id = with_store(&ctx.store, move |s| s.max_offline_id(&ws_max))
                .await
                .ok();
            match ctx
                .backend
                .set_pinned(channel.clone(), ts.clone(), pinned)
                .await
            {
                Ok(()) => {
                    prune_superseded_offline_message_mutations(
                        &offline_flush,
                        channel.clone(),
                        ts,
                        &["SetPinned"],
                        offline_max_id,
                    )
                    .await;
                }
                Err(ref err) if is_transient_send_error(err) => {
                    if !is_message_mutation_superseded(&latest, &channel, &ts, "SetPinned", my_seq)
                    {
                        park_transient_offline_mutation(
                            &offline_flush,
                            QueuedMutation::SetPinned {
                                channel,
                                ts,
                                pinned,
                            },
                        )
                        .await;
                    }
                    return Ok(());
                }
                Err(err) => return Err(err.into()),
            }
            let pins = ctx.backend.pins(channel.clone()).await;
            answer_load(&ctx.events, pins, |pins| Event::PinsLoaded {
                channel,
                pins,
            })
        });
    }

    pub(super) fn load_bookmarks(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("bookmarks.list", async move {
            reload_bookmarks(&ctx.backend, &ctx.events, channel).await
        });
    }

    pub(super) fn add_bookmark(&self, channel: ChannelId, title: String, url: String) {
        let ctx = self.ctx();
        self.spawn("bookmarks.add", async move {
            ctx.backend
                .add_bookmark(channel.clone(), title, url)
                .await?;
            reload_bookmarks(&ctx.backend, &ctx.events, channel).await
        });
    }

    pub(super) fn add_bookmark_in_folder(
        &self,
        channel: ChannelId,
        title: String,
        url: String,
        parent_id: String,
    ) {
        let ctx = self.ctx();
        self.spawn("bookmarks.add", async move {
            ctx.backend
                .add_bookmark_in_folder(channel.clone(), title, url, parent_id)
                .await?;
            reload_bookmarks(&ctx.backend, &ctx.events, channel).await
        });
    }

    pub(super) fn remove_bookmark(&self, channel: ChannelId, bookmark_id: String) {
        let ctx = self.ctx();
        self.spawn("bookmarks.remove", async move {
            ctx.backend
                .remove_bookmark(channel.clone(), bookmark_id)
                .await?;
            reload_bookmarks(&ctx.backend, &ctx.events, channel).await
        });
    }

    pub(super) fn schedule_message(
        &self,
        channel: ChannelId,
        post_at: u64,
        content: MessageContent,
        thread_ts: Option<Ts>,
    ) {
        let ctx = self.ctx();
        self.spawn("chat.scheduleMessage", async move {
            let created = ctx
                .backend
                .schedule_message(channel.clone(), post_at, content, thread_ts)
                .await?;
            ctx.events.emit(Event::MessageScheduled {
                channel: created.channel,
                scheduled_message_id: created.scheduled_message_id,
                post_at: created.post_at,
            });
            reload_scheduled_messages(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn load_scheduled_messages(&self) {
        let ctx = self.ctx();
        self.spawn("chat.scheduledMessages.list", async move {
            reload_scheduled_messages(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn delete_scheduled_message(
        &self,
        channel: ChannelId,
        scheduled_message_id: String,
    ) {
        let ctx = self.ctx();
        self.spawn("chat.deleteScheduledMessage", async move {
            ctx.backend
                .delete_scheduled_message(channel, scheduled_message_id)
                .await?;
            reload_scheduled_messages(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn fetch_cloud_drafts(&self) {
        let ctx = self.ctx();
        let cloud_drafts = Arc::clone(&self.cloud_drafts);
        let draft_sync_seq = Arc::clone(&self.draft_sync_seq);
        let draft_dirty_seq = Arc::clone(&self.draft_dirty_seq);
        let draft_pending_seq = Arc::clone(&self.draft_pending_seq);
        let draft_in_flight = Arc::clone(&self.draft_in_flight);
        self.spawn("drafts.list", async move {
            let start_seq = draft_sync_seq.load(Ordering::Acquire);
            let mut drafts = ctx.backend.drafts_list().await?;
            for draft in &mut drafts {
                draft.thread_ts = draft.thread_ts.take().filter(|ts| !ts.as_str().is_empty());
                if let Some(text) = crate::domain::mrkdwn::draft_from_blocks(&draft.blocks) {
                    draft.text = text;
                }
            }
            {
                let dirty = draft_dirty_seq
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let pending = draft_pending_seq
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let in_flight = draft_in_flight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let is_locally_modified = |key: &DraftKey| {
                    let dirty_seq = dirty.get(key).copied().unwrap_or(0);
                    let pending_seq = pending.get(key).copied().unwrap_or(0);
                    let active = in_flight.get(key).copied().unwrap_or(0);
                    dirty_seq > start_seq || pending_seq > start_seq || active > 0
                };
                let mut guard = cloud_drafts.lock().unwrap_or_else(PoisonError::into_inner);
                // Keep any target modified or queued by a concurrent `sync_draft` while
                // `drafts.list` was in flight so we never wipe a fresh DraftHandle or
                // resurrect a locally cleared/sent draft via `Event::CloudDrafts`.
                guard.retain(|key, _| is_locally_modified(key));
                drafts.retain(|d| {
                    let key = (d.channel.clone(), d.thread_ts.clone());
                    !is_locally_modified(&key)
                });
                for d in &drafts {
                    guard.insert((d.channel.clone(), d.thread_ts.clone()), d.handle());
                }
            }
            ctx.events.emit(Event::CloudDrafts(drafts));
            Ok(())
        });
    }

    pub(super) fn sync_draft(&self, channel: ChannelId, thread_ts: Option<Ts>, text: String) {
        let thread_ts = thread_ts.filter(|ts| !ts.as_str().is_empty());
        let key: DraftKey = (channel.clone(), thread_ts.clone());
        let ctx = self.ctx();
        let cloud_drafts = Arc::clone(&self.cloud_drafts);
        let draft_sync_seq = Arc::clone(&self.draft_sync_seq);
        let draft_dirty_seq = Arc::clone(&self.draft_dirty_seq);
        let draft_pending_seq = Arc::clone(&self.draft_pending_seq);
        let draft_locks = Arc::clone(&self.draft_locks);
        // Record our sequence number and in-flight count synchronously before spawning so a later
        // `sync_draft` for the same `(channel, thread_ts)` can never be overwritten or resurrected
        // by an older task waking up later on a multi-threaded executor, and `fetch_cloud_drafts`
        // protects in-flight writes without permanently blackholing completed no-op/failed syncs.
        let my_seq = self.draft_sync_seq.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut pending = self
                .draft_pending_seq
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.insert(key.clone(), my_seq);
        }
        {
            let mut active = self
                .draft_in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *active.entry(key.clone()).or_insert(0) += 1;
        }
        let in_flight_guard = DraftInFlightGuard {
            map: Arc::clone(&self.draft_in_flight),
            key: key.clone(),
        };
        let target_lock = {
            let mut locks = self
                .draft_locks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if locks.len() > DRAFT_LOCKS_PRUNE_THRESHOLD {
                locks.retain(|_, v| Arc::strong_count(v) > 1);
            }
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        self.spawn("drafts.sync", async move {
            let _in_flight = in_flight_guard;
            let _permit = target_lock.lock().await;
            let superseded = draft_pending_seq
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&key)
                .copied()
                .is_some_and(|latest| latest > my_seq);
            if superseded {
                drop(_permit);
                return Ok(());
            }
            let drafts = || cloud_drafts.lock().unwrap_or_else(PoisonError::into_inner);
            let mark_dirty = |target: &DraftKey| {
                let seq = draft_sync_seq.fetch_add(1, Ordering::AcqRel) + 1;
                draft_dirty_seq
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(target.clone(), seq);
            };
            // After a failed write the token may be stale (another device wrote the draft): the
            // next write looks the current one up instead.
            let forget_token = |target: &DraftKey| {
                if let Some(draft) = drafts().get_mut(target) {
                    draft.last_updated_ts = None;
                }
            };
            let existing: Option<DraftHandle> = drafts().get(&key).cloned();
            let result = if text.trim().is_empty() {
                if let Some(draft) = existing {
                    match ctx.backend.drafts_delete(draft).await {
                        Ok(()) => {
                            mark_dirty(&key);
                            drafts().remove(&key);
                            Ok(())
                        }
                        Err(ApiError::Slack(ref code)) if code == "draft_not_found" => {
                            tracing::debug!(
                                %channel,
                                ?thread_ts,
                                "drafts.delete failed with draft_not_found; evicting stale handle"
                            );
                            mark_dirty(&key);
                            drafts().remove(&key);
                            Ok(())
                        }
                        Err(e) if e.is_auth_expired() => Err(e),
                        Err(e) => {
                            tracing::debug!(%channel, ?thread_ts, %e, "drafts.delete failed");
                            forget_token(&key);
                            Ok(())
                        }
                    }
                } else {
                    Ok(())
                }
            } else {
                let candidates = candidate_custom_emoji(&text);
                let custom = if candidates.is_empty() {
                    HashSet::new()
                } else {
                    let ws = ctx.workspace.clone();
                    match with_store(&ctx.store, move |s| {
                        let mut known = HashSet::new();
                        for name in candidates {
                            if s.has_custom_emoji(
                                &ws,
                                &name,
                                crate::domain::emoji::is_standard_emoji,
                            )? {
                                known.insert(name);
                            }
                        }
                        Ok(known)
                    })
                    .await
                    {
                        Ok(known) => known,
                        Err(err) => {
                            tracing::debug!(%channel, ?thread_ts, %err, "custom emoji lookup for draft failed");
                            HashSet::new()
                        }
                    }
                };
                let dir = KnownEmojiDirectory { custom: &custom };
                let blocks = crate::domain::mrkdwn::message_content_from_mrkdwn(&text, &dir).blocks;
                if let Some(draft) = existing {
                    match ctx
                        .backend
                        .drafts_update_in_thread(
                            draft,
                            channel.clone(),
                            thread_ts.clone(),
                            blocks.clone(),
                        )
                        .await
                    {
                        Ok(updated) => {
                            mark_dirty(&key);
                            drafts().insert(key.clone(), updated);
                            Ok(())
                        }
                        Err(ApiError::Slack(ref code)) if code == "draft_not_found" => {
                            tracing::debug!(
                                %channel,
                                ?thread_ts,
                                "drafts.update failed with draft_not_found; evicting stale handle"
                            );
                            mark_dirty(&key);
                            drafts().remove(&key);
                            let superseded = draft_pending_seq
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .get(&key)
                                .copied()
                                .is_some_and(|latest| latest > my_seq);
                            if superseded {
                                Ok(())
                            } else {
                                match ctx
                                    .backend
                                    .drafts_create_in_thread(
                                        channel.clone(),
                                        thread_ts.clone(),
                                        blocks,
                                    )
                                    .await
                                {
                                    Ok(Some(created)) => {
                                        mark_dirty(&key);
                                        drafts().insert(key.clone(), created);
                                        Ok(())
                                    }
                                    Ok(None) => Ok(()),
                                    Err(e) if e.is_auth_expired() => Err(e),
                                    Err(e) => {
                                        tracing::debug!(
                                            %channel,
                                            ?thread_ts,
                                            %e,
                                            "drafts.create retry after draft_not_found failed"
                                        );
                                        Ok(())
                                    }
                                }
                            }
                        }
                        Err(e) if e.is_auth_expired() => Err(e),
                        Err(e) => {
                            tracing::debug!(%channel, ?thread_ts, %e, "drafts.update failed");
                            forget_token(&key);
                            Ok(())
                        }
                    }
                } else {
                    match ctx
                        .backend
                        .drafts_create_in_thread(channel.clone(), thread_ts.clone(), blocks)
                        .await
                    {
                        Ok(Some(created)) => {
                            mark_dirty(&key);
                            drafts().insert(key.clone(), created);
                            Ok(())
                        }
                        Ok(None) => Ok(()),
                        Err(e) if e.is_auth_expired() => Err(e),
                        Err(e) => {
                            tracing::debug!(%channel, ?thread_ts, %e, "drafts.create failed");
                            Ok(())
                        }
                    }
                }
            };
            drop(_permit);
            // Prune idle target locks when map grows large.
            {
                let mut locks = draft_locks.lock().unwrap_or_else(PoisonError::into_inner);
                if locks.len() > DRAFT_LOCKS_PRUNE_THRESHOLD {
                    locks.retain(|_, v| Arc::strong_count(v) > 1);
                }
            }
            Ok(result?)
        });
    }

    pub(super) fn save_item(&self, channel: ChannelId, ts: Ts, date_due: Option<u64>) {
        let ctx = self.ctx();
        self.spawn("saved.add", async move {
            match ctx
                .backend
                .saved_add(channel.clone(), ts.clone(), date_due)
                .await
            {
                Ok(()) => {}
                Err(ApiError::Slack(ref error))
                    if error == "already_saved" || error == "already_exists" =>
                {
                    if let Some(due) = date_due {
                        ctx.backend
                            .saved_update(channel, ts, None, Some(Some(due)))
                            .await?;
                    }
                }
                Err(e) => return Err(e.into()),
            }
            reload_saved(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn save_file(&self, file_id: String, date_due: Option<u64>) {
        let ctx = self.ctx();
        self.spawn("saved.add(file)", async move {
            match ctx.backend.save_file(file_id.clone(), date_due).await {
                Ok(()) => {}
                Err(ApiError::Slack(ref error))
                    if error == "already_saved" || error == "already_exists" =>
                {
                    if let Some(due) = date_due {
                        ctx.backend
                            .saved_update(
                                ChannelId::from(file_id.as_str()),
                                Ts::new(String::new()),
                                None,
                                Some(Some(due)),
                            )
                            .await?;
                    }
                }
                Err(e) => return Err(e.into()),
            }
            reload_saved(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn update_saved_item(
        &self,
        channel: ChannelId,
        ts: Ts,
        mark: Option<SavedMark>,
        date_due: Option<Option<u64>>,
    ) {
        let ctx = self.ctx();
        self.spawn("saved.update", async move {
            ctx.backend
                .saved_update(channel, ts, mark, date_due)
                .await?;
            reload_saved(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn delete_saved_item(&self, channel: ChannelId, ts: Ts) {
        let ctx = self.ctx();
        self.spawn("saved.delete", async move {
            ctx.backend.saved_delete(channel, ts).await?;
            reload_saved(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn clear_completed_saved(&self) {
        let ctx = self.ctx();
        self.spawn("saved.clearCompleted", async move {
            ctx.backend.saved_clear_completed().await?;
            reload_saved(&ctx.backend, &ctx.events).await
        });
    }
}

/// Post a message to Slack, store the echoed message locally, resolve unfurls, and emit
/// [`Event::StoreChanged`]. Shared by online [`Core::send_message`] and offline queue flushing;
/// a retry passes the `client_msg_id` of the message's first attempt (`None` mints one).
pub(super) async fn post_message_and_store<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
    content: MessageContent,
    thread_ts: Option<Ts>,
    broadcast: bool,
    client_msg_id: Option<String>,
) -> Result<(), CoreError> {
    let posted = ctx
        .backend
        .post_message(
            channel.clone(),
            content,
            thread_ts,
            broadcast,
            client_msg_id,
        )
        .await?;
    let target = if posted.channel.as_str().is_empty() {
        channel
    } else {
        posted.channel
    };
    if let Some(message) = posted.message {
        ctx.unfurls.resolve(std::slice::from_ref(&message));
        let store_target = target.clone();
        let ws = ctx.workspace.clone();
        match with_store(&ctx.store, move |s| {
            s.upsert_message(&ws, &store_target, &message)
        })
        .await
        {
            Ok(()) => {
                ctx.events.emit(Event::StoreChanged { channel: target });
            }
            Err(err) => {
                // Slack has already accepted the message: never fail delivery or trigger a
                // duplicate retry when local caching fails (RTM/history will mirror it).
                tracing::warn!(
                    channel = %target,
                    %err,
                    "message posted to Slack but local store upsert failed"
                );
            }
        }
    }
    Ok(())
}

/// Mark a conversation read on Slack and mirror `last_read` into the local store. Shared by
/// offline queue flushing (passing `allow_rewind = true` for queued Mark Unread rewinds).
pub(super) async fn mark_read_and_store<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
    ts: Ts,
    allow_rewind: bool,
) -> Result<(), CoreError> {
    ctx.backend.mark_read(channel.clone(), ts.clone()).await?;
    persist_mark_read(ctx, channel, ts, allow_rewind, None, None).await;
    Ok(())
}

async fn park_transient_offline_mutation<B: Backend>(
    offline_flush: &OfflineQueueFlush<B>,
    mutation: QueuedMutation,
) {
    let payload = serde_json::to_string(&mutation).unwrap_or_default();
    let ws = offline_flush.ctx.workspace.clone();
    let prune_target = mutation
        .superseded_message_variants()
        .map(|(ch, ts, variants)| (ch.clone(), ts.clone(), variants));
    match with_store(&offline_flush.ctx.store, move |s| {
        if let Some((ch, ts, variants)) = prune_target {
            s.replace_offline_message_mutation(&ws, &ch, &ts, variants, &payload)?;
        } else {
            s.enqueue_offline(&ws, &payload)?;
        }
        count_valid_offline_mutations(s, &ws)
    })
    .await
    {
        Ok(remaining) => {
            offline_flush
                .ctx
                .events
                .emit(Event::OfflineQueueChanged(remaining));
            offline_flush.retry.ensure_scheduled(offline_flush.clone());
        }
        Err(store_err) => {
            tracing::warn!(%store_err, "failed to park transient mutation in offline_queue");
        }
    }
}

async fn prune_superseded_offline_message_mutations<B: Backend>(
    offline_flush: &OfflineQueueFlush<B>,
    channel: ChannelId,
    ts: Ts,
    variants: &'static [&'static str],
    max_id: Option<i64>,
) {
    let Some(max_id) = max_id.filter(|id| *id > 0) else {
        return;
    };
    let retry_gen = offline_flush.retry.generation();
    let ws = offline_flush.ctx.workspace.clone();
    match with_store(&offline_flush.ctx.store, move |s| {
        let cleared =
            s.prune_offline_message_mutations(&ws, &channel, &ts, variants, Some(max_id))?;
        if cleared > 0 {
            Ok(Some(count_valid_offline_mutations(s, &ws)?))
        } else {
            Ok(None)
        }
    })
    .await
    {
        Ok(Some(remaining)) => {
            offline_flush
                .ctx
                .events
                .emit(Event::OfflineQueueChanged(remaining));
            if remaining == 0 {
                offline_flush.retry.reset_if_unchanged(retry_gen);
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, "failed to prune superseded offline message mutations");
        }
    }
}

fn clear_offline_read_markers_for_channel_in_store(
    store: &mut Store,
    ws: &TeamId,
    channel: &ChannelId,
    max_id: Option<i64>,
) -> crate::store::Result<Option<usize>> {
    let cleared = store.delete_offline_read_markers_for_channel(ws, channel, max_id)?;
    if cleared > 0 {
        Ok(Some(count_valid_offline_mutations(store, ws)?))
    } else {
        Ok(None)
    }
}

async fn persist_mark_read<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
    ts: Ts,
    allow_rewind: bool,
    clear_offline_max_id: Option<i64>,
    offline_retry: Option<&OfflineQueueRetry>,
) {
    let retry_gen = offline_retry.map(OfflineQueueRetry::generation);
    let ws = ctx.workspace.clone();
    match with_store(&ctx.store, move |s| {
        if allow_rewind {
            update_conversation_last_read(s, &ws, &channel, ts, None)?;
        } else {
            update_conversation_last_read_monotonic(s, &ws, &channel, ts)?;
        }
        if let Some(max_id) = clear_offline_max_id {
            clear_offline_read_markers_for_channel_in_store(s, &ws, &channel, Some(max_id))
        } else {
            Ok(None)
        }
    })
    .await
    {
        Ok(Some(remaining)) => {
            ctx.events.emit(Event::OfflineQueueChanged(remaining));
            if remaining == 0
                && let (Some(retry), Some(expected_gen)) = (offline_retry, retry_gen)
            {
                retry.reset_if_unchanged(expected_gen);
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(%err, "failed to persist last_read after conversations.mark");
        }
    }
}

async fn reload_bookmarks<B: Backend>(
    backend: &B,
    events: &Emitter,
    channel: ChannelId,
) -> Result<(), CoreError> {
    let bookmarks = backend.bookmarks(channel.clone()).await;
    answer_load(events, bookmarks, |bookmarks| Event::BookmarksLoaded {
        channel,
        bookmarks,
    })
}

async fn reload_scheduled_messages<B: Backend>(
    backend: &B,
    events: &Emitter,
) -> Result<(), CoreError> {
    let list = backend.scheduled_messages().await.map(|mut items| {
        for item in &mut items {
            // The composer's form (underline kept): the scheduled list renders it and "Send now"
            // re-posts it.
            if let Some(text) = crate::domain::mrkdwn::draft_from_blocks(&item.blocks) {
                item.text = text;
            }
        }
        items
    });
    answer_load(events, list, Event::ScheduledMessagesLoaded)
}

async fn reload_saved<B: Backend>(backend: &B, events: &Emitter) -> Result<(), CoreError> {
    let loaded = load_saved_items(backend, events).await;
    answer_load(events, loaded, Event::SavedLoaded)
}

/// Unique base shortcode names appearing in `text` that are not standard Slack emoji, so
/// `sync_draft` only queries the store for those specific candidates.
fn candidate_custom_emoji(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find(':') {
        rest = &rest[pos..];
        if let Some((_, code)) = crate::domain::mrkdwn::parse_shortcode(rest) {
            let base = crate::domain::emoji::base_name(&code);
            if !crate::domain::emoji::is_standard_emoji(base)
                && !out.iter().any(|existing| existing == base)
            {
                out.push(base.to_owned());
            }
        }
        rest = &rest[1..];
    }
    out
}

/// [`crate::domain::mrkdwn::Directory`] for draft writes: echoes raw IDs like `PlainDirectory`
/// while accepting only known standard Slack emoji and the workspace's resolved custom emoji.
struct KnownEmojiDirectory<'a> {
    custom: &'a HashSet<String>,
}

impl crate::domain::mrkdwn::Directory for KnownEmojiDirectory<'_> {
    fn mention(&self, id: &UserId) -> String {
        id.as_str().to_owned()
    }

    fn channel_name(&self, id: &ChannelId) -> String {
        id.as_str().to_owned()
    }

    fn emoji_text(&self, shortcode: &str) -> Option<String> {
        let base = crate::domain::emoji::base_name(shortcode);
        if crate::domain::emoji::is_standard_emoji(base) || self.custom.contains(base) {
            Some(format!(":{shortcode}:"))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ClientCounts, CloudDraft, ConversationCounts};
    use crate::client::regression_test_support::{
        RegressionBackend, new_core, next_event, wait_until,
    };
    use crate::types::Conversation;
    use crate::types::conversation::Latest;

    #[tokio::test]
    async fn empty_sync_draft_without_prior_handle_does_not_blackhole_fetch_cloud_drafts() {
        let backend = RegressionBackend::default();
        let c1 = ChannelId::from("C1");
        let (mut core, _store, mut rx) = new_core(backend.clone()).await;

        // 1. Dispatch SyncDraft(C1, "") with no prior cloud draft handle.
        core.handle(Command::Messaging(MessagingCommand::SyncDraft {
            channel: c1.clone(),
            text: String::new(),
        }))
        .await;
        wait_until(
            "empty SyncDraft finished and cleared in-flight counter",
            || {
                core.tasks.active_count() == 0
                    && !core
                        .draft_in_flight
                        .lock()
                        .expect("draft_in_flight lock")
                        .contains_key(&(c1.clone(), None))
            },
        )
        .await;

        // 2. Seed a remote draft for C1 and dispatch FetchCloudDrafts.
        backend.state.lock().unwrap().cloud_drafts.push(CloudDraft {
            id: "DrRemote1".into(),
            channel: c1.clone(),
            thread_ts: None,
            text: "from phone".into(),
            blocks: Vec::new(),
            updated_secs: Some(1_700_000_000),
            last_updated_ts: Some("100.0000000".into()),
        });
        core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
            .await;

        let Event::CloudDrafts(drafts) = next_event(&mut rx).await else {
            panic!("expected Event::CloudDrafts");
        };
        assert_eq!(
            drafts.len(),
            1,
            "C1 must not be blackholed after no-op empty SyncDraft"
        );
        assert_eq!(drafts[0].channel, c1);
        assert_eq!(drafts[0].text, "from phone");
        core.shutdown().await;
    }

    #[tokio::test]
    async fn thread_and_channel_cloud_drafts_sync_and_isolate_handles() {
        let backend = RegressionBackend::default();
        let c1 = ChannelId::from("C1");
        let t1 = Ts::from("1700000001.000100");
        let t2 = Ts::from("1700000002.000200");
        {
            let mut st = backend.state.lock().expect("regression state lock");
            st.cloud_drafts = vec![
                CloudDraft {
                    id: "DrChan".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    text: "channel draft".into(),
                    blocks: Vec::new(),
                    updated_secs: Some(100),
                    last_updated_ts: Some("100.0000000".into()),
                },
                CloudDraft {
                    id: "DrThread".into(),
                    channel: c1.clone(),
                    thread_ts: Some(t1.clone()),
                    text: "thread draft".into(),
                    blocks: Vec::new(),
                    updated_secs: Some(200),
                    last_updated_ts: Some("200.0000000".into()),
                },
            ];
        }
        let (mut core, _store, mut rx) = new_core(backend.clone()).await;

        // 1. FetchCloudDrafts delivers BOTH channel and thread drafts and seeds distinct handles.
        core.handle(Command::Messaging(MessagingCommand::FetchCloudDrafts))
            .await;
        let Event::CloudDrafts(drafts) = next_event(&mut rx).await else {
            panic!("expected Event::CloudDrafts");
        };
        assert_eq!(
            drafts.len(),
            2,
            "both channel and thread drafts must surface"
        );
        assert!(drafts.iter().any(|d| {
            d.id == "DrChan"
                && d.channel == c1
                && d.thread_ts.is_none()
                && d.text == "channel draft"
        }));
        assert!(drafts.iter().any(|d| {
            d.id == "DrThread"
                && d.channel == c1
                && d.thread_ts.as_ref() == Some(&t1)
                && d.text == "thread draft"
        }));
        {
            let handles = core.cloud_drafts.lock().expect("cloud_drafts lock");
            assert_eq!(
                handles.get(&(c1.clone(), None)).map(|h| h.id.as_str()),
                Some("DrChan")
            );
            assert_eq!(
                handles
                    .get(&(c1.clone(), Some(t1.clone())))
                    .map(|h| h.id.as_str()),
                Some("DrThread")
            );
        }

        // 2. SyncThreadDraft updates DrThread via drafts_update_in_thread without touching DrChan.
        core.handle(Command::Messaging(MessagingCommand::SyncThreadDraft {
            channel: c1.clone(),
            thread_ts: t1.clone(),
            text: "thread draft edited".into(),
        }))
        .await;
        wait_until("thread draft update finished", || {
            core.tasks.active_count() == 0
                && backend
                    .state
                    .lock()
                    .expect("regression state lock")
                    .draft_updates
                    .len()
                    == 1
        })
        .await;
        {
            let st = backend.state.lock().expect("regression state lock");
            let (handle, ch, ts, _blocks) = &st.draft_updates[0];
            assert_eq!(handle.id, "DrThread");
            assert_eq!(handle.last_updated_ts.as_deref(), Some("200.0000000"));
            assert_eq!(ch, &c1);
            assert_eq!(ts.as_ref(), Some(&t1));
        }
        {
            let handles = core.cloud_drafts.lock().expect("cloud_drafts lock");
            assert_eq!(
                handles.get(&(c1.clone(), None)),
                Some(&DraftHandle {
                    id: "DrChan".into(),
                    last_updated_ts: Some("100.0000000".into()),
                }),
                "channel handle must remain untouched by SyncThreadDraft"
            );
            assert_eq!(
                handles
                    .get(&(c1.clone(), Some(t1.clone())))
                    .and_then(|h| h.last_updated_ts.as_deref()),
                Some("1.5000000")
            );
        }

        // 3. Channel SyncDraft updates DrChan with thread_ts=None without colliding with DrThread.
        core.handle(Command::Messaging(MessagingCommand::SyncDraft {
            channel: c1.clone(),
            text: "channel draft edited".into(),
        }))
        .await;
        wait_until("channel draft update finished", || {
            core.tasks.active_count() == 0
                && backend
                    .state
                    .lock()
                    .expect("regression state lock")
                    .draft_updates
                    .len()
                    == 2
        })
        .await;
        {
            let st = backend.state.lock().expect("regression state lock");
            let (handle, ch, ts, _blocks) = &st.draft_updates[1];
            assert_eq!(handle.id, "DrChan");
            assert_eq!(ch, &c1);
            assert_eq!(*ts, None);
        }

        // 4. SyncThreadDraft on a brand-new thread calls drafts_create_in_thread with Some(t2).
        core.handle(Command::Messaging(MessagingCommand::SyncThreadDraft {
            channel: c1.clone(),
            thread_ts: t2.clone(),
            text: "new thread draft".into(),
        }))
        .await;
        wait_until("new thread draft created", || {
            core.tasks.active_count() == 0
                && backend
                    .state
                    .lock()
                    .expect("regression state lock")
                    .draft_creates
                    .len()
                    == 1
        })
        .await;
        {
            let st = backend.state.lock().expect("regression state lock");
            assert_eq!(st.draft_creates[0].0, c1);
            assert_eq!(st.draft_creates[0].1.as_ref(), Some(&t2));
        }

        // 5. Clearing (C1, Some(T1)) deletes only DrThread; (C1, None) and (C1, Some(T2)) stay.
        core.handle(Command::Messaging(MessagingCommand::SyncThreadDraft {
            channel: c1.clone(),
            thread_ts: t1.clone(),
            text: String::new(),
        }))
        .await;
        wait_until("thread draft deleted", || {
            core.tasks.active_count() == 0
                && backend
                    .state
                    .lock()
                    .expect("regression state lock")
                    .draft_deletes
                    .len()
                    == 1
        })
        .await;
        {
            let st = backend.state.lock().expect("regression state lock");
            assert_eq!(st.draft_deletes[0].id, "DrThread");
        }
        {
            let handles = core.cloud_drafts.lock().expect("cloud_drafts lock");
            assert!(handles.contains_key(&(c1.clone(), None)));
            assert!(!handles.contains_key(&(c1.clone(), Some(t1))));
            assert!(handles.contains_key(&(c1, Some(t2))));
        }

        core.shutdown().await;
    }

    #[tokio::test]
    async fn online_mark_read_rewinds_last_read_and_clears_zero_unread_count() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        store
            .lock()
            .unwrap()
            .upsert_conversation(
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

        core.handle(Command::Messaging(MessagingCommand::MarkUnread {
            channel: c1.clone(),
            ts: Ts::from("1700000049.000100"),
        }))
        .await;
        wait_until("online Mark Unread persisted to SQLite", || {
            store
                .lock()
                .unwrap()
                .conversation(&ws, &c1)
                .unwrap()
                .and_then(|c| c.last_read)
                == Some(Ts::from("1700000049.000100"))
        })
        .await;

        let conv = store
            .lock()
            .unwrap()
            .conversation(&ws, &c1)
            .unwrap()
            .unwrap();
        assert_eq!(conv.last_read, Some(Ts::from("1700000049.000100")));
        assert_eq!(conv.unread_count_display, None);
        assert_eq!(
            backend.state.lock().unwrap().mark_calls,
            vec![(c1, Ts::from("1700000049.000100"))]
        );
        core.shutdown().await;
    }

    #[tokio::test]
    async fn save_file_already_saved_with_due_date_calls_saved_update() {
        let backend = RegressionBackend::default();
        backend.state.lock().unwrap().save_file_error = Some("already_saved".into());
        let (mut core, _store, mut rx) = new_core(backend.clone()).await;

        core.handle(Command::Messaging(MessagingCommand::SaveFile {
            file_id: "F42".into(),
            date_due: Some(1_700_009_999),
        }))
        .await;
        assert!(matches!(
            next_event(&mut rx).await,
            Event::SavedLoaded(Ok(_))
        ));

        {
            let st = backend.state.lock().unwrap();
            assert_eq!(
                st.save_file_calls,
                vec![("F42".into(), Some(1_700_009_999))]
            );
            assert_eq!(
                st.saved_update_calls,
                vec![(
                    ChannelId::from("F42"),
                    Ts::new(String::new()),
                    None,
                    Some(Some(1_700_009_999))
                )]
            );
        }
        core.shutdown().await;
    }

    #[tokio::test]
    async fn reaction_queues_behind_active_outbox_reaction_in_fifo_order() {
        let backend = RegressionBackend::default();
        let gate = Arc::new(tokio::sync::Notify::new());
        {
            let mut st = backend.state.lock().unwrap();
            st.fail_next_add_reaction_transient = true;
            st.reaction_gate = Some(Arc::clone(&gate));
        }
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let ts = Ts::from("1700000010.000100");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        // 1. AddReaction fails transiently and parks in outbox as Pending.
        core.handle(Command::Messaging(MessagingCommand::AddReaction {
            channel: c1.clone(),
            ts: ts.clone(),
            name: "thumbsup".into(),
        }))
        .await;
        wait_until("transient AddReaction parked in outbox", || {
            store.lock().unwrap().list_outbox(&ws).unwrap().len() == 1
        })
        .await;

        // 2. RemoveReaction for the same target must queue behind the parked AddReaction instead
        //    of overtaking it over HTTP.
        core.handle(Command::Messaging(MessagingCommand::RemoveReaction {
            channel: c1.clone(),
            ts: ts.clone(),
            name: "thumbsup".into(),
        }))
        .await;
        wait_until("RemoveReaction queued behind AddReaction", || {
            store.lock().unwrap().list_outbox(&ws).unwrap().len() == 2
        })
        .await;
        assert!(
            backend.state.lock().unwrap().reaction_events.is_empty(),
            "RemoveReaction must not overtake the pending AddReaction"
        );

        // Release the gate on AddReaction: AddReaction finishes first, then RemoveReaction.
        gate.notify_one();
        wait_until("both reactions delivered in FIFO order", || {
            backend.state.lock().unwrap().reaction_events.len() == 2
                && store.lock().unwrap().list_outbox(&ws).unwrap().is_empty()
        })
        .await;
        let events = backend.state.lock().unwrap().reaction_events.clone();
        assert_eq!(
            events,
            vec![
                ("add", c1.clone(), ts.clone(), "thumbsup".to_owned()),
                ("remove", c1, ts, "thumbsup".to_owned()),
            ]
        );
        core.shutdown().await;
    }

    #[tokio::test]
    async fn mark_all_read_persists_cleared_unreads_and_last_read_to_sqlite() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let d1 = ChannelId::from("D1");
        backend.state.lock().unwrap().counts = ClientCounts {
            channels: vec![ConversationCounts {
                id: c1.clone(),
                last_read: Some(Ts::from("1700000500.000100")),
                latest: Some(Ts::from("1700000500.000100")),
                mention_count: 0,
                dm_count: 0,
                has_unreads: false,
                ..Default::default()
            }],
            ims: vec![ConversationCounts {
                id: d1.clone(),
                last_read: Some(Ts::from("1700000600.000100")),
                latest: Some(Ts::from("1700000600.000100")),
                mention_count: 0,
                dm_count: 0,
                has_unreads: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let (mut core, store, mut rx) = new_core(backend.clone()).await;

        {
            let mut s = store.lock().unwrap();
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000500.000100"))),
                    unread_count_display: Some(4),
                    ..Default::default()
                },
            )
            .unwrap();
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: d1.clone(),
                    last_read: Some(Ts::from("1700000200.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000600.000100"))),
                    unread_count_display: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
        }

        core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
            .await;
        match next_event(&mut rx).await {
            Event::Conversations(ids) => {
                assert!(ids.contains(&c1));
                assert!(ids.contains(&d1));
            }
            other => panic!("expected Event::Conversations, got {other:?}"),
        }
        assert!(matches!(next_event(&mut rx).await, Event::Counts(_)));

        let stored_c1 = store
            .lock()
            .unwrap()
            .conversation(&ws, &c1)
            .unwrap()
            .unwrap();
        assert_eq!(stored_c1.last_read, Some(Ts::from("1700000500.000100")));
        assert_eq!(stored_c1.unread_count_display, Some(0));

        let stored_d1 = store
            .lock()
            .unwrap()
            .conversation(&ws, &d1)
            .unwrap()
            .unwrap();
        assert_eq!(stored_d1.last_read, Some(Ts::from("1700000600.000100")));
        assert_eq!(stored_d1.unread_count_display, Some(0));
        assert_eq!(backend.state.lock().unwrap().mark_all_read_calls, 1);
        core.shutdown().await;
    }

    #[tokio::test]
    async fn forward_mark_read_queued_behind_sections_order_does_not_rewind_newer_rtm_mark() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let t100 = Ts::from("1700000100.000100");
        let t200 = Ts::from("1700000200.000100");
        let t250 = Ts::from("1700000250.000100");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        store
            .lock()
            .unwrap()
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    last_read: Some(t100),
                    latest: Some(Latest::Ts(t250.clone())),
                    unread_count_display: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();

        // Hold `sections_order` so the forward `MarkRead(C1, T200)` queues behind an earlier write.
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        *core.sections_order.lock().unwrap() = Some(gate_rx);

        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: c1.clone(),
            ts: t200,
        }))
        .await;

        // While `MarkRead(C1, T200)` is queued, RTM `channel_marked(C1, T250)` advances SQLite.
        let rtm_marked: SlackEvent = serde_json::from_str(
            r#"{"type":"channel_marked","channel":"C1","ts":"1700000250.000100","unread_count_display":0}"#,
        )
        .unwrap();
        core.on_rtm(RtmEvent::Event(rtm_marked)).await;
        assert_eq!(
            store
                .lock()
                .unwrap()
                .conversation(&ws, &c1)
                .unwrap()
                .unwrap()
                .last_read,
            Some(t250.clone())
        );

        // Release `sections_order`: forward `MarkRead(C1, T200)` must NOT rewind Slack or SQLite.
        let _ = gate_tx.send(());
        wait_until("queued MarkRead finished", || {
            core.tasks.active_count() == 0
        })
        .await;

        assert!(
            backend.state.lock().unwrap().mark_calls.is_empty(),
            "stale forward MarkRead behind sections_order must not call Slack"
        );
        let conv = store
            .lock()
            .unwrap()
            .conversation(&ws, &c1)
            .unwrap()
            .unwrap();
        assert_eq!(conv.last_read, Some(t250));
        assert_eq!(conv.unread_count_display, Some(0));
        core.shutdown().await;
    }

    #[tokio::test]
    async fn mark_all_read_keeps_unread_display_none_for_zero_mention_still_unread_channel() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c_unread = ChannelId::from("C_UNREAD");
        let c_mentions = ChannelId::from("C_MENTIONS");
        let c_read = ChannelId::from("C_READ");
        backend.state.lock().unwrap().counts = ClientCounts {
            channels: vec![
                ConversationCounts {
                    id: c_unread.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Ts::from("1700000200.000100")),
                    mention_count: 0,
                    dm_count: 0,
                    has_unreads: true,
                    ..Default::default()
                },
                ConversationCounts {
                    id: c_mentions.clone(),
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Ts::from("1700000200.000100")),
                    mention_count: 3,
                    dm_count: 0,
                    has_unreads: true,
                    ..Default::default()
                },
                ConversationCounts {
                    id: c_read.clone(),
                    last_read: Some(Ts::from("1700000200.000100")),
                    latest: Some(Ts::from("1700000200.000100")),
                    mention_count: 0,
                    dm_count: 0,
                    has_unreads: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (mut core, store, mut rx) = new_core(backend.clone()).await;

        {
            let mut s = store.lock().unwrap();
            for ch in [&c_unread, &c_mentions, &c_read] {
                s.upsert_conversation(
                    &ws,
                    &Conversation {
                        id: ch.clone(),
                        last_read: Some(Ts::from("1700000050.000100")),
                        latest: Some(Latest::Ts(Ts::from("1700000200.000100"))),
                        unread_count_display: Some(5),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
        }

        core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
            .await;
        match next_event(&mut rx).await {
            Event::Conversations(ids) => {
                assert!(ids.contains(&c_unread));
                assert!(ids.contains(&c_mentions));
                assert!(ids.contains(&c_read));
            }
            other => panic!("expected Event::Conversations, got {other:?}"),
        }
        assert!(matches!(next_event(&mut rx).await, Event::Counts(_)));

        {
            let s = store.lock().unwrap();
            let stored_unread = s.conversation(&ws, &c_unread).unwrap().unwrap();
            assert_eq!(
                stored_unread.unread_count_display, None,
                "still-unread channel with 0 mentions must store unread_count_display = None"
            );
            let stored_mentions = s.conversation(&ws, &c_mentions).unwrap().unwrap();
            assert_eq!(stored_mentions.unread_count_display, Some(3));
            let stored_read = s.conversation(&ws, &c_read).unwrap().unwrap();
            assert_eq!(stored_read.unread_count_display, Some(0));
        }
        core.shutdown().await;
    }

    #[derive(Clone, Default)]
    struct GatedMarkBackend {
        inner: crate::client::tests::FakeBackend,
        mark_calls: Arc<Mutex<Vec<(ChannelId, Ts)>>>,
        first_mark_entered: Arc<tokio::sync::Notify>,
        first_mark_release: Arc<tokio::sync::Notify>,
        gate_first_mark: Arc<AtomicBool>,
        mark_all_entered: Arc<tokio::sync::Notify>,
        mark_all_release: Arc<tokio::sync::Notify>,
        gate_mark_all: Arc<AtomicBool>,
    }

    impl crate::backend::WorkspaceBackend for GatedMarkBackend {
        async fn user_boot(&self) -> crate::api::Result<crate::api::UserBoot> {
            self.inner.user_boot().await
        }
        async fn counts(&self) -> crate::api::Result<ClientCounts> {
            Ok(ClientCounts::default())
        }
        async fn users(&self) -> crate::api::Result<Vec<crate::types::User>> {
            self.inner.users().await
        }
        async fn channel_sections(&self) -> crate::api::Result<Vec<crate::types::ChannelSection>> {
            self.inner.channel_sections().await
        }
        async fn custom_emoji(&self) -> crate::api::Result<HashMap<String, String>> {
            self.inner.custom_emoji().await
        }
        async fn dm_list(&self) -> crate::api::Result<Vec<Conversation>> {
            self.inner.dm_list().await
        }
        async fn channel_memberships(&self) -> crate::api::Result<Vec<Conversation>> {
            self.inner.channel_memberships().await
        }
        async fn team_info(&self, team: TeamId) -> crate::api::Result<crate::types::Team> {
            self.inner.team_info(team).await
        }
    }

    impl crate::backend::MessagingBackend for GatedMarkBackend {
        async fn history_page(
            &self,
            channel: ChannelId,
            latest: Option<Ts>,
            cursor: Option<String>,
        ) -> crate::api::Result<crate::api::Page<Message>> {
            self.inner.history_page(channel, latest, cursor).await
        }
        async fn replies_page(
            &self,
            channel: ChannelId,
            thread_ts: Ts,
            cursor: Option<String>,
        ) -> crate::api::Result<crate::api::Page<Message>> {
            self.inner.replies_page(channel, thread_ts, cursor).await
        }
        async fn messages_list(
            &self,
            ids: Vec<(ChannelId, Vec<Ts>)>,
        ) -> crate::api::Result<HashMap<ChannelId, Vec<Message>>> {
            self.inner.messages_list(ids).await
        }
        async fn latest_message(&self, channel: ChannelId) -> crate::api::Result<Option<Message>> {
            self.inner.latest_message(channel).await
        }
        async fn recent_history(
            &self,
            channel: ChannelId,
            limit: u32,
        ) -> crate::api::Result<Vec<Message>> {
            self.inner.recent_history(channel, limit).await
        }
        async fn post_message(
            &self,
            channel: ChannelId,
            content: MessageContent,
            thread_ts: Option<Ts>,
            broadcast: bool,
            client_msg_id: Option<String>,
        ) -> crate::api::Result<crate::api::PostedMessage> {
            self.inner
                .post_message(channel, content, thread_ts, broadcast, client_msg_id)
                .await
        }
        async fn add_reaction(
            &self,
            channel: ChannelId,
            ts: Ts,
            name: String,
        ) -> crate::api::Result<()> {
            self.inner.add_reaction(channel, ts, name).await
        }
        async fn remove_reaction(
            &self,
            channel: ChannelId,
            ts: Ts,
            name: String,
        ) -> crate::api::Result<()> {
            self.inner.remove_reaction(channel, ts, name).await
        }
        async fn threads_view(&self) -> crate::api::Result<crate::api::ThreadsView> {
            self.inner.threads_view().await
        }
        async fn activity_feed(
            &self,
            cursor: Option<String>,
            filter: crate::api::ActivityFeedFilter,
        ) -> crate::api::Result<crate::api::ActivityFeed> {
            self.inner.activity_feed(cursor, filter).await
        }
        async fn activity_mark_read(&self, entries: Vec<ActivityEntry>) -> crate::api::Result<()> {
            self.inner.activity_mark_read(entries).await
        }
        async fn activity_mark_unread(
            &self,
            entries: Vec<ActivityEntry>,
        ) -> crate::api::Result<()> {
            self.inner.activity_mark_unread(entries).await
        }
        async fn activity_archive(&self, entries: Vec<ActivityEntry>) -> crate::api::Result<()> {
            self.inner.activity_archive(entries).await
        }
        async fn mark_read(&self, channel: ChannelId, ts: Ts) -> crate::api::Result<()> {
            {
                self.mark_calls
                    .lock()
                    .expect("mark_calls lock")
                    .push((channel, ts));
            }
            if self.gate_first_mark.swap(false, Ordering::AcqRel) {
                self.first_mark_entered.notify_one();
                self.first_mark_release.notified().await;
            }
            Ok(())
        }
        async fn mark_thread_read(
            &self,
            channel: ChannelId,
            thread_ts: Ts,
            ts: Ts,
        ) -> crate::api::Result<()> {
            self.inner.mark_thread_read(channel, thread_ts, ts).await
        }
        async fn mark_all_read(&self) -> crate::api::Result<()> {
            if self.gate_mark_all.swap(false, Ordering::AcqRel) {
                self.mark_all_entered.notify_one();
                self.mark_all_release.notified().await;
            }
            Ok(())
        }
        async fn set_thread_subscribed(
            &self,
            channel: ChannelId,
            thread_ts: Ts,
            last_read: Ts,
            subscribed: bool,
        ) -> crate::api::Result<()> {
            self.inner
                .set_thread_subscribed(channel, thread_ts, last_read, subscribed)
                .await
        }
        async fn pins(
            &self,
            channel: ChannelId,
        ) -> crate::api::Result<Vec<crate::api::PinnedItem>> {
            self.inner.pins(channel).await
        }
        async fn set_pinned(
            &self,
            channel: ChannelId,
            ts: Ts,
            pinned: bool,
        ) -> crate::api::Result<()> {
            self.inner.set_pinned(channel, ts, pinned).await
        }
        async fn bookmarks(
            &self,
            channel: ChannelId,
        ) -> crate::api::Result<Vec<crate::api::ChannelBookmark>> {
            self.inner.bookmarks(channel).await
        }
        async fn add_bookmark(
            &self,
            channel: ChannelId,
            title: String,
            url: String,
        ) -> crate::api::Result<()> {
            self.inner.add_bookmark(channel, title, url).await
        }
        async fn schedule_message(
            &self,
            channel: ChannelId,
            post_at: u64,
            content: MessageContent,
            thread_ts: Option<Ts>,
        ) -> crate::api::Result<crate::api::ScheduledMessageCreated> {
            self.inner
                .schedule_message(channel, post_at, content, thread_ts)
                .await
        }
        async fn scheduled_messages(
            &self,
        ) -> crate::api::Result<Vec<crate::api::ScheduledMessage>> {
            self.inner.scheduled_messages().await
        }
        async fn delete_scheduled_message(
            &self,
            channel: ChannelId,
            scheduled_message_id: String,
        ) -> crate::api::Result<()> {
            self.inner
                .delete_scheduled_message(channel, scheduled_message_id)
                .await
        }
        async fn drafts_list(&self) -> crate::api::Result<Vec<CloudDraft>> {
            self.inner.drafts_list().await
        }
        async fn saved_list(
            &self,
            filter: &'static str,
        ) -> crate::api::Result<Vec<crate::api::SavedItem>> {
            self.inner.saved_list(filter).await
        }
    }

    impl crate::backend::ChannelsBackend for GatedMarkBackend {
        async fn conversation_info(&self, channel: ChannelId) -> crate::api::Result<Conversation> {
            self.inner.conversation_info(channel).await
        }
        async fn conversation_members(
            &self,
            channel: ChannelId,
        ) -> crate::api::Result<Vec<UserId>> {
            self.inner.conversation_members(channel).await
        }
        async fn leave_conversation(&self, channel: ChannelId) -> crate::api::Result<()> {
            self.inner.leave_conversation(channel).await
        }
        async fn move_channel(
            &self,
            insert: Option<(String, ChannelId)>,
            remove: Option<(String, ChannelId)>,
        ) -> crate::api::Result<()> {
            self.inner.move_channel(insert, remove).await
        }
        async fn join_conversation(&self, channel: ChannelId) -> crate::api::Result<Conversation> {
            self.inner.join_conversation(channel).await
        }
        async fn set_topic(
            &self,
            channel: ChannelId,
            topic: String,
        ) -> crate::api::Result<Conversation> {
            self.inner.set_topic(channel, topic).await
        }
        async fn set_purpose(
            &self,
            channel: ChannelId,
            purpose: String,
        ) -> crate::api::Result<Conversation> {
            self.inner.set_purpose(channel, purpose).await
        }
        async fn channel_managers(&self, channel: ChannelId) -> crate::api::Result<Vec<UserId>> {
            self.inner.channel_managers(channel).await
        }
        async fn open_dm(&self, users: Vec<UserId>) -> crate::api::Result<Conversation> {
            self.inner.open_dm(users).await
        }
        async fn create_section(
            &self,
            name: String,
        ) -> crate::api::Result<crate::api::SectionCreated> {
            self.inner.create_section(name).await
        }
        async fn rename_section(
            &self,
            section: String,
            name: String,
            emoji: String,
        ) -> crate::api::Result<()> {
            self.inner.rename_section(section, name, emoji).await
        }
        async fn delete_section(&self, section: String) -> crate::api::Result<()> {
            self.inner.delete_section(section).await
        }
        async fn set_starred(&self, channel: ChannelId, starred: bool) -> crate::api::Result<()> {
            self.inner.set_starred(channel, starred).await
        }
        async fn create_channel(
            &self,
            name: String,
            is_private: bool,
        ) -> crate::api::Result<Conversation> {
            self.inner.create_channel(name, is_private).await
        }
    }

    impl crate::backend::UsersBackend for GatedMarkBackend {
        async fn user_info(&self, user: UserId) -> crate::api::Result<crate::types::User> {
            self.inner.user_info(user).await
        }
        async fn user_presence(
            &self,
            user: UserId,
        ) -> crate::api::Result<crate::types::UserPresence> {
            self.inner.user_presence(user).await
        }
        async fn set_notification_pref(
            &self,
            channel: ChannelId,
            name: &'static str,
            value: &'static str,
        ) -> crate::api::Result<()> {
            self.inner.set_notification_pref(channel, name, value).await
        }
        async fn dnd_info(&self, user: UserId) -> crate::api::Result<crate::types::DndStatus> {
            self.inner.dnd_info(user).await
        }
        async fn self_dnd_info(&self) -> crate::api::Result<crate::types::DndStatus> {
            self.inner.self_dnd_info().await
        }
        async fn set_dnd_snooze(
            &self,
            minutes: u32,
        ) -> crate::api::Result<crate::types::DndStatus> {
            self.inner.set_dnd_snooze(minutes).await
        }
        async fn end_dnd_snooze(&self) -> crate::api::Result<crate::types::DndStatus> {
            self.inner.end_dnd_snooze().await
        }
    }

    impl crate::backend::FilesBackend for GatedMarkBackend {
        async fn files(
            &self,
            filter: crate::api::FilesFilter,
        ) -> crate::api::Result<Vec<crate::types::File>> {
            self.inner.files(filter).await
        }
        async fn upload_files(
            &self,
            channel: ChannelId,
            thread_ts: Option<Ts>,
            content: Option<MessageContent>,
            files: Vec<crate::api::UploadFile>,
        ) -> crate::api::Result<Vec<crate::types::File>> {
            self.inner
                .upload_files(channel, thread_ts, content, files)
                .await
        }
    }

    impl crate::backend::CollabBackend for GatedMarkBackend {
        async fn create_canvas(&self, channel: ChannelId) -> crate::api::Result<String> {
            self.inner.create_canvas(channel).await
        }
    }

    impl crate::backend::HuddleBackend for GatedMarkBackend {}

    #[tokio::test]
    async fn superseded_in_flight_mark_unread_persists_rewind_so_queued_mark_read_still_runs() {
        let backend = GatedMarkBackend::default();
        backend.gate_first_mark.store(true, Ordering::Release);
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let t50 = Ts::from("1700000050.000100");
        let t200 = Ts::from("1700000200.000100");
        let (store, events, _rx) = crate::client::tests::fake_core_parts();
        let (media_tx, _media_rx) = futures::channel::mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
        let mut core = Core::new(
            backend.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        {
            store
                .lock()
                .expect("store lock")
                .upsert_conversation(
                    &ws,
                    &Conversation {
                        id: c1.clone(),
                        last_read: Some(t200.clone()),
                        latest: Some(Latest::Ts(t200.clone())),
                        unread_count_display: Some(0),
                        ..Default::default()
                    },
                )
                .expect("seed conversation");
        }

        // 1. Dispatch MarkUnread(C1, T50) and pause while its HTTP call is in flight.
        core.handle(Command::Messaging(MessagingCommand::MarkUnread {
            channel: c1.clone(),
            ts: t50.clone(),
        }))
        .await;
        backend.first_mark_entered.notified().await;

        // 2. Immediately queue MarkRead(C1, T200) behind it on `sections_order`, superseding it.
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: c1.clone(),
            ts: t200.clone(),
        }))
        .await;

        // 3. Release MarkUnread(C1, T50): even though superseded, Slack already committed T50, so
        //    local SQLite must record T50 so the queued MarkRead(C1, T200) does NOT short-circuit.
        backend.first_mark_release.notify_one();
        wait_until("both MarkUnread and queued MarkRead finished", || {
            core.tasks.active_count() == 0
        })
        .await;

        {
            let calls = backend.mark_calls.lock().expect("mark_calls lock");
            assert_eq!(
                *calls,
                vec![(c1.clone(), t50), (c1.clone(), t200.clone())],
                "queued MarkRead(C1, T200) must still be sent to Slack after MarkUnread(C1, T50)"
            );
        }
        {
            let s = store.lock().expect("store lock");
            let conv = s
                .conversation(&ws, &c1)
                .expect("read conv")
                .expect("conv exists");
            assert_eq!(
                conv.last_read,
                Some(t200),
                "conversation must finish read at T200, not stuck rewound at T50"
            );
        }
        core.shutdown().await;
    }

    #[tokio::test]
    async fn in_flight_online_mark_all_read_preserves_newer_offline_mark_unread() {
        let backend = GatedMarkBackend::default();
        backend.gate_mark_all.store(true, Ordering::Release);
        let ws = TeamId::from("T1");
        let c1 = ChannelId::from("C1");
        let t50 = Ts::from("1700000050.000100");
        let t200 = Ts::from("1700000200.000100");
        let (store, events, mut rx) = crate::client::tests::fake_core_parts();
        let (media_tx, _media_rx) = futures::channel::mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY);
        let mut core = Core::new(
            backend.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        let old_offline_id = {
            let mut s = store.lock().expect("store lock");
            s.upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    last_read: Some(t200.clone()),
                    latest: Some(Latest::Ts(t200)),
                    unread_count_display: Some(0),
                    ..Default::default()
                },
            )
            .expect("seed conv");
            s.enqueue_offline(&ws, r#"{"MarkRead":{"channel":"C2","ts":"10.0"}}"#)
                .expect("seed older offline marker")
        };

        // 1. Start online MarkAllRead and hold it inside `mark_all_read`.
        core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
            .await;
        backend.mark_all_entered.notified().await;

        // 2. While MarkAllRead is in flight, go offline and queue a NEWER MarkUnread(C1, T50).
        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "offline".into(),
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::MarkUnread {
            channel: c1.clone(),
            ts: t50,
        }))
        .await;

        // 3. Release MarkAllRead: it may delete the older C2 offline row, but MUST NOT delete the
        //    newer C1 MarkUnread row queued after MarkAllRead started.
        backend.mark_all_release.notify_one();
        loop {
            if matches!(next_event(&mut rx).await, Event::Counts(_)) {
                break;
            }
        }

        {
            let s = store.lock().expect("store lock");
            assert!(
                !s.offline_exists(&ws, old_offline_id)
                    .expect("check old row deleted"),
                "older offline row captured before MarkAllRead must be deleted"
            );
            let rows = s.list_offline(&ws).expect("list offline");
            assert_eq!(
                rows.len(),
                1,
                "newer offline MarkUnread queued while MarkAllRead was in flight must survive"
            );
            assert!(rows[0].1.contains("MarkUnread"));
            assert!(rows[0].1.contains("C1"));
        }
        core.shutdown().await;
    }

    #[tokio::test]
    async fn post_message_and_store_uses_canonical_posted_channel_for_send_and_outbox_flush() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let input_user = ChannelId::from("U123");
        let canonical_dm = ChannelId::from("D999");
        backend
            .state
            .lock()
            .expect("backend lock")
            .post_message_channel_override = Some(canonical_dm.clone());

        let (mut core, store, mut rx) = new_core(backend.clone()).await;

        // 1. Direct online SendMessage to "U123" must store & announce under canonical "D999".
        core.handle(Command::Messaging(MessagingCommand::SendMessage {
            channel: input_user.clone(),
            content: MessageContent::plain("direct dm"),
            thread_ts: None,
            broadcast: false,
        }))
        .await;
        assert_eq!(
            next_event(&mut rx).await,
            Event::StoreChanged {
                channel: canonical_dm.clone()
            }
        );
        {
            let s = store.lock().expect("store lock");
            let dm_msgs = s
                .channel_history(&ws, &canonical_dm, None, 10)
                .expect("read canonical dm messages");
            assert_eq!(dm_msgs.len(), 1);
            assert_eq!(dm_msgs[0].message.text, "direct dm");
            assert!(
                s.channel_history(&ws, &input_user, None, 10)
                    .expect("read raw user channel")
                    .is_empty(),
                "message must not be stored under raw user id U123"
            );
        }

        // 2. Offline SendMessage queued to outbox and flushed on reconnect must also store &
        //    announce under canonical "D999".
        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "offline".into(),
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::SendMessage {
            channel: input_user.clone(),
            content: MessageContent::plain("outbox dm"),
            thread_ts: None,
            broadcast: false,
        }))
        .await;
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;

        loop {
            if let Event::StoreChanged { channel } = next_event(&mut rx).await {
                assert_eq!(
                    channel, canonical_dm,
                    "outbox flush must emit StoreChanged for canonical channel D999"
                );
                break;
            }
        }
        wait_until("outbox flushed", || {
            store
                .lock()
                .expect("store lock")
                .list_outbox(&ws)
                .expect("list outbox")
                .is_empty()
        })
        .await;
        {
            let s = store.lock().expect("store lock");
            let dm_msgs = s
                .channel_history(&ws, &canonical_dm, None, 10)
                .expect("read canonical dm messages");
            assert_eq!(dm_msgs.len(), 2);
            assert!(dm_msgs.iter().any(|m| m.message.text == "outbox dm"));
            assert!(
                s.channel_history(&ws, &input_user, None, 10)
                    .expect("read raw user channel")
                    .is_empty(),
                "outbox flush must not store message under raw user id U123"
            );
        }

        core.shutdown().await;
    }

    #[tokio::test]
    async fn mark_all_read_updates_unread_count_and_emits_conversations_event() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let c_read = ChannelId::from("C_READ");
        let c_absent = ChannelId::from("C_ABSENT");
        let c_still_unread = ChannelId::from("C_UNREAD");
        let t10 = Ts::from("1700000010.000100");
        let t20 = Ts::from("1700000020.000100");

        backend.state.lock().expect("backend lock").counts = ClientCounts {
            channels: vec![
                ConversationCounts {
                    id: c_read.clone(),
                    last_read: Some(t20.clone()),
                    latest: Some(t20.clone()),
                    mention_count: 0,
                    dm_count: 0,
                    has_unreads: false,
                    ..Default::default()
                },
                ConversationCounts {
                    id: c_still_unread.clone(),
                    last_read: Some(t10.clone()),
                    latest: Some(t20.clone()),
                    mention_count: 0,
                    dm_count: 0,
                    has_unreads: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let (mut core, store, mut rx) = new_core(backend).await;
        {
            let mut s = store.lock().expect("store lock");
            for (ch, unread) in [(&c_read, 4), (&c_absent, 2), (&c_still_unread, 5)] {
                s.upsert_conversation(
                    &ws,
                    &Conversation {
                        id: ch.clone(),
                        last_read: Some(t10.clone()),
                        latest: Some(Latest::Ts(t20.clone())),
                        unread_count: Some(unread),
                        unread_count_display: Some(unread),
                        ..Default::default()
                    },
                )
                .expect("seed conversation");
            }
        }

        core.handle(Command::Messaging(MessagingCommand::MarkAllRead))
            .await;

        let mut conversations_event = None;
        loop {
            match next_event(&mut rx).await {
                Event::Conversations(ids) => conversations_event = Some(ids),
                Event::Counts(_) => break,
                _ => {}
            }
        }
        let changed = conversations_event.expect("MarkAllRead must emit Event::Conversations");
        assert!(changed.contains(&c_read));
        assert!(changed.contains(&c_absent));
        assert!(changed.contains(&c_still_unread));

        {
            let s = store.lock().expect("store lock");
            let read = s
                .conversation(&ws, &c_read)
                .expect("read c_read")
                .expect("c_read exists");
            assert_eq!(read.unread_count, Some(0));
            assert_eq!(read.unread_count_display, Some(0));
            assert_eq!(read.last_read, Some(t20.clone()));

            let absent = s
                .conversation(&ws, &c_absent)
                .expect("read c_absent")
                .expect("c_absent exists");
            assert_eq!(absent.unread_count, Some(0));
            assert_eq!(absent.unread_count_display, Some(0));
            assert_eq!(absent.last_read, Some(t20));

            let still_unread = s
                .conversation(&ws, &c_still_unread)
                .expect("read c_still_unread")
                .expect("c_still_unread exists");
            assert_eq!(still_unread.unread_count, None);
            assert_eq!(still_unread.unread_count_display, None);
        }

        core.shutdown().await;
    }
}
