//! Messaging, reactions, slash commands, block actions, read markers, threads, drafts,
//! scheduled messages, pins, bookmarks, and saved/Later command handlers.

use super::super::*;
use super::offline::{enqueue_and_flush_outbox, has_active_outbox_reaction, park_transient_send};
use crate::api::{
    ActionContainer, ActivityEntry, AttachmentActionPayload, DraftHandle, MessageContent,
    SavedMark, new_client_msg_id,
};
use crate::outbox::{OutboxPayload, is_transient_send_error};
use crate::reducer::{update_conversation_last_read, update_conversation_last_read_monotonic};

/// Prune idle `draft_locks` entries once the per-channel lock map exceeds this threshold.
const DRAFT_LOCKS_PRUNE_THRESHOLD: usize = 64;

/// RAII guard decrementing `Core::draft_in_flight[channel]` unconditionally when a `sync_draft`
/// task exits (normal return, early return, error, cancellation, or panic).
struct DraftInFlightGuard {
    map: Arc<Mutex<HashMap<ChannelId, usize>>>,
    channel: ChannelId,
}

impl Drop for DraftInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = guard.get_mut(&self.channel) {
            if *count <= 1 {
                guard.remove(&self.channel);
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
        self.spawn("chat.update", async move {
            ctx.backend.update_message(channel, ts, content).await?;
            Ok(())
        });
    }

    pub(super) fn delete_message(&self, channel: ChannelId, ts: Ts) {
        let ctx = self.ctx();
        self.spawn("chat.delete", async move {
            Ok(ctx.backend.delete_message(channel, ts).await?)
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
        if self.stealth_mode.load(Ordering::Relaxed) {
            return;
        }
        let ctx = self.ctx();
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
            let (ws_chk, ch_chk) = (ctx.workspace.clone(), channel.clone());
            let allow_rewind = with_store(&ctx.store, move |s| {
                Ok(s.conversation(&ws_chk, &ch_chk)?
                    .and_then(|conv| conv.last_read))
            })
            .await
            .ok()
            .flatten()
            .is_some_and(|cur| ts < cur);
            if is_superseded(&mark_read_latest, &channel, my_seq) {
                return Ok(());
            }
            ctx.backend.mark_read(channel.clone(), ts.clone()).await?;
            if is_superseded(&mark_read_latest, &channel, my_seq) {
                return Ok(());
            }
            persist_mark_read(&ctx, channel, ts, allow_rewind).await;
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
        self.spawn("users.markAllRead", async move {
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
            let ws = ctx.workspace.clone();
            if let Err(err) = with_store(&ctx.store, move |s| {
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
                        let target_unread = Some(*mentions);
                        if conv.unread_count_display != target_unread {
                            conv.unread_count_display = target_unread;
                            changed = true;
                        }
                    } else {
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
                    }
                }
                Ok(())
            })
            .await
            {
                tracing::warn!(%err, "failed to persist conversations after users.markAllRead");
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
        let method = if pinned { "pins.add" } else { "pins.remove" };
        self.spawn(method, async move {
            ctx.backend
                .set_pinned(channel.clone(), ts.clone(), pinned)
                .await?;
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
            // Slackless syncs channel-level drafts only (`SyncDraft` carries a channel only):
            // keep thread-reply drafts out of the channel handle map and `Event::CloudDrafts` so
            // they can never surface as a channel draft or be overwritten by a channel update.
            drafts.retain(|d| d.thread_ts.is_none());
            for draft in &mut drafts {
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
                let is_locally_modified = |ch: &ChannelId| {
                    let dirty_seq = dirty.get(ch).copied().unwrap_or(0);
                    let pending_seq = pending.get(ch).copied().unwrap_or(0);
                    let active = in_flight.get(ch).copied().unwrap_or(0);
                    dirty_seq > start_seq || pending_seq > start_seq || active > 0
                };
                let mut guard = cloud_drafts.lock().unwrap_or_else(PoisonError::into_inner);
                // Keep any channel modified or queued by a concurrent `sync_draft` while
                // `drafts.list` was in flight so we never wipe a fresh DraftHandle or
                // resurrect a locally cleared/sent draft via `Event::CloudDrafts`.
                guard.retain(|ch, _| is_locally_modified(ch));
                drafts.retain(|d| !is_locally_modified(&d.channel));
                for d in &drafts {
                    guard.insert(d.channel.clone(), d.handle());
                }
            }
            ctx.events.emit(Event::CloudDrafts(drafts));
            Ok(())
        });
    }

    pub(super) fn sync_draft(&self, channel: ChannelId, text: String) {
        let ctx = self.ctx();
        let cloud_drafts = Arc::clone(&self.cloud_drafts);
        let draft_sync_seq = Arc::clone(&self.draft_sync_seq);
        let draft_dirty_seq = Arc::clone(&self.draft_dirty_seq);
        let draft_pending_seq = Arc::clone(&self.draft_pending_seq);
        let draft_locks = Arc::clone(&self.draft_locks);
        // Record our sequence number and in-flight count synchronously before spawning so a later
        // `sync_draft` for the same channel can never be overwritten or resurrected by an older
        // task waking up later on a multi-threaded executor, and `fetch_cloud_drafts` protects
        // in-flight writes without permanently blackholing completed no-op/failed syncs.
        let my_seq = self.draft_sync_seq.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut pending = self
                .draft_pending_seq
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.insert(channel.clone(), my_seq);
        }
        {
            let mut active = self
                .draft_in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *active.entry(channel.clone()).or_insert(0) += 1;
        }
        let in_flight_guard = DraftInFlightGuard {
            map: Arc::clone(&self.draft_in_flight),
            channel: channel.clone(),
        };
        let channel_lock = {
            let mut locks = self
                .draft_locks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if locks.len() > DRAFT_LOCKS_PRUNE_THRESHOLD {
                locks.retain(|_, v| Arc::strong_count(v) > 1);
            }
            Arc::clone(
                locks
                    .entry(channel.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        self.spawn("drafts.sync", async move {
            let _in_flight = in_flight_guard;
            let _permit = channel_lock.lock().await;
            let superseded = draft_pending_seq
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&channel)
                .copied()
                .is_some_and(|latest| latest > my_seq);
            if superseded {
                drop(_permit);
                return Ok(());
            }
            let drafts = || cloud_drafts.lock().unwrap_or_else(PoisonError::into_inner);
            let mark_dirty = |ch: &ChannelId| {
                let seq = draft_sync_seq.fetch_add(1, Ordering::AcqRel) + 1;
                draft_dirty_seq
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(ch.clone(), seq);
            };
            // After a failed write the token may be stale (another device wrote the draft): the
            // next write looks the current one up instead.
            let forget_token = |channel: &ChannelId| {
                if let Some(draft) = drafts().get_mut(channel) {
                    draft.last_updated_ts = None;
                }
            };
            let existing: Option<DraftHandle> = drafts().get(&channel).cloned();
            let result = if text.trim().is_empty() {
                if let Some(draft) = existing {
                    match ctx.backend.drafts_delete(draft).await {
                        Ok(()) => {
                            mark_dirty(&channel);
                            drafts().remove(&channel);
                            Ok(())
                        }
                        Err(ApiError::Slack(ref code)) if code == "draft_not_found" => {
                            tracing::debug!(
                                %channel,
                                "drafts.delete failed with draft_not_found; evicting stale handle"
                            );
                            mark_dirty(&channel);
                            drafts().remove(&channel);
                            Ok(())
                        }
                        Err(e) if e.is_auth_expired() => Err(e),
                        Err(e) => {
                            tracing::debug!(%channel, %e, "drafts.delete failed");
                            forget_token(&channel);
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
                            tracing::debug!(%channel, %err, "custom emoji lookup for draft failed");
                            HashSet::new()
                        }
                    }
                };
                let dir = KnownEmojiDirectory { custom: &custom };
                let blocks = crate::domain::mrkdwn::message_content_from_mrkdwn(&text, &dir).blocks;
                if let Some(draft) = existing {
                    match ctx
                        .backend
                        .drafts_update(draft, channel.clone(), blocks.clone())
                        .await
                    {
                        Ok(updated) => {
                            mark_dirty(&channel);
                            drafts().insert(channel.clone(), updated);
                            Ok(())
                        }
                        Err(ApiError::Slack(ref code)) if code == "draft_not_found" => {
                            tracing::debug!(
                                %channel,
                                "drafts.update failed with draft_not_found; evicting stale handle"
                            );
                            mark_dirty(&channel);
                            drafts().remove(&channel);
                            let superseded = draft_pending_seq
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .get(&channel)
                                .copied()
                                .is_some_and(|latest| latest > my_seq);
                            if superseded {
                                Ok(())
                            } else {
                                match ctx.backend.drafts_create(channel.clone(), blocks).await {
                                    Ok(Some(created)) => {
                                        mark_dirty(&channel);
                                        drafts().insert(channel.clone(), created);
                                        Ok(())
                                    }
                                    Ok(None) => Ok(()),
                                    Err(e) if e.is_auth_expired() => Err(e),
                                    Err(e) => {
                                        tracing::debug!(
                                            %channel,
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
                            tracing::debug!(%channel, %e, "drafts.update failed");
                            forget_token(&channel);
                            Ok(())
                        }
                    }
                } else {
                    match ctx.backend.drafts_create(channel.clone(), blocks).await {
                        Ok(Some(created)) => {
                            mark_dirty(&channel);
                            drafts().insert(channel.clone(), created);
                            Ok(())
                        }
                        Ok(None) => Ok(()),
                        Err(e) if e.is_auth_expired() => Err(e),
                        Err(e) => {
                            tracing::debug!(%channel, %e, "drafts.create failed");
                            Ok(())
                        }
                    }
                }
            };
            drop(_permit);
            // Prune idle channel locks when map grows large.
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
    if let Some(message) = posted.message {
        ctx.unfurls.resolve(std::slice::from_ref(&message));
        let target = channel.clone();
        let ws = ctx.workspace.clone();
        with_store(&ctx.store, move |s| {
            s.upsert_message(&ws, &target, &message)
        })
        .await?;
        ctx.events.emit(Event::StoreChanged { channel });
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
    persist_mark_read(ctx, channel, ts, allow_rewind).await;
    Ok(())
}

async fn persist_mark_read<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
    ts: Ts,
    allow_rewind: bool,
) {
    let ws = ctx.workspace.clone();
    if let Err(err) = with_store(&ctx.store, move |s| {
        if allow_rewind {
            update_conversation_last_read(s, &ws, &channel, ts, None)
        } else {
            update_conversation_last_read_monotonic(s, &ws, &channel, ts)
        }
    })
    .await
    {
        tracing::warn!(%err, "failed to persist last_read after conversations.mark");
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
                    && !core.draft_in_flight.lock().unwrap().contains_key(&c1)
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

        core.handle(Command::Messaging(MessagingCommand::MarkRead {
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
}
