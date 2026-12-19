//! Realtime websocket event handling, channel/user resolution, and presence tracking.

use super::*;

/// Slack's recommended ceiling for one `presence_sub` frame.
const PRESENCE_SUB_MAX: usize = 500;
/// Built-in Slackbot user id (`dnd.info` and `users.getPresence` reject it with `user_not_found`).
const SLACKBOT_USER_ID: &str = "USLACKBOT";

impl<B: Backend> Core<B> {
    /// Starts (or restarts) the backfill of `channel`, newest page first.
    pub(super) fn open(&mut self, channel: ChannelId) {
        if self
            .backfills
            .get(&channel)
            .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        if let Some(abort) = self.tasks.spawn(self.backfill.clone().run(channel.clone())) {
            self.backfills.insert(channel, abort);
        }
    }

    pub(super) async fn on_rtm(&mut self, event: RtmEvent) {
        match event {
            RtmEvent::State(state) => {
                // Subscriptions last one websocket session: (re)subscribe on every `hello`.
                match &state {
                    ConnectionState::Connected { .. } => {
                        let reconnected = self.has_connected_once;
                        self.has_connected_once = true;
                        self.is_offline = false;
                        self.conn_epoch.fetch_add(1, Ordering::SeqCst);
                        // Mark every channel's tail unverified synchronously on EVERY connect
                        // (including cold launch) before any live RTM message arrives on the new
                        // session so live writes cannot advance `tail_ts` across a gap before the
                        // first history page runs.
                        let ws = self.workspace.clone();
                        if let Err(err) =
                            with_store(&self.store, move |s| s.mark_history_tails_unverified(&ws))
                                .await
                        {
                            tracing::warn!(
                                %err,
                                "failed to mark history tails unverified on connect"
                            );
                        }
                        self.backfill.control.connection_restored();
                        self.subscribe_dm_presence();
                        if reconnected {
                            let ctx = self.ctx();
                            let tasks = self.tasks.clone();
                            let conversations_asked = Arc::clone(&self.conversations_asked);
                            self.spawn("reconnect counts", async move {
                                let counts_epoch = ctx.conn_epoch.load(Ordering::SeqCst);
                                let counts = ctx.backend.counts().await?;
                                let counts_dm_ids: Vec<ChannelId> = counts
                                    .mpims
                                    .iter()
                                    .chain(&counts.ims)
                                    .map(|entry| entry.id.clone())
                                    .collect();
                                let targets = select_prefetch_targets(&counts);
                                ctx.events.emit(Event::Counts(Box::new(counts)));
                                let dm_ctx = ctx.clone();
                                let dm_events = ctx.events.clone();
                                spawn_tracked(&tasks, &dm_events, "reconnect dms", async move {
                                    hydrate_missing_dm_metadata(
                                        dm_ctx,
                                        conversations_asked,
                                        counts_dm_ids,
                                    )
                                    .await
                                });
                                prefetch_targets(ctx, targets, true, counts_epoch).await
                            });
                        }
                        let in_mem: Vec<(i64, QueuedMutation)> =
                            self.offline_queue.drain(..).collect();
                        let drained_ids: HashSet<i64> = in_mem.iter().map(|(id, _)| *id).collect();
                        if !in_mem.is_empty() {
                            self.events.emit(Event::OfflineQueueChanged(0));
                        }
                        // Recover any persisted `offline_queue` rows left behind by an earlier
                        // failed/AuthExpired flush, drop any drained rows that were discarded
                        // while waiting on `offline_flush_lock`, and sort persisted rows by
                        // ascending SQLite id so FIFO order is preserved even across reconnect
                        // flaps.
                        let ctx = self.ctx();
                        let stealth_mode = Arc::clone(&self.stealth_mode);
                        let offline_flush_lock = Arc::clone(&self.offline_flush_lock);
                        let emitted_zero = !in_mem.is_empty();
                        self.tasks.spawn(async move {
                            let _guard = offline_flush_lock.lock().await;
                            let ws = ctx.workspace.clone();
                            let (mut combined, live_ids): (
                                Vec<(i64, QueuedMutation)>,
                                Option<HashSet<i64>>,
                            ) = match with_store(&ctx.store, move |s| s.list_offline(&ws)).await {
                                Ok(rows) => {
                                    let live_ids: HashSet<i64> =
                                        rows.iter().map(|(id, _)| *id).collect();
                                    let persisted = rows
                                        .into_iter()
                                        .filter(|(id, _)| !drained_ids.contains(id))
                                        .filter_map(|(id, payload)| {
                                            serde_json::from_str::<QueuedMutation>(&payload)
                                                .ok()
                                                .map(|m| (id, m))
                                        })
                                        .collect();
                                    (persisted, Some(live_ids))
                                }
                                Err(_) => (Vec::new(), None),
                            };
                            let still_pending = in_mem.into_iter().filter(|(id, _)| {
                                *id <= 0 || live_ids.as_ref().is_none_or(|ids| ids.contains(id))
                            });
                            combined.extend(still_pending);
                            combined.sort_by_key(|(id, _)| (*id <= 0, *id));
                            if !combined.is_empty() {
                                if !emitted_zero {
                                    ctx.events.emit(Event::OfflineQueueChanged(0));
                                }
                                Self::run_queued_mutations_batch(
                                    ctx,
                                    stealth_mode,
                                    combined,
                                    false,
                                )
                                .await;
                            }
                        });
                        self.outbox_retry.reset();
                        self.flush_outbox();
                    }
                    ConnectionState::Reconnecting {
                        attempt,
                        delay,
                        reason,
                    } => {
                        tracing::warn!(
                            workspace = %self.workspace,
                            attempt,
                            delay_ms = delay.as_millis() as u64,
                            %reason,
                            "workspace RTM reconnecting"
                        );
                        self.is_offline = true;
                    }
                    ConnectionState::Disconnected { reason } => {
                        tracing::warn!(
                            workspace = %self.workspace,
                            %reason,
                            "workspace RTM disconnected"
                        );
                        self.is_offline = true;
                    }
                    ConnectionState::Connecting => {}
                }
                self.events.emit(Event::Connection(state));
            }
            RtmEvent::Event(mut event) => {
                match &event {
                    SlackEvent::ManualPresenceChange(m) => {
                        if let Some(me) = self
                            .self_user_id
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone()
                        {
                            self.events.emit(Event::Presence {
                                users: vec![me],
                                presence: m.presence.clone(),
                            });
                        }
                    }
                    SlackEvent::DndUpdated(ev) => {
                        self.events
                            .emit(Event::SelfDndUpdated(ev.dnd_status.clone()));
                    }
                    SlackEvent::DndUpdatedUser(ev) => {
                        if let Some(user) = &ev.user {
                            self.events.emit(Event::DndPaused {
                                user: user.clone(),
                                paused: ev.dnd_status.paused(now_epoch_secs()),
                            });
                        }
                    }
                    SlackEvent::ShRoomJoin(ev)
                    | SlackEvent::ShRoomUpdate(ev)
                    | SlackEvent::ShRoomLeave(ev) => {
                        let ended = !ev.room.is_active();
                        let participants = ev.room.participants.clone();
                        let topic = ev.room.name.clone();
                        let background_id = ev.room.background_id.clone();
                        let thread_root_ts = ev
                            .room
                            .thread_root_ts
                            .clone()
                            .filter(|ts| !ts.as_str().trim().is_empty());
                        for channel in ev.target_channels() {
                            self.events.emit(Event::Huddle(HuddleEvent::Updated {
                                channel,
                                participants: participants.clone(),
                                ended,
                                topic: topic.clone(),
                                background_id: background_id.clone(),
                                thread_root_ts: thread_root_ts.clone(),
                            }));
                        }
                    }
                    SlackEvent::HuddleInvite(inv) => {
                        if !inv.channel_id.as_str().is_empty()
                            && !inv.sender_user_id.as_str().is_empty()
                        {
                            self.events.emit(Event::Huddle(HuddleEvent::Invite {
                                channel: inv.channel_id.clone(),
                                inviter: inv.sender_user_id.clone(),
                                call_id: inv.call_id.clone(),
                            }));
                        }
                    }
                    SlackEvent::HuddleInviteCancel(cancel) => {
                        self.events
                            .emit(Event::Huddle(HuddleEvent::InviteCancelled {
                                channel: (!cancel.channel_id.as_str().is_empty())
                                    .then(|| cancel.channel_id.clone()),
                                call_id: None,
                            }));
                    }
                    SlackEvent::SubteamSelfAdded(ev) if !ev.subteam_id.as_str().is_empty() => {
                        self.events.emit(Event::SelfUsergroupChanged {
                            usergroup: ev.subteam_id.clone(),
                            added: true,
                        });
                    }
                    SlackEvent::SubteamSelfRemoved(ev) if !ev.subteam_id.as_str().is_empty() => {
                        self.events.emit(Event::SelfUsergroupChanged {
                            usergroup: ev.subteam_id.clone(),
                            added: false,
                        });
                    }
                    _ => {}
                }
                if matches!(&event, SlackEvent::EmojiChanged(_)) {
                    let ctx = self.ctx();
                    self.spawn("emoji.list", async move {
                        let emoji = ctx.backend.custom_emoji().await?;
                        let pairs: Vec<(String, String)> = emoji.into_iter().collect();
                        let ws = ctx.workspace.clone();
                        with_store(&ctx.store, move |s| s.replace_custom_emoji(&ws, &pairs))
                            .await?;
                        ctx.events.emit(Event::SidebarChanged);
                        Ok(())
                    });
                }
                if let SlackEvent::Unknown { r#type, raw } = &event {
                    if matches!(
                        r#type.as_str(),
                        "saved_added"
                            | "saved_updated"
                            | "saved_deleted"
                            | "saved_clear"
                            | "saved_due"
                    ) {
                        self.fetch_saved();
                    } else if r#type == "commands_changed" {
                        let ctx = self.ctx();
                        self.spawn("client.appCommands", async move {
                            let commands = ctx.backend.app_commands().await?;
                            ctx.events.emit(Event::AppCommands(commands));
                            Ok(())
                        });
                    } else if r#type == "user_status_changed" {
                        if let Some(user_val) = raw.get("user")
                            && let Ok(user) =
                                serde_json::from_value::<crate::types::User>(user_val.clone())
                        {
                            let id = user.id.clone();
                            let ws = self.workspace.clone();
                            if let Err(err) =
                                with_store(&self.store, move |s| s.upsert_user(&ws, &user)).await
                            {
                                tracing::warn!(%err, "failed to store user_status_changed");
                            }
                            self.events.emit(Event::UsersChanged(vec![id]));
                        }
                    } else if matches!(
                        r#type.as_str(),
                        "view_opened" | "view_open" | "view_updated" | "view_update"
                    ) {
                        let view = merge_view_envelope(raw);
                        if view.get("type").and_then(serde_json::Value::as_str) == Some("home") {
                            self.events.emit(Event::AppHomeUpdated(view));
                        } else if matches!(r#type.as_str(), "view_updated" | "view_update") {
                            self.events.emit(Event::ModalUpdated(view));
                        } else {
                            self.events.emit(Event::ModalOpened(view));
                        }
                    } else if matches!(r#type.as_str(), "view_closed" | "view_close") {
                        let id = raw
                            .get("view")
                            .and_then(|v| v.get("id"))
                            .or_else(|| raw.get("view_id"))
                            .or_else(|| raw.get("root_view_id"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        self.events.emit(Event::ModalClosed(id));
                    } else if r#type == "dialog_opened" {
                        let client_token = raw
                            .get("client_token")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        let dialog_id = raw
                            .get("dialog_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        // Only fetch and open dialogs triggered by this client's own request
                        // (`docs/research/api-apps-blocks.md:528`).
                        if !dialog_id.is_empty() && self.matches_recent_client_token(client_token) {
                            if let Some(inline) = raw.get("dialog").filter(|v| v.is_object())
                                && let Ok(dialog) = serde_json::from_value::<
                                    slackless_types::LegacyDialog,
                                >(inline.clone())
                            {
                                self.events.emit(Event::LegacyDialogOpened {
                                    dialog_id,
                                    dialog: Box::new(dialog),
                                });
                            } else {
                                let ctx = self.ctx();
                                self.spawn("dialog.get", async move {
                                    let dialog = ctx.backend.dialog_get(dialog_id.clone()).await?;
                                    ctx.events.emit(Event::LegacyDialogOpened {
                                        dialog_id,
                                        dialog: Box::new(dialog),
                                    });
                                    Ok(())
                                });
                            }
                        }
                    }
                }
                let refresh_channel = refresh_target(&event);
                let lifecycle_hydrate = lifecycle_hydrate_target(&event);
                let deferred_bot = self.attach_cached_bot_profile(&mut event);
                self.unfurls.resolve(event_messages(&event));
                let posted = posted_message(&event);
                let posted_channel = posted.as_ref().map(|(ch, _)| ch.clone());
                let ws = self.workspace.clone();
                let store_res = with_store_opt(&self.store, move |s| {
                    let changed = apply_event(s, &ws, event);
                    let mut hydrate = None;
                    if let Some((ch, mark_open)) = lifecycle_hydrate {
                        let needs = match s.conversation(&ws, &ch) {
                            Ok(None) => true,
                            Ok(Some(c)) => {
                                c.kind() == ConversationKind::Mpim && c.members.is_empty()
                            }
                            Err(_) => false,
                        };
                        if needs {
                            hydrate = Some((ch, mark_open));
                        }
                    } else if let Some(ch) = posted_channel {
                        let needs = match s.conversation(&ws, &ch) {
                            Ok(None) => true,
                            Ok(Some(c)) => {
                                (c.kind() == ConversationKind::Mpim && c.members.is_empty())
                                    || (c.kind() == ConversationKind::Im && !c.is_open)
                            }
                            Err(_) => false,
                        };
                        if needs {
                            hydrate = Some((ch, true));
                        }
                    }
                    (changed, hydrate)
                })
                .await;
                let (changed, hydrate_target) = store_res.unwrap_or((None, None));
                if let Some(changed) = changed {
                    self.events.emit(changed);
                }
                if let Some(channel) = refresh_channel {
                    self.refresh_conversation(channel);
                }
                if let Some((channel, message)) = posted {
                    self.events.emit(Event::MessagePosted { channel, message });
                }
                if let Some((channel, mark_open)) = hydrate_target {
                    self.hydrate_conversation(channel, mark_open);
                }
                // Resolve unknown bot profiles asynchronously AFTER storing the message so live
                // HTTP `bots.info` never blocks the RTM `select!` loop.
                if let Some((bot, msg_ref)) = deferred_bot {
                    self.spawn_fetch_bot_profile(bot, msg_ref);
                }
            }
        }
    }

    /// Attach a cached bot profile synchronously when available; otherwise claim `bot` in
    /// `bots_asked` and return `(bot, optional_message_ref)` so the caller spawns `bots.info`
    /// asynchronously off the RTM event loop.
    fn attach_cached_bot_profile(
        &mut self,
        event: &mut SlackEvent,
    ) -> Option<(BotId, Option<(ChannelId, Ts)>)> {
        let (channel, message) = match event {
            SlackEvent::Message(MessageEvent::Message(message)) => {
                (message.channel.clone(), message.as_mut())
            }
            SlackEvent::Message(MessageEvent::Changed(changed)) => {
                (changed.channel.clone(), changed.message.as_mut())
            }
            SlackEvent::Message(MessageEvent::Replied(replied)) => {
                (replied.channel.clone(), replied.message.as_deref_mut()?)
            }
            _ => return None,
        };
        let bot = message
            .bot_id
            .clone()
            .filter(|_| message.bot_profile.is_none())?;
        if let Some(profile) = self
            .bots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&bot)
            .cloned()
        {
            message.bot_profile = Some(profile);
            return None;
        }
        if !self
            .bots_asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(bot.clone())
        {
            return None;
        }
        let msg_ref = channel.map(|ch| (ch, message.ts.clone()));
        Some((bot, msg_ref))
    }

    /// Re-fetches a conversation whose event carries only its id, merging into the store so
    /// existing metadata is never clobbered by partial payloads.
    pub(super) fn refresh_conversation(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("conversations.info", async move {
            let conversation = ctx.backend.conversation_info(channel.clone()).await?;
            let ws = ctx.workspace.clone();
            let ch = channel.clone();
            let changed = with_store(&ctx.store, move |s| {
                let before = s.conversation(&ws, &ch)?;
                s.merge_conversation(&ws, &conversation)?;
                let after = s.conversation(&ws, &ch)?;
                Ok(conversation_snapshot_changed(
                    before.as_ref(),
                    after.as_ref(),
                ))
            })
            .await?;
            if changed {
                ctx.events.emit(Event::Conversations(vec![channel]));
            }
            Ok(())
        });
    }

    /// Hydrates a conversation discovered live (via an incoming message or `mpim_joined` /
    /// `mpim_open` / `im_open` / `group_joined`), including `conversations.members` for MPIMs so
    /// group DM titles, avatars, and sidebar entries land immediately. Deduplicated per channel
    /// while in flight; transient failures release the id so later activity can retry.
    pub(super) fn hydrate_conversation(&self, channel: ChannelId, mark_open_if_dm: bool) {
        {
            let mut asked = self
                .conversations_asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !asked.insert(channel.clone()) {
                return;
            }
        }
        let ctx = self.ctx();
        let conversations_asked = Arc::clone(&self.conversations_asked);
        self.spawn("conversations.info", async move {
            let (conversation, members_incomplete) =
                match fetch_hydrated_conversation(&ctx.backend, &channel, mark_open_if_dm).await {
                    Ok(res) => res,
                    Err(e) => {
                        if crate::outbox::is_transient_send_error(&e) || e.is_auth_expired() {
                            conversations_asked
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&channel);
                        }
                        return Err(e.into());
                    }
                };
            let ws = ctx.workspace.clone();
            with_store(&ctx.store, move |s| {
                s.merge_conversation(&ws, &conversation)
            })
            .await?;
            if !members_incomplete {
                conversations_asked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&channel);
            }
            ctx.events.emit(Event::Conversations(vec![channel]));
            Ok(())
        });
    }

    /// Open-time `conversations.info` + `conversations.members` refresh.
    pub(super) fn merge_channel_info(&self, channel: ChannelId) {
        let ctx = self.ctx();
        let teams_asked = Arc::clone(&self.teams_asked);
        self.spawn("conversations.info", async move {
            // Snapshot stored read/unread state BEFORE calling `conversations.info` so that
            // any concurrent RTM `channel_marked` / outbound `mark_read` / `mark_unread` landing
            // while `conversations.info` + `conversations.members` + `team_connections` are in
            // flight is never clobbered by the older snapshot.
            let (ws_pre, ch_pre) = (ctx.workspace.clone(), channel.clone());
            let pre_fetch_read_state = with_store(&ctx.store, move |s| {
                Ok(s.conversation(&ws_pre, &ch_pre)?
                    .map(|c| (c.last_read, c.unread_count, c.unread_count_display))
                    .unwrap_or_default())
            })
            .await
            .unwrap_or_default();
            let mut fresh = match ctx.backend.conversation_info(channel.clone()).await {
                Ok(fresh) => fresh,
                Err(e) => {
                    ctx.events.emit(Event::ConversationInfo {
                        channel,
                        num_members: None,
                        num_apps: None,
                        members: Vec::new(),
                    });
                    return Err(e.into());
                }
            };
            let mut members = Vec::new();
            let mut num_apps = None;
            let mut external_teams: Vec<TeamId> = fresh.external_team_ids(Some(&ctx.workspace));
            if let Some(host) = fresh.host_team_id()
                && host != ctx.workspace
                && !external_teams.contains(&host)
            {
                external_teams.push(host);
            }
            for pending in &fresh.pending_connected_team_ids {
                if *pending != ctx.workspace && !external_teams.contains(pending) {
                    external_teams.push(pending.clone());
                }
            }
            let is_shared_channel = fresh.is_external_connect() || fresh.is_org_shared;
            match ctx.backend.conversation_members(channel.clone()).await {
                Ok(listed) => {
                    let ws2 = ctx.workspace.clone();
                    let (counts, teams, listed) = with_store(&ctx.store, move |s| {
                        let counts = s.member_counts(&ws2, &listed)?;
                        let teams = if is_shared_channel {
                            s.member_team_ids(&ws2, &listed)?
                        } else {
                            Vec::new()
                        };
                        Ok((counts, teams, listed))
                    })
                    .await?;
                    fresh.num_members = Some(counts.humans);
                    num_apps = Some(counts.apps);
                    for team in teams {
                        if team != ctx.workspace && !external_teams.contains(&team) {
                            external_teams.push(team);
                        }
                    }
                    if fresh.kind() == ConversationKind::Mpim && !listed.is_empty() {
                        fresh.members = listed.clone();
                    }
                    members = listed;
                }
                Err(e) if e.is_auth_expired() => return Err(e.into()),
                Err(e) => tracing::debug!(%channel, %e, "conversation_members failed"),
            }
            // Enrich connected organization records via `conversations.teamConnections` when
            // available; non-fatal if Slack restricts or omits it on the current workspace.
            let mut resolved_conn_teams = Vec::new();
            if fresh.is_external_connect() {
                match ctx.backend.team_connections(channel.clone()).await {
                    Ok(conns) => {
                        for team in conns
                            .connections
                            .into_iter()
                            .chain(conns.pending_connections)
                        {
                            if !team.id.as_str().is_empty() {
                                external_teams.retain(|id| id != &team.id);
                                resolved_conn_teams.push(team);
                            }
                        }
                    }
                    Err(e) if e.is_auth_expired() => return Err(e.into()),
                    Err(e) => tracing::debug!(%channel, %e, "team_connections failed"),
                }
            }
            let num_members = fresh.num_members;
            let resolved_any_conn_team = !resolved_conn_teams.is_empty();
            let ws2 = ctx.workspace.clone();
            let snapshot_changed = with_store(&ctx.store, move |s| {
                let before = s.conversation(&ws2, &fresh.id)?;
                if let Some(ref stored) = before {
                    let current_read_state = (
                        stored.last_read.clone(),
                        stored.unread_count,
                        stored.unread_count_display,
                    );
                    let read_state_changed_in_flight = current_read_state != pre_fetch_read_state;
                    let stored_last_read_is_newer = stored
                        .last_read
                        .as_ref()
                        .zip(fresh.last_read.as_ref())
                        .is_some_and(|(stored_lr, fresh_lr)| stored_lr > fresh_lr);
                    let stored_latest_is_newer = stored
                        .latest
                        .as_ref()
                        .zip(fresh.latest.as_ref())
                        .is_some_and(|(stored_latest, fresh_latest)| {
                            stored_latest.ts() > fresh_latest.ts()
                        });
                    if read_state_changed_in_flight || stored_last_read_is_newer {
                        fresh.last_read = None;
                        fresh.unread_count = None;
                        fresh.unread_count_display = None;
                    } else if stored_latest_is_newer {
                        fresh.unread_count = None;
                        fresh.unread_count_display = None;
                    }
                }
                s.merge_conversation(&ws2, &fresh)?;
                let after = s.conversation(&ws2, &fresh.id)?;
                for team in &resolved_conn_teams {
                    s.upsert_team(&ws2, team)?;
                }
                Ok(conversation_snapshot_changed(
                    before.as_ref(),
                    after.as_ref(),
                ))
            })
            .await?;
            ctx.events.emit(Event::ConversationInfo {
                channel: channel.clone(),
                num_members,
                num_apps,
                members,
            });
            if snapshot_changed {
                ctx.events.emit(Event::Conversations(vec![channel]));
            }
            if !external_teams.is_empty() {
                resolve_teams(ctx, teams_asked, external_teams).await;
            } else if resolved_any_conn_team {
                ctx.events.emit(Event::SidebarChanged);
            }
            Ok(())
        });
    }

    /// Open-time `dnd.info` for a DM peer: whether their notifications are paused.
    pub(super) fn fetch_peer_dnd(&self, channel: ChannelId) {
        let ctx = self.ctx();
        self.spawn("dnd.info", async move {
            let Some(peer) = im_peer(&ctx.store, &ctx.workspace, &channel).await? else {
                return Ok(());
            };
            if peer.as_str() == SLACKBOT_USER_ID {
                return Ok(());
            }
            let (ws, peer_check) = (ctx.workspace.clone(), peer.clone());
            let is_bot = with_store(&ctx.store, move |s| {
                Ok(s.user(&ws, &peer_check)
                    .ok()
                    .flatten()
                    .is_some_and(|u| u.is_bot || u.is_app_user))
            })
            .await
            .unwrap_or(false);
            if is_bot {
                return Ok(());
            }
            let status = match ctx.backend.dnd_info(peer.clone()).await {
                Ok(status) => status,
                Err(ApiError::Slack(code)) if code == "user_not_found" => {
                    tracing::debug!(user = %peer, "dnd.info: user_not_found; ignoring");
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            ctx.events.emit(Event::DndPaused {
                user: peer,
                paused: status.paused(now_epoch_secs()),
            });
            Ok(())
        });
    }

    /// `users.info` for people `users.list` leaves out (members of other organizations in
    /// shared channels and DMs), each id asked once per session (re-tried after transient errors).
    pub(super) fn resolve_users(&mut self, ids: Vec<UserId>) {
        let ids: Vec<UserId> = {
            let mut asked = self
                .users_asked
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ids.into_iter()
                .filter(|id| asked.insert(id.clone()))
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        let ctx = self.ctx();
        let users_asked = Arc::clone(&self.users_asked);
        let teams_asked = Arc::clone(&self.teams_asked);
        self.spawn("users.info", async move {
            // Check only the requested ids via PK lookup instead of scanning every stored user.
            let ws_known = ctx.workspace.clone();
            let ids = with_store(&ctx.store, move |s| {
                let mut unknown = Vec::with_capacity(ids.len());
                for id in ids {
                    match s.user(&ws_known, &id) {
                        Ok(Some(_)) => {}
                        Ok(None) => unknown.push(id),
                        Err(slackless_store::StoreError::Json(error)) => {
                            tracing::warn!(
                                %error,
                                user = %id,
                                "stored user JSON is corrupt; re-fetching via users.info"
                            );
                            unknown.push(id);
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(unknown)
            })
            .await?;
            if ids.is_empty() {
                return Ok(());
            }
            let mut users = Vec::new();
            let mut remaining = ids.into_iter();
            while let Some(id) = remaining.next() {
                match ctx.backend.user_info(id.clone()).await {
                    Ok(user) => users.push(user),
                    Err(e) if e.is_auth_expired() => {
                        let mut asked = users_asked.lock().unwrap_or_else(PoisonError::into_inner);
                        asked.remove(&id);
                        for rest in remaining {
                            asked.remove(&rest);
                        }
                        ctx.events.report("users.info", e.into());
                        break;
                    }
                    Err(ApiError::Slack(code)) if code == "user_not_found" => {
                        tracing::debug!(user = %id, "users.info: user_not_found; suppressing retries");
                    }
                    Err(e) => {
                        if crate::outbox::is_transient_send_error(&e) {
                            users_asked
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&id);
                        }
                        ctx.events.report("users.info", e.into());
                    }
                }
            }
            if users.is_empty() {
                return Ok(());
            }
            let ids = users.iter().map(|user| user.id.clone()).collect();
            let teams: Vec<TeamId> = users
                .iter()
                .filter_map(|user| user.effective_team_id().cloned())
                .filter(|team| *team != ctx.workspace)
                .collect();
            let ws2 = ctx.workspace.clone();
            with_store(&ctx.store, move |s| {
                users.iter().try_for_each(|user| s.upsert_user(&ws2, user))
            })
            .await?;
            ctx.events.emit(Event::UsersChanged(ids));
            if !teams.is_empty() {
                resolve_teams(ctx, teams_asked, teams).await;
            }
            Ok(())
        });
    }

    /// Subscribes presence for every DM peer (capped at [`PRESENCE_SUB_MAX`]).
    pub(super) fn subscribe_dm_presence(&self) {
        let Some(rtm) = self.rtm.clone() else {
            return;
        };
        let ctx = self.ctx();
        let watched = Arc::clone(&self.presence_peers);
        self.spawn("presence_sub", async move {
            let ws = ctx.workspace.clone();
            let dms = with_store(&ctx.store, move |s| {
                s.list_conversations_by_kinds(&ws, &["im"])
            })
            .await?;
            let peers = {
                let mut watched = watched.lock().unwrap_or_else(PoisonError::into_inner);
                for peer in dms.into_iter().filter_map(|c| c.user) {
                    if !watched.contains(&peer) {
                        watched.push(peer);
                    }
                }
                watched.truncate(PRESENCE_SUB_MAX);
                watched.clone()
            };
            if let Err(e) = rtm.presence_sub(peers) {
                ctx.events.emit(Event::Error(format!("presence_sub: {e}")));
            }
            Ok(())
        });
    }

    /// Presence for a DM peer: one `users.getPresence` read the first time their DM opens,
    /// then the websocket subscription keeps it current (bounded to [`PRESENCE_SUB_MAX`]).
    pub(super) fn watch_peer_presence(&self, channel: ChannelId) {
        let ctx = self.ctx();
        let rtm = self.rtm.clone();
        let watched = Arc::clone(&self.presence_peers);
        self.spawn("users.getPresence", async move {
            let Some(peer) = im_peer(&ctx.store, &ctx.workspace, &channel).await? else {
                return Ok(());
            };
            if peer.as_str() == SLACKBOT_USER_ID {
                return Ok(());
            }
            let newly_watched = {
                let mut watched = watched.lock().unwrap_or_else(PoisonError::into_inner);
                if watched.contains(&peer) {
                    false
                } else {
                    while watched.len() >= PRESENCE_SUB_MAX {
                        watched.remove(0);
                    }
                    watched.push(peer.clone());
                    true
                }
            };
            if !newly_watched {
                return Ok(());
            }
            if let Some(rtm) = &rtm {
                let peers = watched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                if let Err(e) = rtm.presence_sub(peers) {
                    ctx.events.emit(Event::Error(format!("presence_sub: {e}")));
                }
            }
            let presence = match ctx.backend.user_presence(peer.clone()).await {
                Ok(presence) => presence,
                Err(ApiError::Slack(code)) if code == "user_not_found" => {
                    tracing::debug!(
                        user = %peer,
                        "users.getPresence: user_not_found; suppressing retries"
                    );
                    return Ok(());
                }
                Err(e) => {
                    if crate::outbox::is_transient_send_error(&e) || e.is_auth_expired() {
                        watched
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .retain(|u| u != &peer);
                    }
                    return Err(e.into());
                }
            };
            ctx.events.emit(Event::Presence {
                users: vec![peer],
                presence: presence.presence,
            });
            Ok(())
        });
    }
}

/// Thread broadcasts, not edits, deletions or channel events (joins, topics, ...).
pub(super) fn posted_message(event: &SlackEvent) -> Option<(ChannelId, Box<Message>)> {
    let SlackEvent::Message(MessageEvent::Message(message)) = event else {
        return None;
    };
    let posted = match message.subtype {
        None => true,
        Some(ref subtype) => matches!(
            subtype,
            MessageSubtype::BotMessage
                | MessageSubtype::MeMessage
                | MessageSubtype::FileShare
                | MessageSubtype::ThreadBroadcast
        ),
    };
    posted.then(|| Some((message.channel.clone()?, message.clone())))?
}

/// Conversation events without a conversation object; the store needs a fresh copy.
/// (`ChannelLeft` / `GroupLeft` are reduced directly in `reducer.rs` because calling
/// `conversations.info` after leaving a private channel fails with `channel_not_found`.)
pub(super) fn refresh_target(event: &SlackEvent) -> Option<ChannelId> {
    match event {
        SlackEvent::ChannelArchive(e)
        | SlackEvent::ChannelUnarchive(e)
        | SlackEvent::GroupArchive(e)
        | SlackEvent::GroupUnarchive(e) => Some(e.channel.clone()),
        _ => None,
    }
}

/// DM/group lifecycle events that may open a conversation not yet in the store (or an MPIM
/// missing its `members` list). Returns `(channel_id, mark_open_if_dm)`.
fn lifecycle_hydrate_target(event: &SlackEvent) -> Option<(ChannelId, bool)> {
    match event {
        SlackEvent::GroupJoined(e) => Some((e.channel.id.clone(), true)),
        SlackEvent::ImCreated(e)
        | SlackEvent::ImOpen(e)
        | SlackEvent::MpimJoined(e)
        | SlackEvent::MpimOpen(e)
        | SlackEvent::GroupOpen(e) => Some((e.channel.id().clone(), true)),
        _ => None,
    }
}

/// True when `merge_channel_info` inserted a previously unknown conversation or changed
/// identity/sidebar-relevant fields (kind, name, visibility, membership, or DM participants).
fn conversation_snapshot_changed(
    before: Option<&crate::types::Conversation>,
    after: Option<&crate::types::Conversation>,
) -> bool {
    let Some(after) = after else {
        return false;
    };
    let Some(before) = before else {
        return true;
    };
    before.kind() != after.kind()
        || before.name != after.name
        || before.is_open != after.is_open
        || before.is_archived != after.is_archived
        || before.is_member != after.is_member
        || before.is_private != after.is_private
        || before.user != after.user
        || before.members != after.members
}

/// Merge top-level Slack `view_opened`/`view_updated` envelope fields (`title`, `submit`, `close`,
/// `app_id`, `app_installed_team_id`, `root_view_id`, `previous_view_id`, `view_id`,
/// `client_token`) into `raw["view"]` when absent inside the nested view object
/// (`docs/research/api-apps-blocks.md`).
pub(super) fn merge_view_envelope(raw: &serde_json::Value) -> serde_json::Value {
    let mut view = raw.get("view").cloned().unwrap_or_else(|| raw.clone());
    let Some(obj) = view.as_object_mut() else {
        return view;
    };
    if !obj.contains_key("id")
        && let Some(id) = raw.get("view_id").filter(|v| !v.is_null())
    {
        obj.insert("id".to_owned(), id.clone());
    }
    if !obj.contains_key("type")
        && let Some(kind) = raw.get("view_type").filter(|v| !v.is_null())
    {
        obj.insert("type".to_owned(), kind.clone());
    }
    for key in [
        "title",
        "submit",
        "close",
        "app_id",
        "app_installed_team_id",
        "root_view_id",
        "previous_view_id",
        "client_token",
        "bot_id",
    ] {
        let missing = obj.get(key).is_none_or(serde_json::Value::is_null);
        if missing && let Some(val) = raw.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.to_owned(), val.clone());
        }
    }
    view
}

/// The peer of an IM channel as stored; `None` unless the channel is an IM with a known peer.
pub(super) async fn im_peer(
    store: &SharedStore,
    workspace: &TeamId,
    channel: &ChannelId,
) -> Result<Option<UserId>, CoreError> {
    let (ws, channel) = (workspace.clone(), channel.clone());
    let stored = with_store(store, move |s| s.conversation(&ws, &channel)).await?;
    Ok(stored
        .filter(|c| c.kind() == ConversationKind::Im)
        .and_then(|c| c.user))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::regression_test_support::{
        RegressionBackend, new_core, next_event, wait_until,
    };
    use crate::types::Conversation;
    use crate::types::conversation::Latest;

    #[tokio::test]
    async fn merge_channel_info_never_rewinds_newer_last_read_or_clobbers_unread_count() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C1");

        // Stale conversations.info payload carrying older last_read, older latest, and stale unread=3.
        let members_gate = Arc::new(tokio::sync::Notify::new());
        {
            let mut st = backend.state.lock().unwrap();
            st.info_response = Some(Conversation {
                id: ch.clone(),
                name: Some("general".into()),
                is_channel: true,
                last_read: Some(Ts::from("1700000100.000100")),
                latest: Some(Latest::Ts(Ts::from("1700000110.000100"))),
                unread_count: Some(3),
                unread_count_display: Some(3),
                ..Default::default()
            });
            st.members_gate = Some(Arc::clone(&members_gate));
        }

        let (core, store, mut rx) = new_core(backend.clone()).await;
        store
            .lock()
            .unwrap()
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    last_read: Some(Ts::from("1700000100.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000110.000100"))),
                    unread_count: Some(3),
                    unread_count_display: Some(3),
                    ..Default::default()
                },
            )
            .unwrap();

        // 1. Start merge_channel_info; pause it after conversations.info inside conversations.members.
        core.merge_channel_info(ch.clone());
        wait_until("merge_channel_info reached conversation_members", || {
            backend.state.lock().unwrap().members_entered == 1
        })
        .await;

        // While merge_channel_info is in flight, a newer read marker & newer message land in SQLite.
        store
            .lock()
            .unwrap()
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    last_read: Some(Ts::from("1700000200.000100")),
                    latest: Some(Latest::Ts(Ts::from("1700000200.000100"))),
                    unread_count: Some(0),
                    unread_count_display: Some(0),
                    ..Default::default()
                },
            )
            .unwrap();

        // Release conversations.members so merge_channel_info merges into SQLite.
        members_gate.notify_one();
        loop {
            if matches!(
                next_event(&mut rx).await,
                Event::ConversationInfo { ref channel, .. } if *channel == ch
            ) {
                break;
            }
        }

        let after_in_flight = store
            .lock()
            .unwrap()
            .conversation(&ws, &ch)
            .unwrap()
            .expect("conversation stored");
        assert_eq!(
            after_in_flight.last_read,
            Some(Ts::from("1700000200.000100")),
            "in-flight merge_channel_info must not rewind newer last_read"
        );
        assert_eq!(
            after_in_flight.unread_count_display,
            Some(0),
            "in-flight merge_channel_info must not restore stale unread_count_display"
        );
        assert_eq!(
            after_in_flight.latest.as_ref().map(|l| l.ts()),
            Some(&Ts::from("1700000200.000100")),
            "merge_channel_info must not regress latest"
        );

        // 2. Even when stored last_read was already newer BEFORE merge_channel_info started,
        //    a stale conversations.info response must not rewind it.
        backend.state.lock().unwrap().members_gate = None;
        core.merge_channel_info(ch.clone());
        loop {
            if matches!(
                next_event(&mut rx).await,
                Event::ConversationInfo { ref channel, .. } if *channel == ch
            ) {
                break;
            }
        }
        let after_second = store
            .lock()
            .unwrap()
            .conversation(&ws, &ch)
            .unwrap()
            .expect("conversation stored");
        assert_eq!(
            after_second.last_read,
            Some(Ts::from("1700000200.000100")),
            "stale conversations.info must not rewind already-newer stored last_read"
        );
        assert_eq!(after_second.unread_count_display, Some(0));
    }

    #[tokio::test]
    async fn reconnect_offline_flush_skips_discarded_mutations() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let ch1 = ChannelId::from("C1");
        let ch2 = ChannelId::from("C2");
        let ts1 = Ts::from("1700000100.000100");
        let ts2 = Ts::from("1700000200.000100");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "offline".into(),
        }))
        .await;

        // `MarkRead` persists into SQLite `offline_queue` (sends/reactions use the V13 outbox).
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: ch1,
            ts: ts1,
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: ch2.clone(),
            ts: ts2.clone(),
        }))
        .await;

        let queued_ids: Vec<i64> = store
            .lock()
            .expect("store lock")
            .list_offline(&ws)
            .expect("list offline")
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(queued_ids.len(), 2);
        let discarded_id = queued_ids[0];

        // Hold `offline_flush_lock` so the reconnect task parks after draining `in_mem`.
        let flush_guard = Arc::clone(&core.offline_flush_lock).lock_owned().await;
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;

        // Discard the first mutation before the reconnect flush acquires `offline_flush_lock`.
        core.handle(Command::Messaging(
            MessagingCommand::DiscardOfflineMutation(discarded_id),
        ))
        .await;
        drop(flush_guard);

        wait_until("remaining offline mutation flushed", || {
            store
                .lock()
                .expect("store lock")
                .list_offline(&ws)
                .expect("list offline")
                .is_empty()
                && backend.state.lock().expect("backend lock").mark_calls.len() == 1
        })
        .await;

        let marks = backend
            .state
            .lock()
            .expect("backend lock")
            .mark_calls
            .clone();
        assert_eq!(
            marks,
            vec![(ch2, ts2)],
            "discarded offline mutation must never be replayed on reconnect"
        );
        core.shutdown().await;
    }

    #[tokio::test]
    async fn reconnect_offline_flush_preserves_fifo_when_newer_mutation_queued_while_waiting() {
        let backend = RegressionBackend::default();
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C1");
        let ch_sentinel = ChannelId::from("C2");
        let ts1 = Ts::from("1700000100.000100");
        let ts2 = Ts::from("1700000200.000100");
        let ts3 = Ts::from("1700000300.000100");
        let (mut core, store, _rx) = new_core(backend.clone()).await;

        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "offline".into(),
        }))
        .await;

        // Queue older mutation (#1) in SQLite `offline_queue`.
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: ch.clone(),
            ts: ts1.clone(),
        }))
        .await;

        // Park reconnect #1's flush task behind `offline_flush_lock` after it drains #1.
        let flush_guard = Arc::clone(&core.offline_flush_lock).lock_owned().await;
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;

        // While reconnect #1 waits on the lock, flap offline and queue a newer mutation (#2)
        // in SQLite so `list_offline` returns #2 (not in reconnect #1's `drained_ids`) alongside
        // #1 (in reconnect #1's `in_mem`).
        core.on_rtm(RtmEvent::State(ConnectionState::Disconnected {
            reason: "flap".into(),
        }))
        .await;
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: ch.clone(),
            ts: ts2.clone(),
        }))
        .await;
        assert_eq!(
            store
                .lock()
                .expect("store lock")
                .list_offline(&ws)
                .expect("list offline")
                .len(),
            2
        );

        drop(flush_guard);

        wait_until("both offline mutations flushed in FIFO order", || {
            store
                .lock()
                .expect("store lock")
                .list_offline(&ws)
                .expect("list offline")
                .is_empty()
                && backend.state.lock().expect("backend lock").mark_calls.len() == 2
        })
        .await;

        // Queue a third sentinel mutation while still offline, then reconnect again:
        // `core.offline_queue` still holds #2 alongside #3, so reconnect #2 must skip the
        // already-deleted #2 and execute only #3 without replaying #2.
        core.handle(Command::Messaging(MessagingCommand::MarkRead {
            channel: ch_sentinel.clone(),
            ts: ts3.clone(),
        }))
        .await;
        core.on_rtm(RtmEvent::State(ConnectionState::Connected {
            fast_reconnect: false,
        }))
        .await;

        wait_until(
            "sentinel offline mutation flushed on second reconnect",
            || {
                store
                    .lock()
                    .expect("store lock")
                    .list_offline(&ws)
                    .expect("list offline")
                    .is_empty()
                    && backend.state.lock().expect("backend lock").mark_calls.len() == 3
            },
        )
        .await;

        let marks = backend
            .state
            .lock()
            .expect("backend lock")
            .mark_calls
            .clone();
        assert_eq!(
            marks,
            vec![(ch.clone(), ts1), (ch, ts2), (ch_sentinel, ts3)],
            "reconnect flush must preserve strict ascending SQLite FIFO order without duplicates"
        );
        core.shutdown().await;
    }

    #[test]
    fn refresh_target_matches_channel_and_group_archive_events_only() {
        for raw in [
            r#"{"type":"channel_archive","channel":"C1"}"#,
            r#"{"type":"channel_unarchive","channel":"C1"}"#,
            r#"{"type":"group_archive","channel":"G1"}"#,
            r#"{"type":"group_unarchive","channel":"G1"}"#,
        ] {
            let ev: SlackEvent = serde_json::from_str(raw).expect("parse archive event");
            let expected = if raw.contains("G1") { "G1" } else { "C1" };
            assert_eq!(
                refresh_target(&ev),
                Some(ChannelId::from(expected)),
                "expected refresh_target for {raw}"
            );
        }
        for raw in [
            r#"{"type":"channel_left","channel":"C1"}"#,
            r#"{"type":"group_left","channel":"G1"}"#,
            r#"{"type":"channel_deleted","channel":"C1"}"#,
            r#"{"type":"group_deleted","channel":"G1"}"#,
        ] {
            let ev: SlackEvent = serde_json::from_str(raw).expect("parse non-refresh event");
            assert_eq!(
                refresh_target(&ev),
                None,
                "refresh_target must be None for {raw}"
            );
        }
    }
}
