//! Background workspace event routing for counts, badges, huddles, and notifications.

use super::super::*;

impl App {
    /// Route an event from workspace `ws_index`: active workspace events update the live UI,
    /// while background workspace events keep their counts, activity badges, and team icons
    /// fresh on the workspace switcher rail.
    pub(in crate::app) fn on_workspace_event(
        &mut self,
        ws_index: usize,
        event: &Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Popped-out windows follow their conversation in whichever workspace it lives.
        if let Event::StoreChanged { channel } = event
            && let Some(team) = self
                .workspace_bridge(ws_index)
                .and_then(CoreBridge::team_id)
        {
            crate::popout::store_changed(team, channel, cx);
        }
        // A huddle belongs to the workspace running it, whichever one is shown.
        if let Event::Huddle(huddle) = event {
            self.on_huddle_core_event(ws_index, huddle, window, cx);
            return;
        }
        // A legacy dialog answers to the workspace whose app opened it, whichever one is shown.
        if ws_index != self.workspace {
            match event {
                Event::LegacyDialogOpened { dialog_id, dialog } => {
                    let team = (self.workspace_bridge(ws_index))
                        .and_then(CoreBridge::team_id)
                        .cloned();
                    let (dialog_id, dialog) = (dialog_id.clone(), (**dialog).clone());
                    // Its pickers list that workspace's people and channels.
                    let fixtures = (self.workspace_fixtures(ws_index))
                        .unwrap_or_else(|| self.fixtures.clone());
                    self.open_workspace_legacy_dialog(
                        team, fixtures, dialog_id, dialog, window, cx,
                    );
                    return;
                }
                Event::LegacyDialogSubmitResult { dialog_id, outcome } => {
                    self.handle_legacy_dialog_submit_result(dialog_id, outcome.clone(), window, cx);
                    return;
                }
                // The huddle's workspace answers the theme picker, whichever one is shown.
                Event::HuddleBackgrounds(backgrounds) => {
                    cx.set_global(crate::huddle_state::HuddleBackgrounds(
                        backgrounds.clone().into(),
                    ));
                    return;
                }
                Event::BlockSuggestions { key, options }
                    if key.starts_with(
                        super::dialogs::legacy_dialog::LEGACY_DIALOG_SUGGEST_PREFIX,
                    ) =>
                {
                    self.handle_legacy_dialog_suggestions(key, options.clone(), cx);
                    return;
                }
                _ => {}
            }
        }
        if ws_index == self.workspace {
            match event {
                Event::UsergroupUsersLoaded { usergroup, users } => {
                    self.on_usergroup_users_loaded(usergroup.clone(), users.clone(), cx);
                    return;
                }
                Event::Usergroups(groups) => {
                    let ws_id = self
                        .fixtures
                        .own_team()
                        .map(|t| t.id.clone())
                        .unwrap_or_default();
                    crate::directory::reconcile_usergroups_from_server(&ws_id, groups, cx);
                }
                Event::Conversations(_) | Event::SidebarChanged => self.ws.notify_levels = None,
                _ => {}
            }
            self.on_core_event(event, window, cx);
            return;
        }
        let Some(slot) = self.slots.get_mut(ws_index) else {
            return;
        };
        match event {
            Event::Counts(counts) => {
                let newly_unread = slot.state.fold_counts(counts);
                let threads = &counts.threads;
                let (has_unreads, mentions) = (threads.has_unreads, threads.mention_count);
                if let Some(parked) = &slot.parked {
                    parked.views.sidebar.update(cx, |sidebar, cx| {
                        sidebar.set_thread_counts(has_unreads, mentions, cx);
                        for id in &newly_unread {
                            sidebar.mark_unread(id, cx);
                        }
                    });
                }
                super::ensure_slot_notify_levels(slot);
                self.sync_badge(cx);
                cx.notify();
            }
            Event::SelfDndUpdated(_) | Event::SelfDndAnswered(_) | Event::SelfDndRead(_) => {
                self.dnd_event(ws_index, event, cx);
            }
            Event::ActivityView {
                filter,
                feed,
                cursor,
            } => {
                if cursor.is_none()
                    && *filter == slackless_core::api::ActivityFeedFilter::default()
                    && let Ok(feed) = feed.as_deref()
                {
                    let unread = feed.items.iter().filter(|item| item.unread).count();
                    let unread = u32::try_from(unread).unwrap_or(u32::MAX);
                    slot.activity_unread = unread;
                    if let Some(parked) = &slot.parked {
                        parked
                            .views
                            .sidebar
                            .update(cx, |s, cx| s.set_activity_unread(unread, cx));
                    }
                    if super::slot_needs_notify_levels_for_badge(slot) {
                        super::ensure_slot_notify_levels(slot);
                    }
                    self.sync_badge(cx);
                    cx.notify();
                }
            }
            Event::SavedLoaded(Ok(items)) => {
                self.apply_saved_loaded(ws_index, items, cx);
            }
            Event::MessageScheduled {
                channel,
                scheduled_message_id,
                post_at,
            } => {
                self.on_message_scheduled(
                    ws_index,
                    channel,
                    scheduled_message_id,
                    *post_at,
                    window,
                    cx,
                );
            }
            Event::ScheduledMessagesLoaded(Ok(list)) => {
                let entries: Vec<Entry> = list
                    .iter()
                    .map(|m| {
                        let label = slot
                            .parked
                            .as_ref()
                            .and_then(|parked| {
                                parked
                                    .fixtures
                                    .conversation(&m.channel_id)
                                    .map(|c| parked.fixtures.conversation_label(c))
                            })
                            .unwrap_or_else(|| m.channel_id.to_string());
                        Entry {
                            id: Some(m.id.clone()),
                            workspace: ws_index,
                            channel: m.channel_id.clone(),
                            thread_ts: m.thread_ts.clone(),
                            label,
                            text: m.text.clone(),
                            at: m.post_at,
                        }
                    })
                    .collect();
                self.drafts.update(cx, |drafts, cx| {
                    drafts.set_remote_scheduled(ws_index, entries, cx)
                });
                cx.notify();
            }
            Event::ScheduledMessagesLoaded(Err(error)) => {
                tracing::warn!(
                    workspace = %slot.team.id,
                    error = %error,
                    "failed to load scheduled messages for background workspace"
                );
            }
            Event::Error(error) => {
                tracing::warn!(workspace = %slot.team.id, error = %error, "background workspace core error");
                if super::core::is_message_mutation_error(error) {
                    let team = slot
                        .bridge
                        .as_ref()
                        .and_then(CoreBridge::team_id)
                        .cloned()
                        .or_else(|| {
                            (!slot.team.id.as_str().is_empty()).then(|| slot.team.id.clone())
                        });
                    crate::popout::reload_from_store_for_workspace(ws_index, team.as_ref(), cx);
                }
                if error.starts_with("chat.scheduleMessage:") {
                    let had_replacement = self.on_schedule_message_error(ws_index, cx);
                    if had_replacement
                        && let Some(title) = super::core::user_facing_error_title(error)
                    {
                        notify(title, error.clone(), window, cx);
                    }
                } else if error.starts_with("chat.deleteScheduledMessage:")
                    && let Some(bridge) = self.workspace_bridge(ws_index)
                {
                    bridge.send(MessagingCommand::LoadScheduledMessages);
                }
            }
            Event::AuthExpired(error) => {
                slot.state.auth_expired = Some(error.clone());
                tracing::warn!(
                    workspace = %slot.team.id,
                    error = %error,
                    "Slack rejected the saved session for background workspace"
                );
                cx.notify();
            }
            Event::CommandResponse {
                channel,
                command,
                response_type,
                text,
                thread_ts,
            } => {
                let is_ephemeral = !response_type
                    .as_deref()
                    .is_some_and(|rt| rt.eq_ignore_ascii_case("in_channel"));
                if let Some(parked) = &slot.parked {
                    let mut msg =
                        parked
                            .fixtures
                            .local_message(channel, text.clone(), thread_ts.clone());
                    msg.user = None;
                    msg.username = Some(command.clone());
                    msg.is_ephemeral = is_ephemeral;
                    if let Some(root_ts) = thread_ts {
                        parked.views.thread.update(cx, |panel, cx| {
                            panel.append_ephemeral(channel, root_ts, msg, cx);
                        });
                    } else {
                        parked
                            .views
                            .messages
                            .update(cx, |list, cx| list.append(channel.clone(), msg, cx));
                    }
                }
                if !text.trim().is_empty() {
                    let title = if slot.team.name.is_empty() {
                        command.clone()
                    } else {
                        format!("{command} — {}", slot.team.name)
                    };
                    notify(&title, text.clone(), window, cx);
                }
            }
            Event::CommandFailed { command, error }
                if command == "subscriptions.thread.getView" =>
            {
                tracing::warn!(
                    workspace = %slot.team.id,
                    command = %command,
                    error = %error,
                    "background thread view command failed"
                );
            }
            Event::CommandFailed { command, error } => {
                let (title, detail) = crate::slash::format_command_error(command, error);
                tracing::warn!(
                    workspace = %slot.team.id,
                    command = %command,
                    error = %error,
                    "background workspace command failed"
                );
                notify(&title, detail, window, cx);
            }
            Event::GifResults { query, gifs } => {
                crate::popout::notify_gif_results(query.clone(), gifs.clone(), cx);
            }
            Event::CallInfoLoaded { call_id, call } => match call {
                Ok(info) => {
                    let call_info = (**info).clone();
                    if let Some(parked) = &slot.parked {
                        parked.views.messages.update(cx, |list, cx| {
                            list.set_call_info(call_id.clone(), call_info.clone(), cx);
                        });
                        parked.views.thread.update(cx, |panel, cx| {
                            panel.set_call_info(call_id.clone(), call_info.clone(), cx);
                        });
                    }
                    crate::popout::notify_call_info_loaded(call_id.clone(), call_info, cx);
                }
                Err(err) => {
                    notify("Call update failed", err.clone(), window, cx);
                }
            },
            Event::UsersChanged(users) => {
                if slot.parked.is_some() && !users.is_empty() {
                    let next = Reload::Users(users.iter().cloned().collect());
                    slot.state.reload = Some(match slot.state.reload.take() {
                        Some(prev) => prev.merge(next),
                        None => next,
                    });
                }
                self.background_users_changed(ws_index, users, cx);
            }
            Event::FileTranscriptReady {
                file_id,
                text,
                cues,
            } => {
                if let Some(parked) = &mut slot.parked {
                    parked.fixtures = Arc::new(parked.fixtures.with_file_transcript_cues(
                        file_id.clone(),
                        text.clone(),
                        cues.clone(),
                    ));
                }
            }
            Event::Conversations(_) | Event::SidebarChanged => {
                // Notification levels may have changed: invalidate cache so badges and the next
                // notification re-read authoritative levels from the store.
                slot.state.notify_levels = None;
                // A visited background workspace's parked snapshot is now stale: reload it on return.
                if slot.parked.is_some() {
                    slot.state.reload = Some(Reload::Full);
                }
                let has_counts = !slot.state.counts.is_empty();
                let needs_notify_levels = super::slot_needs_notify_levels_for_badge(slot);
                // Refresh this background workspace's team name/icon if hydrate just stored a
                // richer `team.info` record (O(1) single-row team lookup).
                let fresh_team = slot.bridge.as_ref().and_then(CoreBridge::team_summary);
                let team_changed = if let Some(team) = fresh_team
                    && slot.team != team
                {
                    slot.team = team;
                    true
                } else {
                    false
                };
                if needs_notify_levels {
                    super::ensure_slot_notify_levels(slot);
                }
                if team_changed {
                    self.sync_rail(cx);
                    self.sync_badge(cx);
                    self.update_menus(cx);
                } else if has_counts {
                    self.sync_badge(cx);
                    cx.notify();
                }
            }
            // A star asked here before the person switched away still settles in this
            // workspace's parked sidebar, or its last click would show for the whole session.
            // With no write left, its sections are read again on return: a failed re-read sends
            // no `SidebarChanged`.
            Event::StarSettled { channel, .. } => {
                if let Some(parked) = &slot.parked
                    && parked
                        .views
                        .sidebar
                        .update(cx, |sidebar, _| sidebar.star_settled(channel))
                {
                    slot.state.reload = Some(Reload::Full);
                }
            }
            Event::Usergroups(groups) => {
                slot.state.usergroups = groups.clone();
                if slot.parked.is_some() {
                    slot.state.reload = Some(Reload::Full);
                }
                crate::directory::reconcile_usergroups_from_server(&slot.team.id, groups, cx);
            }
            Event::SelfUsergroups(ids) => {
                slot.state.self_usergroups = ids.iter().cloned().collect();
            }
            Event::SelfUsergroupChanged { usergroup, added } => {
                if *added {
                    slot.state.self_usergroups.insert(usergroup.clone());
                } else {
                    slot.state.self_usergroups.remove(usergroup);
                }
            }
            Event::AppCommands(commands) => slot.state.app_commands = commands.clone(),
            Event::Connection(state) => {
                let is_connected = matches!(
                    state,
                    slackless_core::rtm::ConnectionState::Connected { .. }
                );
                let became_connected = is_connected
                    && !matches!(
                        slot.state.connection,
                        Some(slackless_core::rtm::ConnectionState::Connected { .. })
                    );
                let was_offline = matches!(
                    slot.state.connection,
                    Some(
                        slackless_core::rtm::ConnectionState::Reconnecting { .. }
                            | slackless_core::rtm::ConnectionState::Disconnected { .. }
                    )
                );
                if !(was_offline
                    && matches!(state, slackless_core::rtm::ConnectionState::Connecting))
                {
                    slot.state.connection = Some(state.clone());
                }
                if is_connected && slot.state.auth_expired.take().is_some() {
                    cx.notify();
                }
                if became_connected {
                    let has_live_bridge = slot.bridge.is_some();
                    let team = slot
                        .bridge
                        .as_ref()
                        .and_then(CoreBridge::team_id)
                        .cloned()
                        .or_else(|| {
                            (!slot.team.id.as_str().is_empty()).then(|| slot.team.id.clone())
                        });
                    self.dnd_connected(ws_index, cx);
                    if has_live_bridge {
                        crate::popout::resync_on_reconnect(ws_index, team.as_ref(), cx);
                    }
                }
            }
            Event::OfflineQueueChanged(count) => slot.state.offline_queued = *count,
            Event::OutboxUpdated(items) => slot.state.outbox = items.clone(),
            Event::BackfillProgress(progress) => {
                slot.state.backfill_progress = Some(progress.clone());
            }
            Event::OfflineMutationFailed(failed) => {
                if !slot
                    .state
                    .failed_mutations
                    .iter()
                    .any(|m| m.id == failed.id)
                {
                    slot.state.failed_mutations.push(failed.clone());
                }
            }
            Event::BotProfileLoaded { bot_id, profile } => {
                let team = slot
                    .bridge
                    .as_ref()
                    .and_then(CoreBridge::team_id)
                    .cloned()
                    .or_else(|| (!slot.team.id.as_str().is_empty()).then(|| slot.team.id.clone()));
                slot.state
                    .bots
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(bot_id.clone(), profile.clone());
                crate::popout::notify_workspace_popouts(ws_index, team.as_ref(), cx);
            }
            Event::Presence { users, presence } => {
                let team = slot
                    .bridge
                    .as_ref()
                    .and_then(CoreBridge::team_id)
                    .cloned()
                    .or_else(|| (!slot.team.id.as_str().is_empty()).then(|| slot.team.id.clone()));
                slot.state
                    .presence
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend(users.iter().map(|u| (u.clone(), presence.clone())));
                if !users.is_empty() {
                    crate::popout::notify_workspace_popouts(ws_index, team.as_ref(), cx);
                }
            }
            Event::ReadMarker { channel, ts } => {
                // The workspace's snapshot knows the conversation once visited, else its store.
                let kind = (slot.parked.as_ref())
                    .and_then(|parked| {
                        parked
                            .fixtures
                            .conversation(channel)
                            .map(Conversation::kind)
                    })
                    .or_else(|| {
                        let ctx = slot.bridge.as_ref()?.bg_message_context(channel, None)?;
                        ctx.conversation.map(|c| c.kind())
                    });
                let dm = matches!(kind, Some(ConversationKind::Im | ConversationKind::Mpim));
                let read = slot.state.fold_read_marker(channel, ts, dm);
                if let Some(parked) = &slot.parked {
                    if read {
                        parked
                            .views
                            .sidebar
                            .update(cx, |s, cx| s.mark_read(channel.clone(), cx));
                    } else {
                        parked
                            .views
                            .sidebar
                            .update(cx, |s, cx| s.mark_unread(channel, cx));
                    }
                }
                super::ensure_slot_notify_levels(slot);
                self.sync_badge(cx);
                cx.notify();
            }
            Event::MessagePosted { channel, message } => {
                let bg_ctx = (slot.bridge.as_ref())
                    .and_then(|b| b.bg_message_context(channel, message.user.as_ref()));
                let (mentioned, notifications_on) = {
                    let empty_ugs = HashSet::new();
                    let bg_ugs = if !slot.state.self_usergroups.is_empty() {
                        &slot.state.self_usergroups
                    } else if let Some(parked) = &slot.parked {
                        &parked.fixtures.self_usergroups
                    } else {
                        &empty_ugs
                    };
                    let settings = self.preferences.read(cx).settings();
                    let mentioned = (bg_ctx.as_ref()).is_some_and(|ctx| {
                        helpers::mentions_me_for_notifications(
                            &message.text,
                            &ctx.self_user,
                            bg_ugs,
                            &settings.keywords,
                            settings.notify_channel_mentions,
                        )
                    });
                    (mentioned, settings.desktop_notifications)
                };
                let reply = message
                    .thread_ts
                    .as_ref()
                    .is_some_and(|ts| *ts != message.ts);
                let broadcast = helpers::is_thread_broadcast(message.subtype.as_ref());
                let counts_in_channel =
                    !message.hidden && !message.is_ephemeral && (!reply || broadcast);
                if counts_in_channel {
                    let me = bg_ctx.as_ref().map(|ctx| &ctx.self_user);
                    let msg_kind = (bg_ctx.as_ref())
                        .and_then(|ctx| ctx.conversation.as_ref())
                        .map(Conversation::kind)
                        .or_else(|| super::event_kind(channel, message));
                    let arrival = if me.is_some_and(|me| message.user.as_ref() == Some(me)) {
                        Arrival::Own
                    } else {
                        super::unread_arrival(msg_kind, mentioned)
                    };
                    let unread = matches!(arrival, Arrival::Unread { .. });
                    slot.state.fold_message(channel, &message.ts, arrival);
                    if matches!(
                        msg_kind,
                        Some(ConversationKind::Im | ConversationKind::Mpim)
                    ) {
                        slot.state.dm_channels.insert(channel.clone());
                    }
                    if unread {
                        if let Some(parked) = &slot.parked {
                            parked
                                .views
                                .sidebar
                                .update(cx, |s, cx| s.mark_unread(channel, cx));
                        }
                        super::ensure_slot_notify_levels(slot);
                        self.sync_badge(cx);
                        cx.notify();
                    }
                }
                if !notifications_on {
                    return;
                }
                let Some(bg_ctx) = bg_ctx else {
                    return;
                };
                if message.user.as_ref() == Some(&bg_ctx.self_user) {
                    return;
                }
                let conv = bg_ctx.conversation.as_ref();
                let Some(kind) =
                    (conv.map(Conversation::kind)).or_else(|| super::event_kind(channel, message))
                else {
                    return;
                };
                let Some(slot) = self.slots.get_mut(ws_index) else {
                    return;
                };
                super::ensure_slot_notify_levels(slot);
                let level = match slot.state.notify_levels.as_ref() {
                    Some(levels) => levels.get(channel).copied(),
                    None => slot
                        .parked
                        .as_ref()
                        .and_then(|parked| parked.fixtures.notify_levels.get(channel))
                        .copied(),
                };
                let owned_ctx = super::notifications::OwnedRuleContext {
                    sender_id: message
                        .user
                        .as_ref()
                        .map(|u| u.as_str().to_owned())
                        .or_else(|| message.bot_id.as_ref().map(|b| b.as_str().to_owned())),
                    sender_handle: bg_ctx
                        .sender
                        .as_ref()
                        .map(|x| x.name.clone())
                        .or_else(|| message.username.clone())
                        .or_else(|| message.bot_profile.as_ref().map(|b| b.name.clone())),
                    sender_display_name: bg_ctx
                        .sender
                        .as_ref()
                        .map(|u| u.display_name().to_owned())
                        .or_else(|| message.bot_profile.as_ref().map(|b| b.name.clone())),
                    channel_id: channel.as_str().to_owned(),
                    channel_name: conv.and_then(|conv| conv.name.clone()),
                    text: message.text.clone(),
                    is_thread_reply: reply,
                    mentions_me: mentioned,
                };
                let rules = &self
                    .preferences
                    .read(cx)
                    .settings()
                    .smart_notification_rules;
                let has_semantic_rule = rules.iter().any(|r| {
                    r.enabled
                        && r.semantic_topic
                            .as_deref()
                            .is_some_and(|t| !t.trim().is_empty())
                });
                if !has_semantic_rule {
                    let rule_eval = if rules.is_empty() {
                        slackless_core::rules::RuleEvaluation::default()
                    } else {
                        let rule_ctx = owned_ctx.as_rule_context();
                        slackless_core::rules::evaluate_rules(rules, &rule_ctx)
                    };
                    self.dispatch_bg_message_notification(
                        ws_index,
                        &bg_ctx.self_user,
                        channel,
                        message,
                        conv,
                        bg_ctx.sender.as_ref(),
                        level,
                        kind,
                        &rule_eval,
                        cx,
                    );
                    return;
                }
                let rules = rules.clone();
                let self_user = bg_ctx.self_user.clone();
                let channel_owned = channel.clone();
                let message_owned = message.clone();
                let conv_owned = conv.cloned();
                let sender_owned = bg_ctx.sender.clone();
                cx.spawn(async move |this, cx| {
                    let rule_eval = cx
                        .background_executor()
                        .spawn(async move {
                            let ctx = owned_ctx.as_rule_context();
                            let scorer = crate::preferences::compute_local_semantic_similarity;
                            slackless_core::rules::evaluate_rules_with_semantic(
                                &rules,
                                &ctx,
                                Some(&scorer),
                            )
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| {
                        app.dispatch_bg_message_notification(
                            ws_index,
                            &self_user,
                            &channel_owned,
                            &message_owned,
                            conv_owned.as_ref(),
                            sender_owned.as_ref(),
                            level,
                            kind,
                            &rule_eval,
                            cx,
                        );
                    });
                })
                .detach();
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_bg_message_notification(
        &mut self,
        ws_index: usize,
        self_user: &UserId,
        channel: &ChannelId,
        message: &Message,
        conv: Option<&Conversation>,
        sender_user: Option<&slackless_core::types::User>,
        level: Option<NotifyLevel>,
        kind: ConversationKind,
        rule_eval: &slackless_core::rules::RuleEvaluation,
        cx: &mut Context<Self>,
    ) {
        let decision = {
            let empty_ugs = HashSet::new();
            let bg_ugs = self
                .slots
                .get(ws_index)
                .map(|slot| {
                    if !slot.state.self_usergroups.is_empty() {
                        &slot.state.self_usergroups
                    } else if let Some(parked) = &slot.parked {
                        &parked.fixtures.self_usergroups
                    } else {
                        &empty_ugs
                    }
                })
                .unwrap_or(&empty_ugs);
            let settings = self.preferences.read(cx).settings();
            super::decide_message_notification(&super::NotificationInput {
                self_user,
                self_usergroups: bg_ugs,
                channel,
                message,
                sender: sender_user,
                kind: Some(kind),
                level,
                on_screen_active: false,
                paused: self.self_state(ws_index).is_some_and(SelfState::paused),
                focused: self.self_state(ws_index).is_some_and(SelfState::focused),
                settings,
                rule_eval,
            })
        };
        if !decision.notify {
            return;
        }
        let show_preview = self.preferences.read(cx).settings().show_preview;
        let ws_name = self
            .slots
            .get(ws_index)
            .map(|slot| slot.team.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Slack".to_owned());
        let sender = sender_user
            .map(|u| u.display_name().to_owned())
            .or_else(|| message.username.clone().filter(|s| !s.is_empty()))
            .or_else(|| {
                message
                    .bot_profile
                    .as_ref()
                    .map(|bot| bot.name.clone())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| message.user.as_ref().map(|u| u.as_str().to_owned()))
            .unwrap_or_default();
        let text = if show_preview {
            let rendered = match self
                .slots
                .get(ws_index)
                .and_then(|slot| slot.parked.as_ref())
            {
                Some(parked) => crate::messages::plain_text(&message.text, &*parked.fixtures),
                None => crate::messages::plain_text(
                    &message.text,
                    &slackless_core::domain::mrkdwn::PlainDirectory,
                ),
            };
            let trimmed = rendered.trim();
            if !trimmed.is_empty() {
                trimmed.to_owned()
            } else if let Some(file) = message.files.first() {
                file.title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        file.name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("Shared a file")
                    .to_owned()
            } else {
                "New message".to_owned()
            }
        } else {
            "New message".to_owned()
        };
        let (raw_title, body) = match kind {
            ConversationKind::Im => (format!("{ws_name} — {sender}"), text),
            ConversationKind::Mpim => {
                let mpim_title = self
                    .slots
                    .get(ws_index)
                    .and_then(|slot| slot.parked.as_ref())
                    .and_then(|parked| {
                        conv.map(|c| parked.fixtures.conversation_label(c))
                            .or_else(|| {
                                parked
                                    .fixtures
                                    .conversation(channel)
                                    .map(|c| parked.fixtures.conversation_label(c))
                            })
                    })
                    .unwrap_or_else(|| "Group DM".to_owned());
                (
                    format!("{ws_name} — {mpim_title}"),
                    format!("{sender}: {text}"),
                )
            }
            ConversationKind::PublicChannel | ConversationKind::PrivateChannel => {
                // A channel the store does not hold yet has no name to show.
                let Some(conv) = conv else {
                    return;
                };
                (
                    format!("{ws_name} — #{}", conv.name.as_deref().unwrap_or_default()),
                    format!("{sender}: {text}"),
                )
            }
        };
        let title = if rule_eval.is_priority_highlight() {
            format!("\u{2605} {raw_title}")
        } else {
            raw_title
        };
        let tag = helpers::message_notification_tag(
            ws_index,
            channel,
            &message.ts,
            message.thread_ts.as_ref(),
        );
        let vip_sound = decision
            .sender_is_vip
            .then(|| self.preferences.read(cx).settings().vip_sound);
        let shown = self.system_notification_with_sound(
            ws_index,
            &tag,
            &title,
            &body,
            decision.is_direct_or_mention,
            decision.breakthrough,
            vip_sound,
            cx,
        );
        if shown && self.preferences.read(cx).settings().announce_incoming {
            self.os.announce(&format!("{title}. {body}"));
        }
    }
}

#[cfg(test)]
mod bg_notification_tests {
    use super::*;
    use gpui_kit::base::Root;
    use slackless_core::types::{BotProfile, File, FileId};
    use std::cell::RefCell;

    #[::gpui::test]
    fn bg_notification_resolves_bot_names_renders_plain_text_and_announces(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();

        let recorder = helpers::TestRecordingPlatform::default();
        let notified = recorder.notified.clone();
        let announced = recorder.announced.clone();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                // Visit workspace 1 and return to workspace 0 so slot 1 is genuinely parked
                // with `slot.parked = Some(...)` while slot 0 is active.
                app.switch_workspace(1, window, cx);
                app.switch_workspace(0, window, cx);
                assert_eq!(app.workspace, 0);
                assert!(
                    app.slots[1].parked.is_some(),
                    "workspace 1 must be parked so background preview resolves via parked.fixtures"
                );

                app.os = Rc::new(recorder);
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    s.show_preview = true;
                    s.notify_level = 0;
                    s.schedule_enabled = false;
                    s.announce_incoming = true;
                    prefs.load_settings(s, window, cx);
                });

                let ops_channel = ChannelId::from("C0OPS");
                let conv = Conversation {
                    id: ops_channel.clone(),
                    name: Some("ops".to_owned()),
                    is_channel: true,
                    ..Default::default()
                };
                let self_user = UserId::from("U0SELF");
                let rule_eval = slackless_core::rules::RuleEvaluation::default();

                // 1. Webhook/bot message with `username`, bare `<@U0BOB>` mention (no `|bob` label)
                //    resolved through `slots[1].parked.fixtures`, and Slack mrkdwn + shortcode.
                let bot_msg = Message {
                    ts: Ts::from("1760000200.000100"),
                    user: None,
                    username: Some("DeployBot".to_owned()),
                    text: "Deployed *v2* by <@U0BOB> :rocket:".to_owned(),
                    ..Default::default()
                };
                app.dispatch_bg_message_notification(
                    1,
                    &self_user,
                    &ops_channel,
                    &bot_msg,
                    Some(&conv),
                    None,
                    Some(NotifyLevel::Everything),
                    ConversationKind::PublicChannel,
                    &rule_eval,
                    cx,
                );

                // Duplicate tag within 60s must not double-announce.
                app.dispatch_bg_message_notification(
                    1,
                    &self_user,
                    &ops_channel,
                    &bot_msg,
                    Some(&conv),
                    None,
                    Some(NotifyLevel::Everything),
                    ConversationKind::PublicChannel,
                    &rule_eval,
                    cx,
                );

                // 2. App/bot message with `bot_profile.name` and no `username`.
                let profile_bot_msg = Message {
                    ts: Ts::from("1760000200.000200"),
                    user: None,
                    bot_profile: Some(BotProfile {
                        name: "AlertBot".to_owned(),
                        ..Default::default()
                    }),
                    text: "Check <https://example.com|status page> &amp; metrics".to_owned(),
                    ..Default::default()
                };
                app.dispatch_bg_message_notification(
                    1,
                    &self_user,
                    &ops_channel,
                    &profile_bot_msg,
                    Some(&conv),
                    None,
                    Some(NotifyLevel::Everything),
                    ConversationKind::PublicChannel,
                    &rule_eval,
                    cx,
                );

                // 3. File-only message with empty `title` falls back to trimmed `file.name`.
                let file_name_fallback = Message {
                    ts: Ts::from("1760000200.000300"),
                    user: None,
                    username: Some("DeployBot".to_owned()),
                    text: String::new(),
                    files: vec![File {
                        id: FileId::from("F0BGNAME"),
                        title: Some(String::new()),
                        name: Some("  deploy.log  ".to_owned()),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                app.dispatch_bg_message_notification(
                    1,
                    &self_user,
                    &ops_channel,
                    &file_name_fallback,
                    Some(&conv),
                    None,
                    Some(NotifyLevel::Everything),
                    ConversationKind::PublicChannel,
                    &rule_eval,
                    cx,
                );

                // 4. File-only message with blank `title` and `name` falls back to "Shared a file".
                let file_default_fallback = Message {
                    ts: Ts::from("1760000200.000400"),
                    user: None,
                    username: Some("DeployBot".to_owned()),
                    text: "   ".to_owned(),
                    files: vec![File {
                        id: FileId::from("F0BGDEFAULT"),
                        title: Some(String::new()),
                        name: Some("   ".to_owned()),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                app.dispatch_bg_message_notification(
                    1,
                    &self_user,
                    &ops_channel,
                    &file_default_fallback,
                    Some(&conv),
                    None,
                    Some(NotifyLevel::Everything),
                    ConversationKind::PublicChannel,
                    &rule_eval,
                    cx,
                );
            });
        });

        let notes = notified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            notes.len(),
            4,
            "duplicate tag must be deduplicated across all four notifications: {notes:?}"
        );
        assert_eq!(
            notes[0].0, "Side Project — #ops",
            "title must carry parked workspace name and channel"
        );
        assert_eq!(
            notes[0].1, "DeployBot: Deployed v2 by @bob 🚀",
            "background preview must resolve bare <@U0BOB> through parked.fixtures and render mrkdwn"
        );
        assert_eq!(
            notes[1].1, "AlertBot: Check status page & metrics",
            "background preview must fall back to bot_profile.name and strip mrkdwn links/entities"
        );
        assert_eq!(
            notes[2].1, "DeployBot: deploy.log",
            "empty file title must fall back to trimmed file.name"
        );
        assert_eq!(
            notes[3].1, "DeployBot: Shared a file",
            "blank file title and name must fall back to \"Shared a file\""
        );

        let spoken = announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            spoken.len(),
            4,
            "announce_incoming must speak each non-duplicate background notification once"
        );
        assert!(
            spoken[0].contains("DeployBot: Deployed v2 by @bob 🚀"),
            "spoken announcement must carry formatted preview: {:?}",
            spoken[0]
        );
        assert!(
            spoken[1].contains("AlertBot: Check status page & metrics"),
            "spoken announcement must carry bot_profile name and plain text: {:?}",
            spoken[1]
        );
        assert!(
            spoken[2].contains("DeployBot: deploy.log"),
            "spoken announcement must carry file.name fallback: {:?}",
            spoken[2]
        );
        assert!(
            spoken[3].contains("DeployBot: Shared a file"),
            "spoken announcement must carry \"Shared a file\" fallback: {:?}",
            spoken[3]
        );
    }

    fn make_live_workspace_bridge(
        team_id: &str,
        team_name: &str,
        channel_id: &str,
        cx: &mut gpui::App,
    ) -> (CoreBridge, crate::bridge::TestCoreHandle) {
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{TeamId, User};
        use std::sync::Mutex;

        let tid = TeamId::from(team_id);
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_team(
                &tid,
                &Team {
                    id: tid.clone(),
                    name: team_name.to_owned(),
                    domain: team_id.to_lowercase(),
                    ..Default::default()
                },
            )
            .expect("upsert team");
        store
            .upsert_conversation(
                &tid,
                &Conversation {
                    id: ChannelId::from(channel_id),
                    name: Some("general".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("upsert channel");
        store
            .upsert_conversation(
                &tid,
                &Conversation {
                    id: ChannelId::from(format!("{channel_id}2")),
                    name: Some("alerts".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("upsert second channel");
        store
            .upsert_users(
                &tid,
                &[User {
                    id: UserId::from("U0ME"),
                    name: "me".into(),
                    real_name: Some("Me".into()),
                    ..Default::default()
                }],
            )
            .expect("upsert users");
        let shared: SharedStore = Arc::new(Mutex::new(store));
        let session = Session {
            team_id: tid,
            user_id: UserId::from("U0ME"),
            workspace_url: format!("https://{}.slack.com", team_id.to_lowercase()),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        CoreBridge::test_harness(session, shared, cx)
    }

    #[::gpui::test]
    fn bg_activity_filter_delete_scheduled_error_badge_empty_counts_and_switch_invariance(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::api::{
            ActivityFeed as SlackFeed, ActivityFeedFilter, ActivityItem, ActivityKind,
            ClientCounts, ConversationCounts, ScheduledMessage,
        };
        use slackless_core::types::UsergroupId;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let (b0, c0) = cx.update(|cx| make_live_workspace_bridge("T0WS0", "Alpha", "C0ALPHA", cx));
        let (b1, c1) = cx.update(|cx| make_live_workspace_bridge("T0WS1", "Beta", "C0BETA", cx));
        let mut fx0 = b0.snapshot(&HashMap::new()).expect("ws0 snapshot");
        fx0.set_rail_workspaces(vec![
            b0.team_summary().expect("ws0 team"),
            b1.team_summary().expect("ws1 team"),
        ]);

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx0), vec![b0, b1], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();
        let _ = c0.drain_commands();
        let _ = c1.drain_commands();

        let make_item = |key: &str, ch: &str, unread: bool| ActivityItem {
            kind: ActivityKind::Mention,
            unread,
            feed_ts: Ts::from("1700000100.000100"),
            key: key.to_owned(),
            channel: ChannelId::from(ch),
            ts: Ts::from("1700000100.000100"),
            ..Default::default()
        };

        // 1. Background workspace with empty counts and activity_unread == 3 reports mentions: 3,
        //    and archive_only ActivityView must NOT overwrite slot.activity_unread.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                assert!(a.slots[1].state.counts.is_empty());
                a.on_workspace_event(
                    1,
                    &Event::ActivityView {
                        filter: ActivityFeedFilter::default(),
                        feed: Ok(Box::new(SlackFeed {
                            items: vec![
                                make_item("m1", "C0BETA", true),
                                make_item("m2", "C0BETA", true),
                                make_item("m3", "C0BETA", true),
                            ],
                            next_cursor: None,
                        })),
                        cursor: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(a.slots[1].activity_unread, 3);
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 3,
                        has_unreads: true,
                    },
                    "workspace_badge must report activity_unread == 3 even when counts is empty"
                );

                // Filtered (archive_only: true) ActivityView must leave slot.activity_unread intact.
                a.on_workspace_event(
                    1,
                    &Event::ActivityView {
                        filter: ActivityFeedFilter {
                            archive_only: true,
                            ..Default::default()
                        },
                        feed: Ok(Box::new(SlackFeed {
                            items: vec![make_item("arch1", "C0BETA", false)],
                            next_cursor: None,
                        })),
                        cursor: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    a.slots[1].activity_unread, 3,
                    "archive_only ActivityView must not overwrite background activity_unread"
                );

                // 2. Background chat.deleteScheduledMessage error must re-send LoadScheduledMessages
                //    instead of dropping pending optimistic scheduled entries.
                a.drafts.update(cx, |d, cx| {
                    d.schedule(
                        Entry {
                            id: None,
                            workspace: 1,
                            channel: ChannelId::from("C0BETA"),
                            thread_ts: None,
                            label: "#general".into(),
                            text: "Keep pending".into(),
                            at: 1_900_000_000,
                        },
                        cx,
                    );
                });
                a.on_workspace_event(
                    1,
                    &Event::Error("chat.deleteScheduledMessage: cant_delete".into()),
                    window,
                    cx,
                );
                assert_eq!(
                    a.drafts
                        .read(cx)
                        .scheduled_for_channel(1, &ChannelId::from("C0BETA"))
                        .len(),
                    1,
                    "chat.deleteScheduledMessage error must not drop pending scheduled entries"
                );
            });
        });
        vcx.run_until_parked();
        let cmds1 = c1.drain_commands();
        assert!(
            cmds1.iter().any(|cmd| matches!(
                cmd,
                Command::Messaging(MessagingCommand::LoadScheduledMessages)
            )),
            "background chat.deleteScheduledMessage error must re-request LoadScheduledMessages, got {cmds1:?}"
        );

        // Feeding Event::ScheduledMessagesLoaded(Ok(...)) back for ws1 must restore the
        // canceled remote scheduled entry into self.drafts alongside the optimistic entry.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.on_workspace_event(
                    1,
                    &Event::ScheduledMessagesLoaded(Ok(vec![ScheduledMessage {
                        id: "Q0RESTORED".to_owned(),
                        channel_id: ChannelId::from("C0BETA"),
                        thread_ts: None,
                        post_at: 1_900_000_500,
                        date_created: 1_899_999_000,
                        text: "Restored scheduled entry".to_owned(),
                        blocks: Vec::new(),
                    }])),
                    window,
                    cx,
                );
                let scheduled = a
                    .drafts
                    .read(cx)
                    .scheduled_for_channel(1, &ChannelId::from("C0BETA"));
                assert_eq!(
                    scheduled.len(),
                    2,
                    "background ScheduledMessagesLoaded must restore canceled remote entry while keeping optimistic pending entry"
                );
                assert!(
                    scheduled.iter().any(|e| {
                        e.1.id.as_deref() == Some("Q0RESTORED")
                            && e.1.text == "Restored scheduled entry"
                    }),
                    "restored remote scheduled entry must be present in drafts, got {scheduled:?}"
                );
            });
        });

        // 3. Dock badge stays invariant across workspace switch when a channel has
        //    mention_count: 1 and activity_unread: 1, and parked sidebar syncs activity_unread.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                // Reset ws1 activity unread so only ws0 contributes to the dock badge.
                a.on_workspace_event(
                    1,
                    &Event::ActivityView {
                        filter: ActivityFeedFilter::default(),
                        feed: Ok(Box::new(SlackFeed::default())),
                        cursor: None,
                    },
                    window,
                    cx,
                );
                // Active ws0 gets channel mention_count: 1 on a non-selected channel and
                // activity_unread: 1.
                let mention_ch = if a.channel.as_str() == "C0ALPHA" {
                    ChannelId::from("C0ALPHA2")
                } else {
                    ChannelId::from("C0ALPHA")
                };
                a.on_workspace_event(
                    0,
                    &Event::Counts(Box::new(ClientCounts {
                        channels: vec![ConversationCounts {
                            id: mention_ch.clone(),
                            has_unreads: true,
                            mention_count: 1,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    window,
                    cx,
                );
                a.sidebar.update(cx, |s, cx| s.set_activity_unread(1, cx));
                a.activity.update(cx, |v, cx| v.restore_unread_count(1, cx));
                a.sync_badge(cx);
                assert_eq!(
                    a.ws.counts.get(&mention_ch).map(|c| c.mention_count),
                    Some(1),
                    "precondition: non-selected channel must retain mention_count == 1"
                );
                assert_eq!(
                    a.badge,
                    Some(1),
                    "active ws0 with channel mention_count: 1 and activity_unread: 1 must badge 1"
                );

                // Switch ws0 -> ws1: ws0 is now parked; dock badge must remain 1 (no double-count).
                a.switch_workspace(1, window, cx);
                assert_eq!(a.workspace, 1);
                a.sync_badge(cx);
                assert_eq!(
                    a.workspace_badge(0, cx),
                    WorkspaceBadge {
                        mentions: 1,
                        has_unreads: true,
                    },
                    "parked ws0 must not double-count channel @mentions on top of activity_unread"
                );
                assert_eq!(
                    a.badge,
                    Some(1),
                    "dock badge must stay invariant across workspace switch"
                );

                // Background default ActivityView on parked ws0 must sync parked.views.sidebar.
                a.on_workspace_event(
                    0,
                    &Event::ActivityView {
                        filter: ActivityFeedFilter::default(),
                        feed: Ok(Box::new(SlackFeed {
                            items: vec![
                                make_item("a1", "C0ALPHA", true),
                                make_item("a2", "C0ALPHA", true),
                            ],
                            next_cursor: None,
                        })),
                        cursor: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(a.slots[0].activity_unread, 2);
                assert_eq!(
                    a.slots[0]
                        .parked
                        .as_ref()
                        .expect("ws0 parked")
                        .views
                        .sidebar
                        .read(cx)
                        .activity_unread(),
                    2,
                    "background ActivityView must sync parked sidebar activity_unread"
                );

                // Background Event::Usergroups on a parked workspace must mark reload = Full so
                // switching back reloads server usergroups instead of keeping stale parked fixtures.
                a.slots[0].state.reload = None;
                a.on_workspace_event(
                    0,
                    &Event::Usergroups(vec![Usergroup {
                        id: UsergroupId::from("S0ENG"),
                        name: "Engineering".to_owned(),
                        handle: "eng".to_owned(),
                        ..Default::default()
                    }]),
                    window,
                    cx,
                );
                assert!(
                    matches!(a.slots[0].state.reload, Some(Reload::Full)),
                    "background Event::Usergroups on parked workspace must set Reload::Full"
                );
                assert_eq!(a.slots[0].state.usergroups.len(), 1);
            });
        });
    }

    #[::gpui::test]
    fn bg_counts_and_sidebar_changed_suppress_muted_channels_in_rail_and_dock_badges(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::api::{ClientCounts, ConversationCounts};
        use slackless_core::types::TeamId;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let (b0, c0) = cx.update(|cx| make_live_workspace_bridge("T0WS0", "Alpha", "C0ALPHA", cx));
        let (b1, c1) = cx.update(|cx| make_live_workspace_bridge("T0WS1", "Beta", "C0BETA", cx));
        let mut fx0 = b0.snapshot(&HashMap::new()).expect("ws0 snapshot");
        fx0.set_rail_workspaces(vec![
            b0.team_summary().expect("ws0 team"),
            b1.team_summary().expect("ws1 team"),
        ]);

        // Mute C0BETA in unvisited background workspace T0WS1 before mounting.
        let mute_beta = serde_json::json!({
            "all_notifications_prefs":
                serde_json::json!({ "channels": { "C0BETA": { "muted": true } } }).to_string(),
        });
        c1.store()
            .lock()
            .expect("ws1 store lock")
            .replace_prefs(&TeamId::from("T0WS1"), &mute_beta)
            .expect("replace ws1 prefs");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx0), vec![b0, b1], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();
        let _ = c0.drain_commands();
        let _ = c1.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.show_dock_badge = true;
                    s.badge_on_unreads = true;
                    prefs.load_settings(s, window, cx);
                });
                assert!(a.slots[1].parked.is_none());

                // 1. Unvisited background workspace Event::Counts with only a muted unread channel
                //    must NOT badge the workspace rail or dock.
                a.on_workspace_event(
                    1,
                    &Event::Counts(Box::new(ClientCounts {
                        channels: vec![ConversationCounts {
                            id: ChannelId::from("C0BETA"),
                            has_unreads: true,
                            mention_count: 0,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    window,
                    cx,
                );
                assert_eq!(
                    a.slots[1].state.notify_levels,
                    Some(HashMap::from([(
                        ChannelId::from("C0BETA"),
                        NotifyLevel::Muted
                    )])),
                    "Event::Counts must populate slot.state.notify_levels"
                );
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: false,
                    },
                    "muted unread channel in unvisited background workspace must not badge rail"
                );
                assert_eq!(
                    a.badge_label,
                    Some(None),
                    "muted unread channel in background workspace must not set dock unread dot"
                );

                // 2. Adding an unmuted unread channel (C0BETA2) lights up rail & dock badges.
                a.on_workspace_event(
                    1,
                    &Event::Counts(Box::new(ClientCounts {
                        channels: vec![
                            ConversationCounts {
                                id: ChannelId::from("C0BETA"),
                                has_unreads: true,
                                mention_count: 0,
                                ..Default::default()
                            },
                            ConversationCounts {
                                id: ChannelId::from("C0BETA2"),
                                has_unreads: true,
                                mention_count: 0,
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    })),
                    window,
                    cx,
                );
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: true,
                    },
                    "unmuted unread channel must show unread dot on workspace rail"
                );
                assert_eq!(
                    a.badge_label,
                    Some(Some("\u{2022}".to_owned())),
                    "unmuted unread channel must set dock unread dot"
                );

                // 3. Muting C0BETA2 and receiving Event::SidebarChanged must immediately clear
                //    both workspace rail and dock badges.
                let mute_both = serde_json::json!({
                    "all_notifications_prefs": serde_json::json!({
                        "channels": {
                            "C0BETA": { "muted": true },
                            "C0BETA2": { "muted": true }
                        }
                    })
                    .to_string(),
                });
                c1.store()
                    .lock()
                    .expect("ws1 store lock")
                    .replace_prefs(&TeamId::from("T0WS1"), &mute_both)
                    .expect("mute both channels");
                a.on_workspace_event(1, &Event::SidebarChanged, window, cx);
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: false,
                    },
                    "SidebarChanged after muting C0BETA2 must suppress workspace rail unread dot"
                );
                assert_eq!(
                    a.badge_label,
                    Some(None),
                    "SidebarChanged after muting C0BETA2 must clear dock unread dot"
                );

                // 4. Visited/parked background workspace: unmuting C0BETA2 + SidebarChanged must
                //    re-read authoritative levels from the store instead of stale parked fixtures.
                a.switch_workspace(1, window, cx);
                a.switch_workspace(0, window, cx);
                assert!(a.slots[1].parked.is_some());
                a.on_workspace_event(
                    1,
                    &Event::Counts(Box::new(ClientCounts {
                        channels: vec![ConversationCounts {
                            id: ChannelId::from("C0BETA2"),
                            has_unreads: true,
                            mention_count: 0,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    window,
                    cx,
                );
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: false,
                    },
                    "parked muted C0BETA2 must stay suppressed"
                );

                c1.store()
                    .lock()
                    .expect("ws1 store lock")
                    .replace_prefs(&TeamId::from("T0WS1"), &mute_beta)
                    .expect("unmute C0BETA2");
                a.on_workspace_event(1, &Event::SidebarChanged, window, cx);
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: true,
                    },
                    "SidebarChanged on parked workspace must reflect unmuted C0BETA2 immediately"
                );
                assert_eq!(
                    a.badge_label,
                    Some(Some("\u{2022}".to_owned())),
                    "dock unread dot must reappear once C0BETA2 is unmuted"
                );
            });
        });
    }

    #[::gpui::test]
    fn unmuting_parked_bg_channel_caches_notify_levels_on_sync_badge_and_delivers_live_notifications(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::api::{ClientCounts, ConversationCounts};
        use slackless_core::types::{TeamId, User};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let (b0, c0) = cx.update(|cx| make_live_workspace_bridge("T0WS0", "Alpha", "C0ALPHA", cx));
        let (b1, c1) = cx.update(|cx| make_live_workspace_bridge("T0WS1", "Beta", "C0BETA", cx));
        let mut fx0 = b0.snapshot(&HashMap::new()).expect("ws0 snapshot");
        fx0.set_rail_workspaces(vec![
            b0.team_summary().expect("ws0 team"),
            b1.team_summary().expect("ws1 team"),
        ]);

        // Seed peer user and mute both C0BETA and C0BETA2 in ws1 before visiting & parking ws1.
        let mute_both = serde_json::json!({
            "all_notifications_prefs": serde_json::json!({
                "channels": {
                    "C0BETA": { "muted": true },
                    "C0BETA2": { "muted": true }
                }
            })
            .to_string(),
        });
        {
            let mut store = c1.store().lock().expect("ws1 store lock");
            store
                .upsert_users(
                    &TeamId::from("T0WS1"),
                    &[User {
                        id: UserId::from("U0PEER"),
                        name: "peer".into(),
                        real_name: Some("Peer".into()),
                        ..Default::default()
                    }],
                )
                .expect("upsert ws1 peer");
            store
                .replace_prefs(&TeamId::from("T0WS1"), &mute_both)
                .expect("mute both ws1 channels");
        }

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx0), vec![b0, b1], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();
        let _ = c0.drain_commands();
        let _ = c1.drain_commands();

        let recorder = helpers::TestRecordingPlatform::default();
        let notified = recorder.notified.clone();

        // Visit ws1 so its snapshot loads with C0BETA2 muted, then return to ws0 to park ws1.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.os = Rc::new(recorder);
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    s.show_preview = true;
                    s.notify_level = 0;
                    s.schedule_enabled = false;
                    s.show_dock_badge = true;
                    s.badge_on_unreads = true;
                    prefs.load_settings(s, window, cx);
                });
                a.switch_workspace(1, window, cx);
            });
        });
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(0, window, cx);
            });
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                assert_eq!(a.workspace, 0);
                let parked = a.slots[1].parked.as_ref().expect("ws1 must be parked");
                assert_eq!(
                    parked.fixtures.notify_levels.get(&ChannelId::from("C0BETA2")),
                    Some(&NotifyLevel::Muted),
                    "precondition: stale parked fixtures must hold C0BETA2 as Muted"
                );

                // While still muted, unread count + live message on C0BETA2 are suppressed.
                a.on_workspace_event(
                    1,
                    &Event::Counts(Box::new(ClientCounts {
                        channels: vec![ConversationCounts {
                            id: ChannelId::from("C0BETA2"),
                            has_unreads: true,
                            mention_count: 0,
                            ..Default::default()
                        }],
                        ..Default::default()
                    })),
                    window,
                    cx,
                );
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: false,
                    },
                    "muted C0BETA2 must remain suppressed in workspace badge"
                );
                a.on_workspace_event(
                    1,
                    &Event::MessagePosted {
                        channel: ChannelId::from("C0BETA2"),
                        message: Box::new(Message {
                            ts: Ts::from("1760000300.000100"),
                            user: Some(UserId::from("U0PEER")),
                            text: "Suppressed while muted".into(),
                            ..Default::default()
                        }),
                    },
                    window,
                    cx,
                );
                assert!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty(),
                    "muted parked channel must suppress live desktop notifications"
                );

                // Unmute C0BETA2 in SQLite (leaving only C0BETA muted) while parked.fixtures is stale.
                let mute_beta_only = serde_json::json!({
                    "all_notifications_prefs":
                        serde_json::json!({ "channels": { "C0BETA": { "muted": true } } }).to_string(),
                });
                c1.store()
                    .lock()
                    .expect("ws1 store lock")
                    .replace_prefs(&TeamId::from("T0WS1"), &mute_beta_only)
                    .expect("unmute C0BETA2 in ws1 store");

                // SidebarChanged must invalidate and immediately re-cache authoritative levels.
                let expected_levels = Some(HashMap::from([(
                    ChannelId::from("C0BETA"),
                    NotifyLevel::Muted,
                )]));
                a.on_workspace_event(1, &Event::SidebarChanged, window, cx);
                assert_eq!(
                    a.slots[1].state.notify_levels, expected_levels,
                    "SidebarChanged on background slot with unread counts must cache fresh notify_levels"
                );
                assert_eq!(
                    a.workspace_badge(1, cx),
                    WorkspaceBadge {
                        mentions: 0,
                        has_unreads: true,
                    },
                    "unmuted C0BETA2 must immediately light up workspace badge"
                );

                // Clearing the cache and calling sync_badge directly must also cache notify_levels
                // in slot.state so subsequent sync_badge/workspace_badge calls do not re-read SQLite.
                a.slots[1].state.notify_levels = None;
                a.sync_badge(cx);
                assert_eq!(
                    a.slots[1].state.notify_levels, expected_levels,
                    "sync_badge must cache slot.state.notify_levels for background slots"
                );
                assert_eq!(
                    a.slots[1]
                        .parked
                        .as_ref()
                        .expect("ws1 still parked")
                        .fixtures
                        .notify_levels
                        .get(&ChannelId::from("C0BETA2")),
                    Some(&NotifyLevel::Muted),
                    "parked.fixtures still holds stale Muted for C0BETA2"
                );

                // Incoming live message on unmuted C0BETA2 must deliver a desktop notification
                // instead of falling back to stale parked.fixtures.notify_levels.
                a.on_workspace_event(
                    1,
                    &Event::MessagePosted {
                        channel: ChannelId::from("C0BETA2"),
                        message: Box::new(Message {
                            ts: Ts::from("1760000300.000200"),
                            user: Some(UserId::from("U0PEER")),
                            text: "Alerts channel is back online".into(),
                            ..Default::default()
                        }),
                    },
                    window,
                    cx,
                );
            });
        });

        let notes = notified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            notes,
            vec![(
                "Beta — #alerts".to_owned(),
                "Peer: Alerts channel is back online".to_owned()
            )],
            "unmuting a parked background channel must deliver live notifications without falling back to stale parked.fixtures"
        );
    }

    #[::gpui::test]
    fn bg_auth_expired_connection_clear_and_popout_event_forwarding(cx: &mut gpui::TestAppContext) {
        use slackless_core::api::{CallInfo, GifItem};
        use slackless_core::rtm::ConnectionState;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let (b0, c0) = cx.update(|cx| make_live_workspace_bridge("T0WS0", "Alpha", "C0ALPHA", cx));
        let (b1, c1) = cx.update(|cx| make_live_workspace_bridge("T0WS1", "Beta", "C0BETA", cx));
        let mut fx0 = b0.snapshot(&HashMap::new()).expect("ws0 snapshot");
        fx0.set_rail_workspaces(vec![
            b0.team_summary().expect("ws0 team"),
            b1.team_summary().expect("ws1 team"),
        ]);

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx0), vec![b0, b1], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();
        let _ = c0.drain_commands();
        let _ = c1.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                // 1. Background `Event::AuthExpired` records `slot.state.auth_expired` without
                //    affecting the active workspace, and `ConnectionState::Connected` clears it
                //    even when the slot was already Connected.
                a.slots[1].state.connection = Some(ConnectionState::Connected {
                    fast_reconnect: false,
                });
                assert_eq!(a.slots[1].state.auth_expired, None);
                a.on_workspace_event(
                    1,
                    &Event::AuthExpired("token_revoked".to_owned()),
                    window,
                    cx,
                );
                assert_eq!(
                    a.slots[1].state.auth_expired.as_deref(),
                    Some("token_revoked"),
                    "background AuthExpired must populate slot.state.auth_expired"
                );
                assert_eq!(
                    a.ws.auth_expired, None,
                    "background AuthExpired must not taint active workspace auth_expired"
                );

                a.on_workspace_event(
                    1,
                    &Event::Connection(ConnectionState::Connected {
                        fast_reconnect: true,
                    }),
                    window,
                    cx,
                );
                assert_eq!(
                    a.slots[1].state.auth_expired, None,
                    "Connected on background slot must clear auth_expired"
                );

                // 2. Background `CommandResponse`, `CommandFailed`, `GifResults`, and
                //    `CallInfoLoaded` deliver user feedback / popout updates without corrupting
                //    active-workspace state.
                let toasts_before = window.notifications(cx).len();
                a.on_workspace_event(
                    1,
                    &Event::CommandResponse {
                        channel: ChannelId::from("C0BETA"),
                        command: "/jira".to_owned(),
                        response_type: Some("ephemeral".to_owned()),
                        text: "Created PROJ-99".to_owned(),
                        thread_ts: None,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before + 1,
                    "background CommandResponse must surface a toast"
                );

                a.on_workspace_event(
                    1,
                    &Event::CommandFailed {
                        command: "subscriptions.thread.getView".to_owned(),
                        error: "offline".to_owned(),
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before + 1,
                    "internal background thread-view failure must not spam toast"
                );

                a.on_workspace_event(
                    1,
                    &Event::CommandFailed {
                        command: "/jira".to_owned(),
                        error: "not_allowed".to_owned(),
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before + 2,
                    "background CommandFailed must show formatted toast"
                );

                // Background GifResults & CallInfoLoaded(Ok) must not crash or toast; Err toasts.
                a.on_workspace_event(
                    1,
                    &Event::GifResults {
                        query: "cats".to_owned(),
                        gifs: vec![GifItem {
                            id: "g1".to_owned(),
                            title: "Cat".to_owned(),
                            still_url: "https://example.com/cat-still.gif".to_owned(),
                            preview_url: "https://example.com/cat-prev.gif".to_owned(),
                            url: "https://example.com/cat.gif".to_owned(),
                        }],
                    },
                    window,
                    cx,
                );
                a.on_workspace_event(
                    1,
                    &Event::CallInfoLoaded {
                        call_id: "R0BG1".to_owned(),
                        call: Ok(Box::new(CallInfo {
                            id: "R0BG1".to_owned(),
                            title: Some("Standup".to_owned()),
                            ..Default::default()
                        })),
                    },
                    window,
                    cx,
                );
                assert_eq!(window.notifications(cx).len(), toasts_before + 2);
                a.on_workspace_event(
                    1,
                    &Event::CallInfoLoaded {
                        call_id: "R0BG2".to_owned(),
                        call: Err("call_not_found".to_owned()),
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before + 3,
                    "background CallInfoLoaded(Err) must surface error toast"
                );
            });
        });
    }

    #[::gpui::test]
    fn bg_reply_broadcast_channel_mentions_and_switch_dedup(cx: &mut gpui::TestAppContext) {
        use slackless_core::types::{MessageSubtype, TeamId, User};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let (b0, c0) = cx.update(|cx| make_live_workspace_bridge("T0WS0", "Alpha", "C0SHARED", cx));
        let (b1, c1) = cx.update(|cx| make_live_workspace_bridge("T0WS1", "Beta", "C0SHARED", cx));
        for (handle, tid) in [(&c0, "T0WS0"), (&c1, "T0WS1")] {
            handle
                .store()
                .lock()
                .expect("store lock")
                .upsert_users(
                    &TeamId::from(tid),
                    &[User {
                        id: UserId::from("U0PEER"),
                        name: "peer".into(),
                        real_name: Some("Peer".into()),
                        ..Default::default()
                    }],
                )
                .expect("upsert peer");
        }
        let mut fx0 = b0.snapshot(&HashMap::new()).expect("ws0 snapshot");
        fx0.set_rail_workspaces(vec![
            b0.team_summary().expect("ws0 team"),
            b1.team_summary().expect("ws1 team"),
        ]);

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx0), vec![b0, b1], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();
        let _ = c0.drain_commands();
        let _ = c1.drain_commands();

        let recorder = helpers::TestRecordingPlatform::default();
        let notified = recorder.notified.clone();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.os = Rc::new(recorder);
                a.window_active = false;
                a.recent_notified_tags.clear();
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    s.schedule_enabled = false;
                    s.mute_sounds = true;
                    s.notify_level = 1; // Mentions
                    s.notify_channel_mentions = false;
                    s.thread_replies = false;
                    prefs.load_settings(s, window, cx);
                });

                // 1. Background `<!here>` is suppressed when `notify_channel_mentions = false`,
                //    while direct `<@U0ME>` still notifies.
                a.on_workspace_event(
                    1,
                    &Event::MessagePosted {
                        channel: ChannelId::from("C0SHARED"),
                        message: Box::new(Message {
                            ts: Ts::from("1760000900.000100"),
                            user: Some(UserId::from("U0PEER")),
                            text: "<!here> noisy broadcast".into(),
                            ..Default::default()
                        }),
                    },
                    window,
                    cx,
                );
                assert!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_empty(),
                    "notify_channel_mentions=false must suppress background <!here> notification"
                );

                // 2. Background `ReplyBroadcast` folds unread into channel and notifies under
                //    Everything even when `thread_replies = false` and parent != self.
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.notify_level = 0; // Everything
                    prefs.load_settings(s, window, cx);
                });
                let reply_bcast = Message {
                    ts: Ts::from("1760000901.000100"),
                    thread_ts: Some(Ts::from("1760000800.000100")),
                    parent_user_id: Some(UserId::from("U0OTHER")),
                    subtype: Some(MessageSubtype::ReplyBroadcast),
                    user: Some(UserId::from("U0PEER")),
                    text: "shared across channel".into(),
                    ..Default::default()
                };
                a.on_workspace_event(
                    1,
                    &Event::MessagePosted {
                        channel: ChannelId::from("C0SHARED"),
                        message: Box::new(reply_bcast.clone()),
                    },
                    window,
                    cx,
                );
                assert!(
                    a.slots[1]
                        .state
                        .counts
                        .get(&ChannelId::from("C0SHARED"))
                        .is_some_and(|c| c.has_unreads),
                    "background ReplyBroadcast must fold unread into channel counts"
                );
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    1,
                    "background ReplyBroadcast must notify under channel Everything policy"
                );

                // 3. Same Slack Connect channel + ts in workspace 0 (foreground) does NOT collide
                //    with workspace 1's dedup tag; switching to workspace 1 and replaying ws1's
                //    message in foreground DOES deduplicate. Park on C0SHARED2 so C0SHARED is
                //    off-screen in both workspaces regardless of window focus state.
                a.select(ChannelId::from("C0SHARED2"), cx);
                a.message_posted(&ChannelId::from("C0SHARED"), &reply_bcast, window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    2,
                    "workspace 0 foreground tag must not collide with workspace 1 tag on shared channel"
                );

                a.switch_workspace(1, window, cx);
            });
        });
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                assert_eq!(a.workspace, 1);
                a.select(ChannelId::from("C0SHARED2"), cx);
                let reply_bcast = Message {
                    ts: Ts::from("1760000901.000100"),
                    thread_ts: Some(Ts::from("1760000800.000100")),
                    parent_user_id: Some(UserId::from("U0OTHER")),
                    subtype: Some(MessageSubtype::ReplyBroadcast),
                    user: Some(UserId::from("U0PEER")),
                    text: "shared across channel".into(),
                    ..Default::default()
                };
                a.message_posted(&ChannelId::from("C0SHARED"), &reply_bcast, window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    2,
                    "switching to workspace 1 and replaying the same message must deduplicate via ws:1:msg:..."
                );

                // Control: a distinct message on workspace 1 in the same channel DOES notify,
                // confirming workspace 1 fixtures are hydrated and only the duplicate was suppressed.
                let fresh_ws1 = Message {
                    ts: Ts::from("1760000902.000100"),
                    user: Some(UserId::from("U0PEER")),
                    text: "new message on ws1".into(),
                    ..Default::default()
                };
                a.message_posted(&ChannelId::from("C0SHARED"), &fresh_ws1, window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    3,
                    "control: fresh message on workspace 1 must notify"
                );
            });
        });
    }
}
