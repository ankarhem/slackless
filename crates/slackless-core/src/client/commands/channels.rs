//! Conversation, channel, sidebar section, tab, DM, bot resolution, profile, presence, DND,
//! usergroup, and sign-out command handlers.

use super::super::*;
use crate::NotifyLevel;
use crate::api::ProfileUpdate;

impl<B: Backend> Core<B> {
    pub(super) fn open_conversation(&mut self, channel: ChannelId) {
        self.open(channel.clone());
        self.merge_channel_info(channel.clone());
        self.fetch_peer_dnd(channel.clone());
        self.watch_peer_presence(channel);
    }

    pub(super) fn fetch_latest_history(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.history", async move {
            let fetched_at = now_epoch_secs();
            let epoch = ctx.conn_epoch.load(Ordering::SeqCst);
            let items = wait_out_rate_limits(|| {
                ctx.backend
                    .recent_history(channel.clone(), crate::backend::UNREADS_HISTORY_LIMIT)
            })
            .await?;
            ctx.unfurls.resolve(items.iter());
            let target = channel.clone();
            let ws = ctx.workspace.clone();
            let conn_epoch = Arc::clone(&ctx.conn_epoch);
            with_store(&ctx.store, move |s| {
                let may_verify_tail = conn_epoch.load(Ordering::SeqCst) == epoch;
                s.upsert_history_page_with_verification(
                    &ws,
                    &target,
                    &items,
                    fetched_at,
                    may_verify_tail,
                )
            })
            .await?;
            ctx.events.emit(Event::StoreChanged { channel });
            Ok(())
        });
    }

    /// Fetch older `conversations.history` pages for a far-back message/date jump until `since`
    /// is covered (or history ends). Always seeds its contiguous walk from SQLite's own oldest
    /// stored channel message (never from a front-end's detached window), persisting up to 5
    /// contiguous pages into SQLite. If `since` is still older, fetches a detached window around
    /// the target (or anchored at channel creation when `since == 0` / `since < created`) WITHOUT
    /// inserting a disconnected island into SQLite, returning it on [`Event::HistoryRangeLoaded`]
    /// so the front-end displays a detached transcript and pages newer (`FetchHistoryAfter`) until
    /// it meets SQLite / the tail. Tracked by `history_jumps` per channel so a new jump or cancel
    /// aborts the previous one cleanly and removes its entry on completion.
    pub(super) fn fetch_history_until(&mut self, channel: ChannelId, since: i64) {
        const MAX_CONTIGUOUS_PAGES: usize = 5;
        struct HistoryJumpGuard {
            jumps: HistoryJumpMap,
            channel: ChannelId,
            id: u64,
        }
        impl Drop for HistoryJumpGuard {
            fn drop(&mut self) {
                let mut map = self.jumps.lock().unwrap_or_else(PoisonError::into_inner);
                if map
                    .get(&self.channel)
                    .is_some_and(|(cur, _)| *cur == self.id)
                {
                    map.remove(&self.channel);
                }
            }
        }

        self.next_history_jump_id = self.next_history_jump_id.wrapping_add(1);
        let jump_id = self.next_history_jump_id;
        let ctx = self.ctx();
        let jumps = Arc::clone(&self.history_jumps);
        let ch_key = channel.clone();
        {
            let mut map = self
                .history_jumps
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some((_, Some(prev))) = map.remove(&channel) {
                prev.abort();
            }
            map.insert(ch_key.clone(), (jump_id, None));
        }
        let guard = HistoryJumpGuard {
            jumps,
            channel: channel.clone(),
            id: jump_id,
        };
        let Some(abort) = self.tasks.spawn(async move {
            let _guard = guard;
            let epoch = ctx.conn_epoch.load(Ordering::SeqCst);
            let outcome_res: Result<(HistoryRangeOutcome, Option<Vec<Message>>), CoreError> =
                async {
                    let ws = ctx.workspace.clone();
                    let ch_lookup = channel.clone();
                    let (channel_created, oldest_stored) = with_store(&ctx.store, move |s| {
                        let created = s.conversation(&ws, &ch_lookup)?.and_then(|c| c.created);
                        let oldest = s.history_floor(&ws, &ch_lookup)?;
                        Ok((created, oldest))
                    })
                    .await
                    .unwrap_or((None, None));
                    if since > 0
                        && oldest_stored
                            .as_ref()
                            .and_then(Ts::secs)
                            .is_some_and(|secs| secs <= since)
                    {
                        return Ok((HistoryRangeOutcome::Reached, None));
                    }
                    let latest = oldest_stored;
                    let mut cursor = None;
                    let mut reached = false;
                    let mut hit_start = false;
                    let mut oldest_contiguous: Option<Ts> = latest.clone();
                    for _ in 0..MAX_CONTIGUOUS_PAGES {
                        let from_top = latest.is_none() && cursor.is_none();
                        let fetched_at = now_epoch_secs();
                        let page = wait_out_rate_limits(|| {
                            ctx.backend.history_page(
                                channel.clone(),
                                latest.clone(),
                                cursor.clone(),
                            )
                        })
                        .await?;
                        if page.items.is_empty() {
                            hit_start = true;
                            break;
                        }
                        let page_anchor = oldest_contiguous.clone();
                        if let Some(min_ts) = page.items.iter().map(|m| &m.ts).min()
                            && oldest_contiguous.as_ref().is_none_or(|cur| min_ts < cur)
                        {
                            oldest_contiguous = Some(min_ts.clone());
                        }
                        let oldest_secs = page.items.iter().filter_map(|m| m.ts.secs()).min();
                        ctx.unfurls.resolve(page.items.iter());
                        let target = channel.clone();
                        let ws = ctx.workspace.clone();
                        let items = page.items;
                        let conn_epoch = Arc::clone(&ctx.conn_epoch);
                        with_store(&ctx.store, move |s| {
                            let may_verify_tail =
                                from_top && conn_epoch.load(Ordering::SeqCst) == epoch;
                            s.upsert_contiguous_history_page_with_verification(
                                &ws,
                                &target,
                                &items,
                                fetched_at,
                                page_anchor.as_ref(),
                                may_verify_tail,
                            )
                        })
                        .await?;
                        if since > 0 && oldest_secs.is_some_and(|secs| secs <= since) {
                            reached = true;
                            break;
                        }
                        match page.next_cursor {
                            Some(next) if !next.is_empty() => cursor = Some(next),
                            _ => {
                                hit_start = true;
                                break;
                            }
                        }
                    }
                    if reached {
                        return Ok((HistoryRangeOutcome::Reached, None));
                    }
                    if hit_start {
                        return Ok((HistoryRangeOutcome::Start, None));
                    }
                    let before_creation =
                        since <= 0 || channel_created.is_some_and(|created| since < created);
                    let mut window_items: Vec<Message>;
                    let mut window_reached = false;
                    if before_creation {
                        let anchor =
                            channel_created.map_or(0, |created| created.saturating_sub(1).max(0));
                        let oldest = Ts::new(format!("{anchor}.000000"));
                        let page = wait_out_rate_limits(|| {
                            ctx.backend
                                .history_page_after(channel.clone(), oldest.clone(), None)
                        })
                        .await?;
                        window_items = page.items;
                    } else {
                        let window_latest = Ts::new(format!("{}.999999", since.saturating_add(60)));
                        let page = wait_out_rate_limits(|| {
                            ctx.backend.history_page(
                                channel.clone(),
                                Some(window_latest.clone()),
                                None,
                            )
                        })
                        .await?;
                        window_items = page.items;
                        if window_items.is_empty() {
                            // History before `since + 60` is absent (e.g. plan retention limit):
                            // anchor at the earliest available page.
                            let anchor = channel_created
                                .map_or(0, |created| created.saturating_sub(1).max(0));
                            let oldest = Ts::new(format!("{anchor}.000000"));
                            let fallback = wait_out_rate_limits(|| {
                                ctx.backend.history_page_after(
                                    channel.clone(),
                                    oldest.clone(),
                                    None,
                                )
                            })
                            .await?;
                            window_items = fallback.items;
                        } else {
                            let oldest_secs = window_items.iter().filter_map(|m| m.ts.secs()).min();
                            window_reached = oldest_secs.is_some_and(|secs| secs <= since);
                            if !window_reached {
                                let exact_latest = Ts::new(format!("{since}.999999"));
                                let exact = wait_out_rate_limits(|| {
                                    ctx.backend.history_page(
                                        channel.clone(),
                                        Some(exact_latest.clone()),
                                        None,
                                    )
                                })
                                .await?;
                                if !exact.items.is_empty() {
                                    window_items = exact.items;
                                    window_reached = window_items
                                        .iter()
                                        .filter_map(|m| m.ts.secs())
                                        .min()
                                        .is_some_and(|secs| secs <= since);
                                }
                            }
                        }
                    }
                    window_items.sort_by(|a, b| a.ts.cmp(&b.ts));
                    window_items.dedup_by(|later, earlier| later.ts == earlier.ts);
                    ctx.unfurls.resolve(window_items.iter());
                    let outcome = if window_reached && !before_creation {
                        HistoryRangeOutcome::Reached
                    } else {
                        HistoryRangeOutcome::Start
                    };
                    let overlaps_contiguous = oldest_contiguous
                        .as_ref()
                        .zip(window_items.last())
                        .is_some_and(|(oldest, newest)| newest.ts >= *oldest);
                    if overlaps_contiguous {
                        let fetched_at = now_epoch_secs();
                        let target = channel.clone();
                        let ws = ctx.workspace.clone();
                        with_store(&ctx.store, move |s| {
                            s.upsert_history_page_with_verification(
                                &ws,
                                &target,
                                &window_items,
                                fetched_at,
                                false,
                            )
                        })
                        .await?;
                        Ok((outcome, None))
                    } else if window_items.is_empty() {
                        Ok((HistoryRangeOutcome::Start, None))
                    } else {
                        Ok((outcome, Some(window_items)))
                    }
                }
                .await;
            match outcome_res {
                Ok((outcome, detached)) => {
                    ctx.events.emit(Event::HistoryRangeLoaded {
                        channel,
                        since,
                        outcome,
                        detached,
                    });
                }
                Err(err) => {
                    let message = err.to_string();
                    let network = matches!(
                        &err,
                        CoreError::Api(api) if crate::outbox::is_transient_send_error(api)
                    );
                    ctx.events.report("conversations.history", err);
                    ctx.events.emit(Event::HistoryRangeLoaded {
                        channel,
                        since,
                        outcome: HistoryRangeOutcome::Failed { message, network },
                        detached: None,
                    });
                }
            }
        }) else {
            return;
        };
        let mut map = self
            .history_jumps
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((cur_id, slot)) = map.get_mut(&ch_key)
            && *cur_id == jump_id
        {
            *slot = Some(abort);
        } else {
            abort.abort();
        }
    }

    /// Fetch one page of channel history strictly newer than `after` (`conversations.history`
    /// with `oldest=after`, no `latest`), sorted oldest-first, for scrolling forward out of a
    /// detached far-back window. Once the fetched page reaches or overlaps SQLite's oldest
    /// contiguous row, persists it contiguously and reports `connected_to_store` so the front-end
    /// switches subsequent newer paging to SQLite.
    pub(super) fn fetch_history_after(&self, channel: ChannelId, after: Ts, generation: u64) {
        let ctx = self.ctx();
        self.tasks.spawn(async move {
            let fetched_at = now_epoch_secs();
            let epoch = ctx.conn_epoch.load(Ordering::SeqCst);
            let page_res = wait_out_rate_limits(|| {
                ctx.backend
                    .history_page_after(channel.clone(), after.clone(), None)
            })
            .await;
            match page_res {
                Ok(page) => {
                    let mut messages: Vec<Message> =
                        page.items.into_iter().filter(|m| m.ts > after).collect();
                    messages.sort_by(|a, b| a.ts.cmp(&b.ts));
                    messages.dedup_by(|later, earlier| later.ts == earlier.ts);
                    ctx.unfurls.resolve(messages.iter());
                    let reached_tail = page.next_cursor.as_deref().is_none_or(str::is_empty);
                    let connected_to_store = if !messages.is_empty() {
                        let ws = ctx.workspace.clone();
                        let ch_store = channel.clone();
                        let to_check = messages.clone();
                        let conn_epoch = Arc::clone(&ctx.conn_epoch);
                        with_store(&ctx.store, move |s| {
                            let Some(floor) = s.history_floor(&ws, &ch_store)? else {
                                return Ok(None);
                            };
                            if to_check.last().is_some_and(|newest| newest.ts >= floor) {
                                let may_verify_tail =
                                    reached_tail && conn_epoch.load(Ordering::SeqCst) == epoch;
                                s.upsert_history_page_with_verification(
                                    &ws,
                                    &ch_store,
                                    &to_check,
                                    fetched_at,
                                    may_verify_tail,
                                )?;
                                let new_floor = to_check
                                    .first()
                                    .map(|m| m.ts.clone())
                                    .map_or(floor.clone(), |first| first.min(floor));
                                Ok(Some(new_floor))
                            } else {
                                Ok(None)
                            }
                        })
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    };
                    ctx.events.emit(Event::HistoryNewerLoaded {
                        channel,
                        after,
                        generation,
                        messages,
                        reached_tail,
                        connected_to_store,
                        error: None,
                    });
                }
                Err(err) => {
                    let message = err.to_string();
                    ctx.events.report("conversations.history", err.into());
                    ctx.events.emit(Event::HistoryNewerLoaded {
                        channel,
                        after,
                        generation,
                        messages: Vec::new(),
                        reached_tail: false,
                        connected_to_store: None,
                        error: Some(message),
                    });
                }
            }
        });
    }

    /// Fetch one page of channel history strictly older than `before` (`conversations.history`
    /// with `latest=before`), sorted oldest-first. When `generation == 0` (attached scroll-up at
    /// the contiguous floor) or `before >= store.history_floor`, persists the page contiguously
    /// into SQLite and lowers the floor; for remote detached windows strictly below the floor,
    /// returns the page without writing disconnected islands into SQLite.
    pub(super) fn fetch_history_before(&self, channel: ChannelId, before: Ts, generation: u64) {
        let ctx = self.ctx();
        self.tasks.spawn(async move {
            let fetched_at = now_epoch_secs();
            let page_res = wait_out_rate_limits(|| {
                ctx.backend
                    .history_page(channel.clone(), Some(before.clone()), None)
            })
            .await;
            match page_res {
                Ok(page) => {
                    let mut messages: Vec<Message> =
                        page.items.into_iter().filter(|m| m.ts < before).collect();
                    messages.sort_by(|a, b| a.ts.cmp(&b.ts));
                    messages.dedup_by(|later, earlier| later.ts == earlier.ts);
                    ctx.unfurls.resolve(messages.iter());
                    let hit_start = page.next_cursor.as_deref().is_none_or(str::is_empty);
                    if !messages.is_empty() {
                        let ws = ctx.workspace.clone();
                        let ch_store = channel.clone();
                        let anchor = before.clone();
                        let to_store = messages.clone();
                        if let Err(err) = with_store(&ctx.store, move |s| {
                            let contiguous = generation == 0
                                || s.history_floor(&ws, &ch_store)?
                                    .is_some_and(|floor| anchor >= floor);
                            if contiguous {
                                s.upsert_contiguous_history_page_with_verification(
                                    &ws,
                                    &ch_store,
                                    &to_store,
                                    fetched_at,
                                    Some(&anchor),
                                    false,
                                )?;
                            }
                            Ok(())
                        })
                        .await
                        {
                            tracing::warn!(%channel, %err, "failed to persist contiguous older history page");
                        }
                    }
                    ctx.events.emit(Event::HistoryOlderLoaded {
                        channel,
                        before,
                        generation,
                        messages,
                        hit_start,
                        error: None,
                        network_error: false,
                    });
                }
                Err(err) => {
                    let message = err.to_string();
                    let network_error = crate::outbox::is_transient_send_error(&err);
                    ctx.events.report("conversations.history", err.into());
                    ctx.events.emit(Event::HistoryOlderLoaded {
                        channel,
                        before,
                        generation,
                        messages: Vec::new(),
                        hit_start: false,
                        error: Some(message),
                        network_error,
                    });
                }
            }
        });
    }

    pub(super) fn cancel_history_jump(&mut self, channel: &ChannelId) {
        if let Some((_, Some(task))) = self
            .history_jumps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(channel)
        {
            task.abort();
        }
    }

    pub(super) fn close_conversation(&mut self, channel: &ChannelId) {
        if let Some(task) = self.backfills.remove(channel) {
            task.abort();
        }
        if let Some((_, Some(task))) = self
            .history_jumps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(channel)
        {
            task.abort();
        }
    }

    pub(super) fn resolve_bots(&mut self, ids: Vec<BotId>) {
        for bot in ids {
            if let Some(profile) = self
                .bots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&bot)
                .cloned()
            {
                self.events.emit(Event::BotProfileLoaded {
                    bot_id: bot,
                    profile,
                });
                continue;
            }
            if !self
                .bots_asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(bot.clone())
            {
                continue;
            }
            self.spawn_fetch_bot_profile(bot, None);
        }
    }

    /// Unified bot-profile fetch, memory cache, SQLite persistence, and optional message-backfill
    /// helper shared between [`Self::resolve_bots`] and RTM message handling (`rtm.rs`).
    pub(in crate::client) fn spawn_fetch_bot_profile(
        &self,
        bot: BotId,
        message_ref: Option<(ChannelId, Ts)>,
    ) {
        let ctx = self.ctx();
        let bots = Arc::clone(&self.bots);
        let bots_asked = Arc::clone(&self.bots_asked);
        self.spawn("bots.info", async move {
            let profile = match ctx.backend.bot_info(bot.clone()).await {
                Ok(profile) => profile,
                Err(ApiError::Slack(code)) if code == "bot_not_found" => {
                    tracing::debug!(%bot, "bots.info: bot_not_found; suppressing retries");
                    return Ok(());
                }
                Err(e) => {
                    if crate::outbox::is_transient_send_error(&e) || e.is_auth_expired() {
                        bots_asked
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&bot);
                    }
                    return Err(e.into());
                }
            };
            bots.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(bot.clone(), profile.clone());
            let ws = ctx.workspace.clone();
            let bot_store = bot.clone();
            let profile_store = profile.clone();
            let msg_ref = message_ref.clone();
            let updated_channel = with_store(&ctx.store, move |s| {
                s.upsert_bot_profile(&ws, &bot_store, &profile_store)?;
                if let Some((ch, ts)) = msg_ref
                    && let Some(mut stored) = s.message(&ws, &ch, &ts)?
                    && stored.message.bot_profile.is_none()
                {
                    stored.message.bot_profile = Some(profile_store);
                    s.upsert_message(&ws, &ch, &stored.message)?;
                    return Ok(Some(ch));
                }
                Ok(None)
            })
            .await;
            match updated_channel {
                Ok(Some(channel)) => {
                    ctx.events.emit(Event::StoreChanged { channel });
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(%bot, %err, "failed to persist bot profile");
                }
            }
            ctx.events.emit(Event::BotProfileLoaded {
                bot_id: bot,
                profile,
            });
            Ok(())
        });
    }

    pub(super) fn set_notify_level(&self, channel: ChannelId, level: NotifyLevel) {
        let ctx = self.ctx();
        self.spawn_ordered(
            &self.sections_order,
            "users.prefs.setNotifications",
            async move {
                for &(name, value) in level.writes() {
                    ctx.backend
                        .set_notification_pref(channel.clone(), name, value)
                        .await?;
                }
                let ws = ctx.workspace.clone();
                with_store(&ctx.store, move |s| {
                    let mut prefs = s.prefs(&ws)?.unwrap_or_default();
                    crate::notify::set_notify_level(&mut prefs, &channel, level);
                    s.replace_prefs(&ws, &prefs)
                })
                .await?;
                ctx.events.emit(Event::SidebarChanged);
                Ok(())
            },
        );
    }

    pub(super) fn set_global_notification_pref(&self, name: String, value: String, sync: bool) {
        let ctx = self.ctx();
        self.spawn_ordered(
            &self.sections_order,
            "users.prefs.setNotifications(global)",
            async move {
                if let Err(err) = ctx
                    .backend
                    .set_global_notification_pref(name.clone(), value.clone(), sync)
                    .await
                {
                    if !err.is_auth_expired() {
                        ctx.events.emit(Event::ActivitySettingFailed {
                            pref: name,
                            error: err.to_string(),
                        });
                    }
                    return Err(err.into());
                }
                let ws = ctx.workspace.clone();
                with_store(&ctx.store, move |s| {
                    let mut prefs = s.prefs(&ws)?.unwrap_or_default();
                    crate::notify::set_global_notification_pref(&mut prefs, &name, &value);
                    s.replace_prefs(&ws, &prefs)
                })
                .await?;
                ctx.events.emit(Event::SidebarChanged);
                Ok(())
            },
        );
    }

    pub(super) fn leave_conversation(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.leave", async move {
            ctx.backend.leave_conversation(channel.clone()).await?;
            update_stored_conversation(&ctx, channel, |conv| {
                conv.is_member = false;
            })
            .await
        });
    }

    pub(super) fn join_conversation(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.join", async move {
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let mut joined = ctx.backend.join_conversation(channel.clone()).await?;
            joined.is_member = true;
            merge_conversation_preserving_read_state(&ctx, joined, pre_read_state).await?;
            ctx.events.emit(Event::Conversations(vec![channel]));
            Ok(())
        });
    }

    pub(super) fn set_channel_topic(&self, channel: ChannelId, topic: String) {
        let ctx = self.ctx();
        self.spawn("conversations.setTopic", async move {
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let updated = ctx.backend.set_topic(channel.clone(), topic).await?;
            merge_conversation_preserving_read_state(&ctx, updated, pre_read_state).await?;
            ctx.events.emit(Event::Conversations(vec![channel]));
            Ok(())
        });
    }

    pub(super) fn set_channel_purpose(&self, channel: ChannelId, purpose: String) {
        let ctx = self.ctx();
        self.spawn("conversations.setPurpose", async move {
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let updated = ctx.backend.set_purpose(channel.clone(), purpose).await?;
            merge_conversation_preserving_read_state(&ctx, updated, pre_read_state).await?;
            ctx.events.emit(Event::Conversations(vec![channel]));
            Ok(())
        });
    }

    pub(super) fn fetch_channel_managers(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("admin.roles.entity.listAssignments", async move {
            let users = ctx.backend.channel_managers(channel.clone()).await?;
            ctx.events.emit(Event::ChannelManagers { channel, users });
            Ok(())
        });
    }

    pub(super) fn fetch_channel_prefs(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.listPrefs", async move {
            let prefs = ctx.backend.channel_prefs(channel.clone()).await?;
            ctx.events.emit(Event::ChannelPrefs {
                channel,
                prefs: Box::new(prefs),
            });
            Ok(())
        });
    }

    pub(super) fn invite_shared_channel(
        &self,
        channel: ChannelId,
        email: String,
        external_limited: bool,
    ) {
        let ctx = self.ctx();
        self.spawn("conversations.inviteShared", async move {
            let sent = ctx
                .backend
                .invite_shared_channel(channel.clone(), email, external_limited)
                .await?;
            ctx.events.emit(Event::SharedInviteSent {
                channel,
                invite_id: sent.invite_id,
            });
            Ok(())
        });
    }

    pub(super) fn accept_shared_invite(
        &self,
        invite_id: String,
        channel_name: String,
        is_private: bool,
    ) {
        let ctx = self.ctx();
        self.spawn("conversations.acceptSharedInvite", async move {
            let accepted = ctx
                .backend
                .accept_shared_invite(invite_id.clone(), channel_name, is_private)
                .await?;
            ctx.events.emit(Event::SharedInviteAccepted {
                invite_id: if accepted.invite_id.is_empty() {
                    invite_id
                } else {
                    accepted.invite_id
                },
                channel_id: accepted.channel_id,
            });
            Ok(())
        });
    }

    pub(super) fn list_connect_invites(&self) {
        let ctx = self.ctx();
        self.spawn("conversations.listConnectInvites", async move {
            let invites = ctx.backend.list_connect_invites(100).await;
            answer_load(&ctx.events, invites, Event::ConnectInvitesLoaded)
        });
    }

    pub(super) fn revoke_shared_invite(&self, invite_id: String) {
        let ctx = self.ctx();
        self.spawn("conversations.revokeSharedInvite", async move {
            ctx.backend.revoke_shared_invite(invite_id.clone()).await?;
            ctx.events.emit(Event::SharedInviteRevoked { invite_id });
            Ok(())
        });
    }

    pub(super) fn open_dm(&self, users: Vec<UserId>) {
        let ctx = self.ctx();
        let self_user = self
            .self_user_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.spawn("conversations.open", async move {
            let mut dm = ctx.backend.open_dm(users.clone()).await?;
            // `conversations.open` opens (or reopens) the DM even if Slack omits `is_open` in
            // the response; keep `is_open = true` so reopened 1:1 IMs immediately surface in the
            // DM list and survive `reload_live`'s open-DM filter.
            dm.is_open = true;
            if users.len() == 1 && dm.user.is_none() && !dm.is_mpim {
                dm.is_im = true;
                dm.user = users.into_iter().next();
            } else if users.len() > 1 {
                dm.is_mpim = true;
                if dm.members.is_empty() {
                    let mut members = users;
                    if let Some(me) = self_user
                        && !members.contains(&me)
                    {
                        members.push(me);
                    }
                    dm.members = members;
                }
            }
            let channel = dm.id.clone();
            merge_conversation_preserving_read_state(&ctx, dm, None).await?;
            ctx.events.emit(Event::Conversations(vec![channel.clone()]));
            ctx.events.emit(Event::ConversationOpened(channel));
            Ok(())
        });
    }

    pub(super) fn create_section(&self, name: String) {
        let ctx = self.ctx();
        self.spawn("users.channelSections.create", async move {
            ctx.backend.create_section(name).await?;
            refresh_sections(&ctx).await
        });
    }

    pub(super) fn create_section_with_channel(&self, name: String, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("users.channelSections.create", async move {
            let created = ctx.backend.create_section(name).await?;
            let section = created.channel_section_id;
            // The channel may sit in another section: move, not just add.
            let (probe, read_ws) = (channel.clone(), ctx.workspace.clone());
            let source = with_store(&ctx.store, move |s| {
                s.sections(&read_ws).map(|sections| {
                    sections
                        .iter()
                        .find(|known| known.channel_ids.contains(&probe))
                        .map(|known| known.id.clone())
                })
            })
            .await?;
            ctx.backend
                .move_channel(
                    Some((section.clone(), channel.clone())),
                    source.map(|from| (from, channel.clone())),
                )
                .await?;
            refresh_sections(&ctx).await
        });
    }

    pub(super) fn rename_section(&self, section: String, name: String) {
        let ctx = self.ctx();
        self.spawn("users.channelSections.set", async move {
            // `.set` clears every omitted key, so the emoji is re-read and resent.
            let (read_ws, target) = (ctx.workspace.clone(), section.clone());
            let emoji = with_store(&ctx.store, move |s| {
                s.sections(&read_ws).map(|sections| {
                    sections
                        .iter()
                        .find(|known| known.id == target)
                        .map(|known| known.emoji.clone())
                        .unwrap_or_default()
                })
            })
            .await?;
            ctx.backend.rename_section(section, name, emoji).await?;
            refresh_sections(&ctx).await
        });
    }

    pub(super) fn delete_section(&self, section: String) {
        let ctx = self.ctx();
        self.spawn("users.channelSections.delete", async move {
            ctx.backend.delete_section(section).await?;
            refresh_sections(&ctx).await
        });
    }

    pub(super) fn set_starred(&self, channel: ChannelId, starred: bool) {
        let ctx = self.ctx();
        let context = if starred { "stars.add" } else { "stars.remove" };
        self.spawn_ordered(&self.sections_order, context, async move {
            let asked = ctx.backend.set_starred(channel.clone(), starred).await;
            // Re-read Slack's sections either way: a refused star must not stay shown.
            let reread = refresh_sections(&ctx).await;
            ctx.events.emit(Event::StarSettled { channel, starred });
            asked?;
            if let Err(err) = reread {
                tracing::warn!(%err, "re-reading the sidebar sections after a star failed");
            }
            Ok(())
        });
    }

    pub(super) fn move_channel(
        &self,
        channel: ChannelId,
        from: Option<String>,
        to: Option<String>,
    ) {
        let ctx = self.ctx();
        let context = "users.channelSections.channels.bulkUpdate";
        self.spawn_ordered(&self.sections_order, context, async move {
            if from != to {
                ctx.backend
                    .move_channel(
                        to.map(|to| (to, channel.clone())),
                        from.map(|from| (from, channel.clone())),
                    )
                    .await?;
            }
            refresh_sections(&ctx).await
        });
    }

    pub(super) fn create_channel(&self, name: String, is_private: bool, purpose: Option<String>) {
        let ctx = self.ctx();
        self.spawn("conversations.create", async move {
            let mut created = ctx.backend.create_channel(name, is_private).await?;
            let id = created.id.clone();
            if let Some(purpose) = purpose.filter(|p| !p.trim().is_empty()) {
                match ctx.backend.set_purpose(id.clone(), purpose).await {
                    Ok(updated) => created.merge(&updated),
                    Err(err) if err.is_auth_expired() => return Err(err.into()),
                    Err(err) => {
                        tracing::warn!(%err, channel = %id, "conversations.setPurpose after create failed");
                    }
                }
            }
            created.is_member = true;
            let for_store = created.clone();
            let ws = ctx.workspace.clone();
            with_store(&ctx.store, move |s| s.upsert_conversation(&ws, &for_store)).await?;
            ctx.events.emit(Event::Conversations(vec![id.clone()]));
            ctx.events.emit(Event::ConversationOpened(id));
            Ok(())
        });
    }

    pub(super) fn rename_channel(&self, channel: ChannelId, name: String) {
        let ctx = self.ctx();
        self.spawn("conversations.rename", async move {
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let updated = ctx.backend.rename_channel(channel.clone(), name).await?;
            merge_conversation_preserving_read_state(&ctx, updated, pre_read_state).await?;
            ctx.events.emit(Event::Conversations(vec![channel]));
            Ok(())
        });
    }

    pub(super) fn archive_channel(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.archive", async move {
            ctx.backend.archive_channel(channel.clone()).await?;
            update_stored_conversation(&ctx, channel, |conv| {
                conv.is_archived = true;
            })
            .await
        });
    }

    pub(super) fn unarchive_channel(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.unarchive", async move {
            ctx.backend.unarchive_channel(channel.clone()).await?;
            update_stored_conversation(&ctx, channel, |conv| {
                conv.is_archived = false;
            })
            .await
        });
    }

    pub(super) fn delete_channel(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("admin.conversations.delete", async move {
            ctx.backend.delete_channel(channel.clone()).await?;
            update_stored_conversation(&ctx, channel, |conv| {
                conv.is_archived = true;
                conv.is_member = false;
            })
            .await
        });
    }

    pub(super) fn convert_channel_to_private(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.convertToPrivate", async move {
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let updated = ctx
                .backend
                .convert_channel_to_private(channel.clone())
                .await?;
            merge_conversation_preserving_read_state(&ctx, updated, pre_read_state).await?;
            ctx.events.emit(Event::Conversations(vec![channel]));
            ctx.events.emit(Event::SidebarChanged);
            Ok(())
        });
    }

    pub(super) fn invite_to_channel(&self, channel: ChannelId, users: Vec<UserId>) {
        if users.is_empty() {
            return;
        }
        let ctx = self.ctx();
        self.spawn("conversations.invite", async move {
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let updated = ctx
                .backend
                .invite_to_channel(channel.clone(), users)
                .await?;
            merge_conversation_preserving_read_state(&ctx, updated, pre_read_state).await?;
            if let Ok(members) = ctx.backend.conversation_members(channel.clone()).await {
                let for_counts = members.clone();
                let ws_counts = ctx.workspace.clone();
                let counts = with_store(&ctx.store, move |s| {
                    s.member_counts(&ws_counts, &for_counts)
                })
                .await
                .ok();
                ctx.events.emit(Event::ConversationInfo {
                    channel: channel.clone(),
                    num_members: counts.map(|c| c.humans),
                    num_apps: counts.map(|c| c.apps),
                    members,
                });
            }
            ctx.events.emit(Event::Conversations(vec![channel]));
            Ok(())
        });
    }

    pub(super) fn add_conversation_tab(
        &self,
        channel: ChannelId,
        tab_type: String,
        label: Option<String>,
    ) {
        let ctx = self.ctx();
        self.spawn("conversations.addTab", async move {
            ctx.backend
                .add_conversation_tab(channel.clone(), tab_type, label)
                .await?;
            refresh_conversation_if_ok(&ctx, channel).await
        });
    }

    pub(super) fn remove_conversation_tab(&self, channel: ChannelId, tab_id: String) {
        let ctx = self.ctx();
        self.spawn("conversations.removeTab", async move {
            ctx.backend
                .remove_conversation_tab(channel.clone(), tab_id)
                .await?;
            refresh_conversation_if_ok(&ctx, channel).await
        });
    }

    pub(super) fn move_conversation_tab(
        &self,
        channel: ChannelId,
        tab_id: String,
        after: Option<String>,
    ) {
        let ctx = self.ctx();
        self.spawn("conversations.moveTab", async move {
            ctx.backend
                .move_conversation_tab(channel.clone(), tab_id, after)
                .await?;
            refresh_conversation_if_ok(&ctx, channel).await
        });
    }

    pub(super) fn set_dnd_snooze(&self, minutes: u32) {
        let ctx = self.ctx();
        self.spawn_ordered(&self.dnd_order, "dnd.setSnooze", async move {
            let answer = ctx.backend.set_dnd_snooze(minutes).await;
            ctx.events.emit(Event::SelfDndAnswered(dnd_answer(&answer)));
            match answer {
                Err(e) if !dnd_refusal_recovered(&e) => Err(e.into()),
                _ => Ok(()),
            }
        });
    }

    pub(super) fn end_dnd_snooze(&self) {
        let ctx = self.ctx();
        self.spawn_ordered(&self.dnd_order, "dnd.endSnooze", async move {
            let answer = ctx.backend.end_dnd_snooze().await;
            ctx.events.emit(Event::SelfDndAnswered(dnd_answer(&answer)));
            match answer {
                Err(e) if !dnd_refusal_recovered(&e) => Err(e.into()),
                _ => Ok(()),
            }
        });
    }

    /// Read the signed-in user's do-not-disturb status, after the writes sent before it. Every
    /// read is answered, `None` when it failed.
    pub(super) fn read_dnd(&self) {
        let ctx = self.ctx();
        self.spawn_ordered(&self.dnd_order, "dnd.info (self)", async move {
            let read = ctx.backend.self_dnd_info().await;
            ctx.events
                .emit(Event::SelfDndRead(read.as_ref().ok().cloned()));
            match read {
                Err(e) if e.is_auth_expired() => Err(e.into()),
                Err(e) => {
                    tracing::debug!(%e, "dnd.info (self) failed");
                    Ok(())
                }
                Ok(_) => Ok(()),
            }
        });
    }

    pub(super) fn update_profile(&self, update: ProfileUpdate) {
        let ctx = self.ctx();
        let self_user_id = Arc::clone(&self.self_user_id);
        self.spawn("users.profile.set", async move {
            let profile = ctx.backend.update_profile(update).await?;
            let me = self_user_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(me) = me {
                let me_for_store = me.clone();
                let ws = ctx.workspace.clone();
                if let Err(err) = with_store(&ctx.store, move |s| {
                    if let Some(mut user) = s.user(&ws, &me_for_store)? {
                        if let Some(real_name) = profile.real_name.clone().filter(|s| !s.is_empty())
                        {
                            user.real_name = Some(real_name);
                        }
                        user.profile = profile;
                        s.upsert_user(&ws, &user)?;
                    }
                    Ok(())
                })
                .await
                {
                    tracing::warn!(%err, "failed to persist updated self profile");
                }
                ctx.events.emit(Event::UsersChanged(vec![me]));
            }
            Ok(())
        });
    }

    pub(super) fn set_presence(&self, away: bool) {
        let ctx = self.ctx();
        let self_user_id = Arc::clone(&self.self_user_id);
        self.spawn("presence.set", async move {
            ctx.backend.set_presence(away).await?;
            let me = self_user_id
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(me) = me {
                ctx.events.emit(Event::Presence {
                    users: vec![me],
                    presence: if away {
                        crate::types::Presence::Away
                    } else {
                        crate::types::Presence::Active
                    },
                });
            }
            Ok(())
        });
    }

    pub(super) fn set_user_pref(&self, name: String, value: String) {
        let ctx = self.ctx();
        self.spawn_ordered(&self.sections_order, "users.prefs.set", async move {
            if let Err(err) = ctx.backend.set_user_pref(name.clone(), value.clone()).await {
                if !err.is_auth_expired() {
                    ctx.events.emit(Event::ActivitySettingFailed {
                        pref: name,
                        error: err.to_string(),
                    });
                }
                return Err(err.into());
            }
            // Slack sends no echo for a pref this client wrote: keep it, so what the pref
            // decides (names, ...) follows at once, as in Slack.
            let ws = ctx.workspace.clone();
            with_store(&ctx.store, move |s| {
                let mut prefs = s.prefs(&ws)?.unwrap_or_default();
                if !prefs.is_object() {
                    prefs = serde_json::Value::Object(serde_json::Map::new());
                }
                let typed = serde_json::from_str::<serde_json::Value>(&value)
                    .ok()
                    .filter(|parsed| parsed.is_boolean() || parsed.is_number())
                    .unwrap_or(serde_json::Value::String(value));
                prefs[name.as_str()] = typed;
                s.replace_prefs(&ws, &prefs)
            })
            .await?;
            ctx.events.emit(Event::SidebarChanged);
            Ok(())
        });
    }

    pub(super) fn fetch_user_profile(&self, user: UserId) {
        let ctx = self.ctx();
        self.spawn("users.profile.get", async move {
            let (profile, field_defs) = tokio::join!(
                ctx.backend.user_profile(user.clone()),
                ctx.backend.team_profile_field_defs(),
            );
            let profile = profile?;
            let field_defs = match field_defs {
                Ok(defs) => defs,
                Err(e) if e.is_auth_expired() => return Err(e.into()),
                Err(e) => {
                    tracing::debug!(%e, "team.profile.get failed");
                    Vec::new()
                }
            };
            let labels: HashMap<String, String> = field_defs
                .iter()
                .filter(|f| !f.label.is_empty())
                .map(|f| (f.id.clone(), f.label.clone()))
                .collect();
            let mut locked_fields: Vec<(String, String)> = Vec::new();
            for def in &field_defs {
                if def.is_locked {
                    let reason = def
                        .lock_reason
                        .clone()
                        .unwrap_or_else(|| "Locked by workspace admin".to_owned());
                    if let Some(name) = def.field_name.as_deref() {
                        locked_fields.push((name.to_ascii_lowercase(), reason.clone()));
                    }
                    if !def.label.is_empty() {
                        locked_fields.push((def.label.clone(), reason.clone()));
                    }
                    locked_fields.push((def.id.clone(), reason));
                }
            }
            let pronouns = profile.pronouns.clone().filter(|p| !p.trim().is_empty());
            let mut fields = Vec::new();
            if let Some(map) = profile.fields.as_ref().and_then(|v| v.as_object()) {
                for (id, entry) in map {
                    let label = entry
                        .get("label")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| labels.get(id).cloned())
                        .unwrap_or_else(|| id.clone());
                    let entry_locked = entry
                        .get("is_locked")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                        || entry
                            .get("is_protected")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                    if entry_locked {
                        let reason = "Locked by workspace admin".to_owned();
                        if !locked_fields.iter().any(|(k, _)| k == &label || k == id) {
                            locked_fields.push((label.clone(), reason.clone()));
                            locked_fields.push((id.clone(), reason));
                        }
                    }
                    let val = entry
                        .get("value")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or_default();
                    if val.is_empty() {
                        continue;
                    }
                    fields.push((label, val.to_owned()));
                }
            }
            ctx.events.emit(Event::UserProfileLoaded {
                user,
                pronouns,
                fields,
                locked_fields,
            });
            Ok(())
        });
    }

    pub(super) fn set_user_photo(&self, filename: String, bytes: Vec<u8>) {
        let ctx = self.ctx();
        self.spawn("users.setPhoto", async move {
            ctx.backend.users_set_photo(filename, bytes).await?;
            Ok(())
        });
    }

    pub(super) fn create_usergroup(
        &self,
        name: String,
        handle: String,
        description: String,
        channels: Vec<ChannelId>,
        users: Vec<UserId>,
    ) {
        let ctx = self.ctx();
        self.spawn("usergroups.create", async move {
            let created = ctx
                .backend
                .create_usergroup(name, handle, description, channels)
                .await?;
            ctx.events.emit(Event::UsergroupCreated(created.clone()));
            let mut member_err = None;
            if !users.is_empty() {
                match ctx
                    .backend
                    .update_usergroup_users(created.id.clone(), users.clone())
                    .await
                {
                    Ok(_) => {
                        ctx.events.emit(Event::UsergroupUsersLoaded {
                            usergroup: created.id,
                            users,
                        });
                    }
                    Err(err) => {
                        member_err = Some(err);
                    }
                }
            }
            let refresh_res = refresh_usergroups(&ctx.backend, &ctx.events).await;
            if let Some(err) = member_err {
                ctx.events
                    .emit(Event::Error(format!("usergroups.users.update: {err}")));
            }
            refresh_res
        });
    }

    pub(super) fn update_usergroup(
        &self,
        usergroup: String,
        name: String,
        handle: String,
        description: String,
        channels: Option<Vec<ChannelId>>,
    ) {
        let ctx = self.ctx();
        self.spawn("usergroups.update", async move {
            let _ = ctx
                .backend
                .update_usergroup(usergroup, name, handle, description, channels)
                .await?;
            refresh_usergroups(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn invite_usergroup_to_channel(
        &self,
        channel: ChannelId,
        usergroup: crate::types::UsergroupId,
    ) {
        /// Slack's documented maximum user IDs per `conversations.invite` call.
        const MAX_INVITE_BATCH: usize = 1000;
        let ctx = self.ctx();
        let self_user = self
            .self_user_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.spawn("conversations.invite", async move {
            let group_users = ctx.backend.usergroup_users(usergroup).await?;
            let existing: HashSet<UserId> = ctx
                .backend
                .conversation_members(channel.clone())
                .await
                .unwrap_or_default()
                .into_iter()
                .collect();
            let to_invite: Vec<UserId> = group_users
                .into_iter()
                .filter(|u| self_user.as_ref() != Some(u) && !existing.contains(u))
                .collect();
            if to_invite.is_empty() {
                return Ok(());
            }
            let pre_read_state = snapshot_read_state(&ctx, &channel).await;
            let mut latest_conv = None;
            for chunk in to_invite.chunks(MAX_INVITE_BATCH) {
                let updated = ctx
                    .backend
                    .invite_to_channel_force(channel.clone(), chunk.to_vec(), true)
                    .await?;
                latest_conv = Some(updated);
            }
            if let Some(updated) = latest_conv {
                merge_conversation_preserving_read_state(&ctx, updated, pre_read_state).await?;
                ctx.events.emit(Event::Conversations(vec![channel]));
            }
            Ok(())
        });
    }

    pub(super) fn send_tickle(&self, reason: crate::rtm::TickleReason) {
        if self.stealth_mode.load(Ordering::Relaxed) {
            return;
        }
        if let Some(Err(err)) = self.rtm.as_ref().map(|r| r.tickle(reason.clone())) {
            tracing::debug!(%err, ?reason, "presence tickle skipped");
        }
    }

    pub(super) fn disable_usergroup(&self, usergroup: crate::types::UsergroupId) {
        let ctx = self.ctx();
        self.spawn("usergroups.disable", async move {
            let _ = ctx.backend.disable_usergroup(usergroup).await?;
            refresh_usergroups(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn enable_usergroup(&self, usergroup: crate::types::UsergroupId) {
        let ctx = self.ctx();
        self.spawn("usergroups.enable", async move {
            let _ = ctx.backend.enable_usergroup(usergroup).await?;
            refresh_usergroups(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn load_usergroup_users(&self, usergroup: crate::types::UsergroupId) {
        let ctx = self.ctx();
        self.spawn("usergroups.users.list", async move {
            let users = ctx.backend.usergroup_users(usergroup.clone()).await?;
            ctx.events
                .emit(Event::UsergroupUsersLoaded { usergroup, users });
            Ok(())
        });
    }

    pub(super) fn update_usergroup_users(
        &self,
        usergroup: crate::types::UsergroupId,
        users: Vec<UserId>,
    ) {
        let ctx = self.ctx();
        self.spawn("usergroups.users.update", async move {
            let _ = ctx
                .backend
                .update_usergroup_users(usergroup.clone(), users.clone())
                .await?;
            ctx.events
                .emit(Event::UsergroupUsersLoaded { usergroup, users });
            refresh_usergroups(&ctx.backend, &ctx.events).await
        });
    }

    pub(super) fn sign_out(&self) {
        let ctx = self.ctx();
        self.spawn("auth.revoke", async move {
            if let Err(err) = ctx.backend.auth_revoke().await {
                tracing::debug!(%err, "auth.revoke failed during sign out");
            }
            Ok(())
        });
    }

    pub(super) async fn backfill_channel(&mut self, channel: ChannelId, include_threads: bool) {
        if let Some(prev) = self.backfills.remove(&channel) {
            prev.abort();
        }
        // The channel goes ahead of a running workspace backfill, which continues after it.
        let then_workspace = self.explicit_backfill.take().and_then(|prev| {
            let running = !prev.handle.is_finished();
            prev.handle.abort();
            prev.workspace.filter(|_| running)
        });
        self.resume_for_explicit_start(false).await;
        let backfill = self.backfill.clone();
        let store = Arc::clone(&self.store);
        let ws = self.workspace.clone();
        if let Some(handle) = self.tasks.spawn(async move {
            let (lookup_ws, lookup_ch) = (ws.clone(), channel.clone());
            let name = with_store(&store, move |s| {
                Ok(s.conversation_summary(&lookup_ws, &lookup_ch)?
                    .and_then(|c| c.name))
            })
            .await
            .ok()
            .flatten();
            let goes_on = backfill
                .clone()
                .run_with_options(channel, name, include_threads)
                .await;
            if goes_on && let Some(threads) = then_workspace {
                let channels = archive_targets(&store, ws).await;
                backfill.run_workspace(channels, threads).await;
            }
        }) {
            self.explicit_backfill = Some(ExplicitBackfill {
                workspace: then_workspace,
                handle,
            });
        }
    }

    pub(super) async fn backfill_workspace(&mut self, include_threads: bool) {
        // A running one that already covers what is asked (threads, if they are) stands.
        let running = self.explicit_backfill.as_ref().is_some_and(|e| {
            e.workspace
                .is_some_and(|threads| threads || !include_threads)
                && !e.handle.is_finished()
        });
        // A running workspace backfill only needs un-pausing; its progress event says so.
        self.resume_for_explicit_start(running).await;
        if running {
            return;
        }
        if let Some(prev) = self.explicit_backfill.take() {
            prev.handle.abort();
        }
        self.spawn_workspace_backfill(include_threads, std::future::ready(()));
    }

    /// Starts the workspace archive backfill once `ready` resolves, keeping whatever pause is in
    /// effect: at launch `ready` is hydration, so the walk sees the boot conversation list.
    pub(in crate::client) fn spawn_workspace_backfill(
        &mut self,
        include_threads: bool,
        ready: impl Future<Output = ()> + Send + 'static,
    ) {
        let backfill = self.backfill.clone();
        let store = Arc::clone(&self.store);
        let ws = self.workspace.clone();
        self.explicit_backfill = self
            .tasks
            .spawn(async move {
                ready.await;
                let channels = archive_targets(&store, ws).await;
                backfill.run_workspace(channels, include_threads).await;
            })
            .map(|handle| ExplicitBackfill {
                workspace: Some(include_threads),
                handle,
            });
    }

    /// An explicit start overrides a pause, the stored one included; `announce` emits the
    /// resumed progress (a fresh run announces its own).
    async fn resume_for_explicit_start(&self, announce: bool) {
        if !self.backfill.control.is_paused() {
            return;
        }
        let snap = self.backfill.control.resume();
        if announce {
            self.events.emit(Event::BackfillProgress(snap));
        }
        self.store_backfill_paused(false).await;
    }

    pub(super) async fn pause_backfill(&mut self) {
        let snap = self.backfill.control.pause();
        self.events.emit(Event::BackfillProgress(snap));
        self.store_backfill_paused(true).await;
    }

    pub(super) async fn resume_backfill(&mut self) {
        let snap = self.backfill.control.resume();
        self.events.emit(Event::BackfillProgress(snap));
        self.store_backfill_paused(false).await;
        // A pause can outlive the run it held: resuming then starts one.
        if self
            .explicit_backfill
            .as_ref()
            .is_none_or(|e| e.handle.is_finished())
        {
            self.spawn_workspace_backfill(true, std::future::ready(()));
        }
    }

    /// Stores whether the user has the archive backfill paused, so the next launch starts it the
    /// same way. Written in command order, so the last pause or resume wins.
    async fn store_backfill_paused(&self, paused: bool) {
        let ws = self.workspace.clone();
        let value = if paused { "true" } else { "false" };
        if let Err(err) = with_store(&self.store, move |s| {
            s.set_local(&ws, BACKFILL_PAUSED_KEY, value)
        })
        .await
        {
            self.events.report("backfill pause", err);
        }
    }

    pub(super) fn query_backfill_progress(&self) {
        let store = Arc::clone(&self.store);
        let ws = self.workspace.clone();
        let control = self.backfill.control.clone();
        let synced = Arc::clone(&self.backfill.synced);
        let events = self.events.clone();
        // Judged like the run in flight, else like the launch run (threads included).
        let threads = self
            .explicit_backfill
            .as_ref()
            .and_then(|e| e.workspace)
            .unwrap_or(true);
        self.tasks.spawn(async move {
            let (channels, msg_counts) = with_store(&store, move |s| {
                Ok((archive_targets_in(s, &ws)?, s.channel_message_counts(&ws)?))
            })
            .await
            .unwrap_or_default();
            let spans = synced
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let snap = control.sync_inventory(&channels, &spans, &msg_counts, false, threads);
            events.emit(Event::BackfillProgress(snap));
        });
    }
}

/// The conversations an archive backfill walks: every member channel, DM and group DM, by name.
fn archive_targets_in(
    store: &Store,
    ws: &TeamId,
) -> crate::store::Result<Vec<(ChannelId, Option<String>)>> {
    let mut convs = store.conversations(ws)?;
    convs.retain(|c| c.is_member || c.is_im || c.is_mpim);
    convs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(convs.into_iter().map(|c| (c.id, c.name)).collect())
}

/// [`archive_targets_in`] off the async runtime; an unreadable store walks nothing.
async fn archive_targets(store: &SharedStore, ws: TeamId) -> Vec<(ChannelId, Option<String>)> {
    with_store(store, move |s| archive_targets_in(s, &ws))
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(%err, "could not list the conversations to back up");
            Vec::new()
        })
}

async fn refresh_usergroups<B: Backend>(backend: &B, events: &Emitter) -> Result<(), CoreError> {
    match backend.usergroups().await {
        Ok(groups) => {
            events.emit(Event::Usergroups(groups));
            Ok(())
        }
        Err(e) if e.is_auth_expired() => Err(e.into()),
        Err(e) => {
            tracing::warn!(%e, "usergroups.list refresh failed");
            Ok(())
        }
    }
}

async fn update_stored_conversation<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
    mutate: impl FnOnce(&mut slackless_types::Conversation) + Send + 'static,
) -> Result<(), CoreError> {
    let id = channel.clone();
    let ws = ctx.workspace.clone();
    with_store(&ctx.store, move |s| {
        if let Some(mut conv) = s.conversation(&ws, &id)? {
            mutate(&mut conv);
            s.upsert_conversation(&ws, &conv)?;
        }
        Ok(())
    })
    .await?;
    ctx.events.emit(Event::Conversations(vec![channel]));
    Ok(())
}

async fn refresh_sections<B: Backend>(ctx: &TaskCtx<B>) -> Result<(), CoreError> {
    let sections = ctx.backend.channel_sections().await?;
    let ws = ctx.workspace.clone();
    with_store(&ctx.store, move |s| s.replace_sections(&ws, &sections)).await?;
    ctx.events.emit(Event::SidebarChanged);
    Ok(())
}

async fn refresh_conversation_if_ok<B: Backend>(
    ctx: &TaskCtx<B>,
    channel: ChannelId,
) -> Result<(), CoreError> {
    let pre_read_state = snapshot_read_state(ctx, &channel).await;
    match ctx.backend.conversation_info(channel.clone()).await {
        Ok(fresh) => {
            merge_conversation_preserving_read_state(ctx, fresh, pre_read_state).await?;
        }
        Err(e) if e.is_auth_expired() => return Err(e.into()),
        Err(e) => tracing::debug!(%channel, %e, "post-tab-edit conversations.info failed"),
    }
    ctx.events.emit(Event::Conversations(vec![channel]));
    Ok(())
}

/// Slack's answer to a do-not-disturb write, for [`Event::SelfDndAnswered`]: the status, or the
/// error (Slack's own error code when Slack refused the write).
fn dnd_answer(
    answer: &crate::api::Result<crate::types::DndStatus>,
) -> Result<crate::types::DndStatus, String> {
    match answer {
        Ok(status) => Ok(status.clone()),
        Err(crate::api::ApiError::Slack(code)) => Err(code.clone()),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether the app recovers on its own from Slack refusing a do-not-disturb write, so the user
/// is not told: a snooze too long (asked again a day at a time), or no snooze left to end.
fn dnd_refusal_recovered(error: &crate::api::ApiError) -> bool {
    matches!(error, crate::api::ApiError::Slack(code) if code == "too_long" || code == "snooze_not_active")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::{FakeBackend, fake_core_parts};

    #[tokio::test]
    async fn pref_mutations_serialize_through_ordered_queue() {
        let fake = FakeBackend::default();
        let (store, events, mut rx) = fake_core_parts();
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_NOTIFY");
        let media_tx = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY).0;
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        // Block the shared ordering chain so we can verify pref mutations wait in FIFO order.
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        *core
            .sections_order
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(gate_rx);

        core.set_notify_level(ch.clone(), NotifyLevel::Muted);
        core.set_notify_level(ch.clone(), NotifyLevel::Everything);
        core.set_global_notification_pref(
            "global_channels_in_activity".into(),
            "true".into(),
            false,
        );
        core.set_user_pref("display_real_names".into(), "true".into());

        // Give spawned tasks a chance to poll; none may run before the gate releases.
        tokio::task::yield_now().await;
        assert!(
            fake.notification_calls().is_empty(),
            "ordered pref writes must wait for prior queued work"
        );

        drop(gate_tx);

        // Expect 4 SidebarChanged events (one per mutation, in strict order).
        for _ in 0..4 {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(3), rx.next())
                .await
                .expect("SidebarChanged within timeout")
                .expect("event stream open");
            assert_eq!(ev, Event::SidebarChanged);
        }

        let calls = fake.notification_calls();
        let muted_writes = NotifyLevel::Muted.writes();
        let everything_writes = NotifyLevel::Everything.writes();
        assert_eq!(
            calls.len(),
            muted_writes.len() + everything_writes.len(),
            "expected Muted writes followed by Everything writes"
        );
        for (i, &(name, value)) in muted_writes.iter().enumerate() {
            assert_eq!(calls[i], (ch.clone(), name, value));
        }
        for (i, &(name, value)) in everything_writes.iter().enumerate() {
            assert_eq!(calls[muted_writes.len() + i], (ch.clone(), name, value));
        }

        let prefs = store.lock().unwrap().prefs(&ws).unwrap().expect("prefs");
        assert_eq!(
            crate::notify::notify_levels(&prefs)
                .get(&ch)
                .copied()
                .unwrap_or(NotifyLevel::Everything),
            NotifyLevel::Everything,
            "the newer notify level must win in stored prefs"
        );
        assert_eq!(prefs["display_real_names"], serde_json::json!(true));

        core.shutdown().await;
    }

    #[tokio::test]
    async fn fetch_history_after_hitting_floor_before_tail_does_not_verify_tail() {
        let base = 1_700_000_000_i64;
        let t = |i: i64| Ts::from(format!("{}.000100", base + i * 10));
        let mk = |ch: &ChannelId, i: i64| Message {
            ts: t(i),
            channel: Some(ch.clone()),
            user: Some(UserId::from("U1")),
            text: format!("msg-{i}"),
            ..Default::default()
        };

        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_AFTER_UNVERIFIED");
        let fake = FakeBackend::default();
        // FakeBackend::history_page_after returns 2 messages per page with a next_cursor when more
        // remain: after=T7 yields [T8, T10] with `reached_tail = false` (T15, T20 remain).
        fake.set_channel_history(
            ch.clone(),
            vec![mk(&ch, 8), mk(&ch, 10), mk(&ch, 15), mk(&ch, 20)],
        );

        let (store, events, mut rx) = fake_core_parts();
        {
            let mut s = store.lock().unwrap();
            s.upsert_history_page(&ws, &ch, &[mk(&ch, 10), mk(&ch, 20)], base + 500)
                .unwrap();
            s.mark_history_tails_unverified(&ws).unwrap();
        }

        let media_tx = mpsc::channel(HUDDLE_MEDIA_CHANNEL_CAPACITY).0;
        let mut core = Core::new(
            fake.clone(),
            Arc::clone(&store),
            ws.clone(),
            events,
            media_tx,
        )
        .await;

        core.fetch_history_after(ch.clone(), t(7), 1);
        let ev = tokio::time::timeout(std::time::Duration::from_secs(3), rx.next())
            .await
            .expect("HistoryNewerLoaded within timeout")
            .expect("event stream open");
        match ev {
            Event::HistoryNewerLoaded {
                connected_to_store,
                reached_tail,
                ..
            } => {
                assert_eq!(connected_to_store, Some(t(8)));
                assert!(!reached_tail);
            }
            other => panic!("expected HistoryNewerLoaded, got {other:?}"),
        }

        let state = store
            .lock()
            .unwrap()
            .history_floor_state(&ws, &ch)
            .unwrap()
            .expect("floor state");
        assert_eq!(state.floor, t(8));
        assert_eq!(state.tail, t(20));
        assert!(
            !state.tail_verified,
            "forward scroll page with reached_tail = false must not verify tail"
        );

        core.shutdown().await;
    }

    #[tokio::test]
    async fn set_channel_topic_preserves_newer_and_in_flight_read_state() {
        use crate::client::regression_test_support::{RegressionBackend, new_core, next_event};
        use crate::types::Conversation;
        use crate::types::conversation::{Latest, TopicPurpose};

        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_TOPIC");
        let t50 = Ts::from("1700000050.000100");
        let t100 = Ts::from("1700000100.000100");

        let backend = RegressionBackend::default();
        let (mut core, store, mut rx) = new_core(backend.clone()).await;

        // 1. Stale snapshot returned by conversations.setTopic must not rewind T100 -> T50 or
        //    overwrite unread_count = 0 with 3.
        {
            store
                .lock()
                .expect("store lock")
                .upsert_conversation(
                    &ws,
                    &Conversation {
                        id: ch.clone(),
                        is_channel: true,
                        is_member: true,
                        last_read: Some(t100.clone()),
                        unread_count: Some(0),
                        unread_count_display: Some(0),
                        latest: Some(Latest::Ts(t100.clone())),
                        ..Default::default()
                    },
                )
                .expect("seed channel");
        }
        {
            backend
                .state
                .lock()
                .expect("backend lock")
                .set_topic_response = Some(Conversation {
                id: ch.clone(),
                is_channel: true,
                is_member: true,
                topic: Some(TopicPurpose {
                    value: "updated topic".into(),
                    ..Default::default()
                }),
                last_read: Some(t50.clone()),
                unread_count: Some(3),
                unread_count_display: Some(3),
                latest: Some(Latest::Ts(t50.clone())),
                ..Default::default()
            });
        }

        core.set_channel_topic(ch.clone(), "updated topic".into());
        assert_eq!(
            next_event(&mut rx).await,
            Event::Conversations(vec![ch.clone()])
        );

        {
            let s = store.lock().expect("store lock");
            let stored = s
                .conversation(&ws, &ch)
                .expect("read channel")
                .expect("channel exists");
            assert_eq!(stored.last_read, Some(t100.clone()));
            assert_eq!(stored.unread_count, Some(0));
            assert_eq!(stored.unread_count_display, Some(0));
            assert_eq!(
                stored.topic.as_ref().map(|t| t.value.as_str()),
                Some("updated topic"),
                "updated topic metadata must still merge"
            );
        }

        // 2. An in-flight Mark Unread rewinding T100 -> T50 while set_topic is in flight must not
        //    be clobbered back to T100 when set_topic returns its pre-rewind snapshot.
        {
            let store_hook = Arc::clone(&store);
            let ws_hook = ws.clone();
            let ch_hook = ch.clone();
            let t50_hook = t50.clone();
            let mut st = backend.state.lock().expect("backend lock");
            st.on_set_topic = Some(Arc::new(move || {
                let mut s = store_hook.lock().expect("store lock");
                crate::reducer::update_conversation_last_read(
                    &mut s,
                    &ws_hook,
                    &ch_hook,
                    t50_hook.clone(),
                    None,
                )
                .expect("apply in-flight mark unread");
            }));
            st.set_topic_response = Some(Conversation {
                id: ch.clone(),
                is_channel: true,
                is_member: true,
                topic: Some(TopicPurpose {
                    value: "second topic".into(),
                    ..Default::default()
                }),
                last_read: Some(t100),
                unread_count: Some(0),
                unread_count_display: Some(0),
                ..Default::default()
            });
        }

        core.set_channel_topic(ch.clone(), "second topic".into());
        assert_eq!(
            next_event(&mut rx).await,
            Event::Conversations(vec![ch.clone()])
        );

        {
            let s = store.lock().expect("store lock");
            let stored = s
                .conversation(&ws, &ch)
                .expect("read channel")
                .expect("channel exists");
            assert_eq!(
                stored.last_read,
                Some(t50),
                "in-flight Mark Unread must survive concurrent set_channel_topic"
            );
            assert_eq!(
                stored.topic.as_ref().map(|t| t.value.as_str()),
                Some("second topic")
            );
        }

        core.shutdown().await;
    }
}
