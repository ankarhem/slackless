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
                self.sync_badge(cx);
                cx.notify();
            }
            Event::SelfDndUpdated(_) | Event::SelfDndAnswered(_) | Event::SelfDndRead(_) => {
                self.dnd_event(ws_index, event, cx);
            }
            Event::ActivityView { feed, cursor } => {
                if cursor.is_none()
                    && let Ok(feed) = feed.as_deref()
                {
                    let unread = feed.items.iter().filter(|item| item.unread).count();
                    slot.activity_unread = u32::try_from(unread).unwrap_or(u32::MAX);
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
                self.drafts.update(cx, |drafts, cx| {
                    drafts.confirm_scheduled(
                        ws_index,
                        channel,
                        *post_at,
                        scheduled_message_id.clone(),
                        cx,
                    );
                });
                cx.notify();
            }
            Event::Error(error) => {
                tracing::warn!(workspace = %slot.team.id, error = %error, "background workspace core error");
                if error.starts_with("chat.scheduleMessage:")
                    || error.starts_with("chat.deleteScheduledMessage:")
                {
                    self.drafts
                        .update(cx, |drafts, cx| drafts.drop_pending_scheduled(ws_index, cx));
                }
            }
            Event::AuthExpired(error) => {
                tracing::warn!(
                    workspace = %slot.team.id,
                    error = %error,
                    "Slack rejected the saved session for background workspace"
                );
            }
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
                // Notification levels may have changed: read them again when next needed.
                slot.state.notify_levels = None;
                // A visited background workspace's parked snapshot is now stale: reload it on return.
                if slot.parked.is_some() {
                    slot.state.reload = Some(Reload::Full);
                }
                // Refresh this background workspace's team name/icon if hydrate just stored a
                // richer `team.info` record (O(1) single-row team lookup).
                let fresh_team = slot.bridge.as_ref().and_then(CoreBridge::team_summary);
                if let Some(team) = fresh_team
                    && slot.team != team
                {
                    slot.team = team;
                    self.sync_rail(cx);
                    self.sync_badge(cx);
                    self.update_menus(cx);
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
            Event::Usergroups(groups) => slot.state.usergroups = groups.clone(),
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
                let became_connected = matches!(
                    state,
                    slackless_core::rtm::ConnectionState::Connected { .. }
                ) && !matches!(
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
                if became_connected {
                    self.dnd_connected(ws_index, cx);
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
                slot.state
                    .bots
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(bot_id.clone(), profile.clone());
            }
            Event::Presence { users, presence } => {
                slot.state
                    .presence
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend(users.iter().map(|u| (u.clone(), presence.clone())));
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
                self.sync_badge(cx);
                cx.notify();
            }
            Event::MessagePosted { channel, message } => {
                let bg_ctx = (slot.bridge.as_ref())
                    .and_then(|b| b.bg_message_context(channel, message.user.as_ref()));
                let (mentioned, notifications_on) = {
                    let settings = self.preferences.read(cx).settings();
                    let mentioned = (bg_ctx.as_ref()).is_some_and(|ctx| {
                        mentions_me(&message.text, &ctx.self_user, &settings.keywords)
                    });
                    (mentioned, settings.desktop_notifications)
                };
                let reply = message
                    .thread_ts
                    .as_ref()
                    .is_some_and(|ts| *ts != message.ts);
                let broadcast =
                    message.subtype == Some(slackless_core::types::MessageSubtype::ThreadBroadcast);
                let counts_in_channel =
                    !message.hidden && !message.is_ephemeral && (!reply || broadcast);
                if counts_in_channel {
                    let me = bg_ctx.as_ref().map(|ctx| &ctx.self_user);
                    let arrival = if me.is_some_and(|me| message.user.as_ref() == Some(me)) {
                        Arrival::Own
                    } else {
                        let kind = (bg_ctx.as_ref())
                            .and_then(|ctx| ctx.conversation.as_ref())
                            .map(Conversation::kind)
                            .or_else(|| super::event_kind(channel, message));
                        super::unread_arrival(kind, mentioned)
                    };
                    let unread = matches!(arrival, Arrival::Unread { .. });
                    slot.state.fold_message(channel, &message.ts, arrival);
                    if unread {
                        if let Some(parked) = &slot.parked {
                            parked
                                .views
                                .sidebar
                                .update(cx, |s, cx| s.mark_unread(channel, cx));
                        }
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
                let levels = slot.state.notify_levels.get_or_insert_with(|| {
                    (slot.bridge.as_ref())
                        .and_then(|bridge| bridge.placeholder(&HashMap::new()))
                        .map(|mut prefs| mem::take(&mut prefs.notify_levels))
                        .unwrap_or_default()
                });
                let level = levels.get(channel).copied();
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
            let settings = self.preferences.read(cx).settings();
            super::decide_message_notification(&super::NotificationInput {
                self_user,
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
        let tag = format!("bg:{ws_index}:{channel}:{}", message.ts);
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
}
