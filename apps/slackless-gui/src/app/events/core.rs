//! Active-workspace `CoreBridge` event dispatch.

use super::super::*;

impl App {
    /// Live mode: fold a core event into the views.
    pub(in crate::app) fn on_core_event(
        &mut self,
        event: &Event,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            Event::Conversations(_) | Event::SidebarChanged => self.reload_live(window, cx),
            Event::StarSettled { channel, .. } => {
                // With every write answered, re-read: a failed sections read sends no
                // `SidebarChanged`, and Slack's sections must still decide.
                if self
                    .sidebar
                    .update(cx, |sidebar, _| sidebar.star_settled(channel))
                {
                    self.reload_live(window, cx);
                }
            }
            Event::UsersChanged(users) => self.reload_users(users, window, cx),
            Event::Counts(counts) => self.on_counts_event(counts, window, cx),
            Event::ReadMarker { channel, ts } => {
                self.apply_read_marker(channel, ts, cx);
            }
            Event::StoreChanged { channel } => self.on_store_changed_event(channel, cx),
            Event::HistoryRangeLoaded {
                channel,
                since,
                outcome,
                detached,
            } => {
                if self
                    .pending_remote_jump
                    .as_ref()
                    .is_some_and(|pending| pending.channel == *channel && pending.since == *since)
                    && let Some(pending) = self.pending_remote_jump.take()
                    && self.channel == pending.channel
                    && self.messages.read(cx).is_current_jump(pending.jump)
                {
                    match outcome {
                        slackless_core::HistoryRangeOutcome::Failed {
                            message: err,
                            network,
                        } => {
                            if (self.is_connection_offline() || *network)
                                && let Some(inspect) = self.bridge.inspect_raw_history_since(
                                    pending.channel.clone(),
                                    pending.since,
                                    self.messages
                                        .read(cx)
                                        .live_tail_oldest(&pending.channel, cx),
                                    1,
                                )
                            {
                                let epoch = self.workspace_epoch;
                                let err = err.clone();
                                cx.spawn_in(window, async move |this, cx| {
                                    let (raw_oldest, _) =
                                        cx.background_executor().spawn(inspect).await;
                                    let has_raw =
                                        raw_oldest.as_ref().and_then(Ts::secs).is_some_and(
                                            |secs| pending.since <= 0 || secs <= pending.since,
                                        );
                                    let _ = this.update_in(cx, |app, window, cx| {
                                        if app.workspace_epoch != epoch
                                            || app.channel != pending.channel
                                            || !app.messages.read(cx).is_current_jump(pending.jump)
                                        {
                                            return;
                                        }
                                        if has_raw {
                                            app.load_since_with_mode(
                                                &pending.channel,
                                                pending.since,
                                                pending.jump,
                                                false,
                                                None,
                                                true,
                                                window,
                                                cx,
                                            );
                                        } else {
                                            if !app.is_connection_offline() {
                                                notify(
                                                    "Couldn't load older messages",
                                                    err,
                                                    window,
                                                    cx,
                                                );
                                            }
                                            app.messages.update(cx, |list, cx| {
                                                list.finish_jump(
                                                    pending.jump,
                                                    crate::messages::JumpFinish::Failed,
                                                    cx,
                                                );
                                            });
                                        }
                                    });
                                })
                                .detach();
                            } else {
                                notify("Couldn't load older messages", err.clone(), window, cx);
                                self.messages.update(cx, |list, cx| {
                                    list.finish_jump(
                                        pending.jump,
                                        crate::messages::JumpFinish::Failed,
                                        cx,
                                    );
                                });
                            }
                        }
                        slackless_core::HistoryRangeOutcome::Reached
                        | slackless_core::HistoryRangeOutcome::Start => {
                            if let Some(window_msgs) = detached {
                                self.resolve_named_users(window_msgs);
                                let finish = if matches!(
                                    outcome,
                                    slackless_core::HistoryRangeOutcome::Reached
                                ) {
                                    crate::messages::JumpFinish::Reached
                                } else {
                                    crate::messages::JumpFinish::Start
                                };
                                let reveal_unavailable = self.messages.update(cx, |list, cx| {
                                    list.set_detached_history(
                                        pending.channel.clone(),
                                        window_msgs.clone(),
                                        crate::messages::DetachedSource::Remote,
                                        cx,
                                    );
                                    list.finish_jump(pending.jump, finish, cx)
                                });
                                if reveal_unavailable {
                                    notify(
                                        "Message not available",
                                        "This message is no longer available in channel history.",
                                        window,
                                        cx,
                                    );
                                }
                            } else {
                                self.load_since(
                                    &pending.channel,
                                    pending.since,
                                    pending.jump,
                                    false,
                                    Some(outcome.clone()),
                                    window,
                                    cx,
                                );
                            }
                        }
                    }
                }
            }
            Event::HistoryNewerLoaded {
                channel,
                after,
                generation,
                messages,
                reached_tail,
                connected_to_store,
                error,
            } => {
                let matches = self.channel == *channel && {
                    let list = self.messages.read(cx);
                    list.detached_generation(channel) == Some(*generation)
                        && list.newest_loaded(cx).as_ref() == Some(after)
                };
                if !matches {
                    return;
                }
                if let Some(err) = error {
                    let should_toast = self.messages.update(cx, |list, cx| {
                        list.record_newer_error(channel, *generation, after, cx)
                    });
                    if should_toast {
                        notify("Couldn't load newer messages", err.clone(), window, cx);
                    }
                } else {
                    self.resolve_named_users(messages);
                    self.messages.update(cx, |list, cx| {
                        list.append_newer_history(
                            channel.clone(),
                            *generation,
                            after,
                            messages.clone(),
                            *reached_tail,
                            connected_to_store.clone(),
                            cx,
                        );
                    });
                }
            }
            Event::HistoryOlderLoaded {
                channel,
                before,
                generation,
                messages,
                hit_start,
                error,
                network_error,
            } => {
                if *generation == 0 {
                    if self.ws.in_flight_attached_older.as_ref()
                        == Some(&(channel.clone(), before.clone()))
                    {
                        self.ws.in_flight_attached_older = None;
                    }
                    let expected_unverified = self
                        .ws
                        .unverified_history_anchor
                        .get(channel)
                        .and_then(|a| a.as_ref())
                        == Some(before);
                    let matches = self.channel == *channel && {
                        let list = self.messages.read(cx);
                        list.detached_generation(channel).is_none()
                            && (list.oldest_loaded(cx).as_ref() == Some(before)
                                || expected_unverified)
                    };
                    if !matches {
                        return;
                    }
                    if let Some(err) = error {
                        if self.is_connection_offline() || *network_error {
                            if *network_error && !self.is_connection_offline() {
                                self.record_attached_older_network_error(channel);
                            }
                            let raw_before = self
                                .messages
                                .read(cx)
                                .oldest_loaded(cx)
                                .unwrap_or_else(|| before.clone());
                            if let Some(read) =
                                self.bridge.raw_history(channel.clone(), Some(raw_before))
                            {
                                let epoch = self.workspace_epoch;
                                let channel = channel.clone();
                                let anchor = before.clone();
                                let err = err.clone();
                                cx.spawn_in(window, async move |this, cx| {
                                    let raw_older = cx.background_executor().spawn(read).await;
                                    let _ = this.update_in(cx, |app, window, cx| {
                                        if app.workspace_epoch != epoch || app.channel != channel {
                                            return;
                                        }
                                        if !raw_older.is_empty() {
                                            app.ws
                                                .unverified_history_anchor
                                                .entry(channel.clone())
                                                .or_insert(Some(anchor));
                                            app.resolve_named_users(&raw_older);
                                            app.messages.update(cx, |list, cx| {
                                                list.prepend_history(
                                                    channel.clone(),
                                                    raw_older,
                                                    cx,
                                                );
                                            });
                                        } else if !app.is_connection_offline() {
                                            notify("Couldn't load older messages", err, window, cx);
                                        }
                                    });
                                })
                                .detach();
                            } else if !self.is_connection_offline() {
                                notify("Couldn't load older messages", err.clone(), window, cx);
                            }
                        } else {
                            notify("Couldn't load older messages", err.clone(), window, cx);
                        }
                        return;
                    }
                    self.ws.attached_older_retry_after.remove(channel);
                    if *hit_start {
                        self.ws.remote_history_start_known.insert(channel.clone());
                        self.ws.history_complete.insert(channel.clone());
                        self.ws.unverified_history_anchor.remove(channel);
                    }
                    if !messages.is_empty() {
                        // N2: read the freshly persisted page back from SQLite so tombstones
                        // (`deleted = 1`) in this range render immediately as deleted rows.
                        if let Some(read) = self.bridge.history_page_after_fetch(
                            channel.clone(),
                            before.clone(),
                            messages.len().saturating_add(64),
                        ) {
                            let epoch = self.workspace_epoch;
                            let channel = channel.clone();
                            let fallback = messages.clone();
                            let fallback_min = fallback.first().map(|m| m.ts.clone());
                            let hit_start = *hit_start;
                            cx.spawn(async move |this, cx| {
                                let (stored_rows, store_floor) =
                                    cx.background_executor().spawn(read).await;
                                let _ = this.update(cx, |app, cx| {
                                    if app.workspace_epoch != epoch
                                        || app.channel != channel
                                        || app
                                            .messages
                                            .read(cx)
                                            .detached_generation(&channel)
                                            .is_some()
                                    {
                                        return;
                                    }
                                    let page = if !stored_rows.is_empty() {
                                        stored_rows
                                    } else {
                                        fallback
                                    };
                                    app.resolve_named_users(&page);
                                    app.messages.update(cx, |list, cx| {
                                        list.prepend_history(channel.clone(), page, cx);
                                    });
                                    if hit_start {
                                        app.ws.unverified_history_anchor.remove(&channel);
                                    } else if app
                                        .ws
                                        .unverified_history_anchor
                                        .contains_key(&channel)
                                    {
                                        let new_floor = store_floor.or(fallback_min);
                                        let oldest = app.messages.read(cx).oldest_loaded(cx);
                                        if new_floor
                                            .as_ref()
                                            .zip(oldest.as_ref())
                                            .is_some_and(|(f, o)| f <= o)
                                        {
                                            app.ws.unverified_history_anchor.remove(&channel);
                                        } else if let Some(floor) = new_floor {
                                            app.ws
                                                .unverified_history_anchor
                                                .insert(channel.clone(), Some(floor));
                                            app.messages.update(cx, |list, _| {
                                                list.forget_older_request();
                                            });
                                        }
                                    }
                                });
                            })
                            .detach();
                        } else {
                            self.resolve_named_users(messages);
                            self.messages.update(cx, |list, cx| {
                                list.prepend_history(channel.clone(), messages.clone(), cx);
                            });
                        }
                    }
                    return;
                }
                let matches = self.channel == *channel && {
                    let list = self.messages.read(cx);
                    list.detached_generation(channel) == Some(*generation)
                        && list.oldest_loaded(cx).as_ref() == Some(before)
                };
                if !matches {
                    return;
                }
                if let Some(err) = error {
                    let should_toast = self.messages.update(cx, |list, cx| {
                        list.record_older_error(channel, *generation, before, cx)
                    });
                    if should_toast {
                        notify("Couldn't load older messages", err.clone(), window, cx);
                    }
                } else {
                    self.resolve_named_users(messages);
                    self.messages.update(cx, |list, cx| {
                        list.prepend_detached_older(
                            channel.clone(),
                            *generation,
                            before,
                            messages.clone(),
                            *hit_start,
                            cx,
                        );
                    });
                }
            }
            Event::AuthExpired(error) => {
                self.activity
                    .update(cx, |view, cx| view.clear_all_pending_settings(cx));
                let first_transition = self.ws.auth_expired.is_none();
                self.ws.auth_expired = Some(error.clone());
                if first_transition {
                    notify(
                        "Slack session expired",
                        "Your Slack session expired. Sign in again to reconnect.",
                        window,
                        cx,
                    );
                }
                tracing::warn!(
                    error = %error,
                    "Slack rejected the saved session; sign in again with `slackless-gui --sign-in`"
                );
                cx.notify();
            }
            Event::CommandFailed { command, error }
                if command == "subscriptions.thread.getView" =>
            {
                // Offline / API error fallback: populate Threads from local SQLite store instead
                // of leaving the spinner stuck.
                self.load_threads_store_fallback(cx);
                tracing::warn!(command = %command, error = %error, "thread view command failed");
            }
            Event::CommandFailed { command, error } => {
                let (title, detail) = crate::slash::format_command_error(command, error);
                notify(&title, detail.clone(), window, cx);
                // Mirror Slack's inline dismissible ephemeral error response (`F-COLLAB-685`).
                let channel = self.channel.clone();
                let mut eph = self.fixtures.local_message(&channel, detail, None);
                eph.user = None;
                eph.username = Some("Slackbot".to_owned());
                eph.is_ephemeral = true;
                self.messages
                    .update(cx, |list, cx| list.append(channel, eph, cx));
            }
            Event::CommandResponse {
                channel,
                command,
                response_type,
                text,
                thread_ts,
            } => {
                // Render inline `chat.command` response (`F-COLLAB-684`): `"in_channel"` stays
                // visible as a channel post; `"ephemeral"` (or default) shows the dismissible
                // "Only visible to you" banner.
                let is_ephemeral = !response_type
                    .as_deref()
                    .is_some_and(|rt| rt.eq_ignore_ascii_case("in_channel"));
                let mut msg = self
                    .fixtures
                    .local_message(channel, text.clone(), thread_ts.clone());
                msg.user = None;
                msg.username = Some(command.clone());
                msg.is_ephemeral = is_ephemeral;
                if let Some(root_ts) = thread_ts {
                    self.thread.update(cx, |panel, cx| {
                        panel.append_ephemeral(channel, root_ts, msg, cx);
                    });
                } else {
                    self.messages
                        .update(cx, |list, cx| list.append(channel.clone(), msg, cx));
                }
            }
            Event::Typing {
                channel,
                user,
                thread_ts,
            } => self.someone_typing(channel, user, thread_ts.as_ref(), cx),
            Event::MessagePosted { channel, message } => {
                self.message_posted(channel, message, window, cx)
            }
            Event::Error(error) => {
                tracing::warn!(error = %error, "slackless core error");
                if error.starts_with("chat.scheduleMessage:") {
                    self.on_schedule_message_error(self.workspace, cx);
                } else if error.starts_with("chat.deleteScheduledMessage:") {
                    // Deletion failed: reload the authoritative scheduled list rather than
                    // dropping unrelated optimistic (`id: None`) scheduled entries.
                    self.bridge.send(MessagingCommand::LoadScheduledMessages);
                }
                if error.starts_with("conversations.join:") {
                    self.directory.update(cx, |dir, cx| dir.rollback_joins(cx));
                    self.sidebar.update(cx, |s, cx| s.rollback_joins(cx));
                }
                if error.starts_with("conversations.open:") {
                    // The DM a New message waits on will not open: drop its text (toasted below)
                    // rather than leave it for whichever DM opens next.
                    self.pending_dm = None;
                }
                let mut rolled_back = false;
                if error.starts_with("canvases.edit:") {
                    crate::canvas::rollback_live_optimistic_edits(cx);
                    rolled_back = true;
                }
                if error.starts_with("lists.cells.update:") {
                    crate::lists::rollback_pending_cells(cx);
                    rolled_back = true;
                }
                if error.starts_with("lists.records.archive:") {
                    crate::lists::rollback_optimistic_archives(cx);
                    rolled_back = true;
                }
                if is_message_mutation_error(error) {
                    if error.starts_with("chat.postMessage:") {
                        if self.thread_visible()
                            && let Some((thread_channel, thread_ts)) =
                                self.thread.read(cx).open_thread()
                        {
                            self.thread.update(cx, |panel, _| {
                                panel.discard_pending_optimistic(&thread_channel, &thread_ts);
                            });
                        }
                        self.threads.update(cx, |view, cx| {
                            view.discard_pending_optimistic(cx);
                        });
                    }
                    self.reload_visible_messages_from_store(cx);
                    if self.page == MainPage::Threads && !self.fixtures.sample {
                        self.bridge.send(MessagingCommand::FetchThreads);
                    }
                    let team = self
                        .bridge
                        .team_id()
                        .or_else(|| self.fixtures.own_team_id())
                        .cloned();
                    crate::popout::reload_from_store_for_workspace(
                        self.workspace,
                        team.as_ref(),
                        cx,
                    );
                    rolled_back = true;
                }
                if rolled_back {
                    cx.notify();
                }
                if let Some(title) = user_facing_error_title(error) {
                    notify(title, error.clone(), window, cx);
                }
            }
            Event::BotProfileLoaded { bot_id, profile } => {
                let changed = {
                    let mut map = self.ws.bots.write().unwrap_or_else(PoisonError::into_inner);
                    if map.get(bot_id) == Some(profile) {
                        false
                    } else {
                        map.insert(bot_id.clone(), profile.clone());
                        true
                    }
                };
                if changed {
                    self.notify_people_views(window, cx);
                }
            }
            Event::Presence { users, presence } => {
                // Every snapshot shares this map: update it in place and repaint the active views
                // that draw people only when at least one user's presence actually changed.
                let changed = {
                    let mut map = self
                        .ws
                        .presence
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    let mut any_changed = false;
                    for user in users {
                        if map.get(user) != Some(presence) {
                            map.insert(user.clone(), presence.clone());
                            any_changed = true;
                        }
                    }
                    any_changed
                };
                if changed {
                    self.notify_people_views(window, cx);
                }
            }
            Event::DndPaused { user, paused } => {
                self.ws.peer_dnd_paused.insert(user.clone(), *paused);
                cx.notify();
            }
            Event::ThreadsView(view) => {
                let total_unread = view.total_unread_replies;
                self.threads
                    .update(cx, |threads, cx| threads.set_remote((**view).clone(), cx));
                if total_unread == 0 {
                    self.sidebar
                        .update(cx, |s, cx| s.set_thread_counts(false, 0, cx));
                    self.sync_badge(cx);
                } else if self.page == MainPage::Threads {
                    let settings = self.preferences.read(cx).settings();
                    let allow_mark = settings.mark_read != 2
                        && (!settings.no_bg_mark_read || self.window_active);
                    if allow_mark {
                        self.auto_mark_threads_view_read(cx);
                    }
                }
                cx.notify();
            }
            Event::ThreadReadMarker {
                channel,
                thread_ts,
                last_read,
            } => {
                if let Some(cursor) = last_read {
                    self.ws
                        .marked_threads
                        .insert((channel.clone(), thread_ts.clone()), cursor.clone());
                }
                self.threads.update(cx, |threads, cx| {
                    threads.mark_thread_read(channel, thread_ts, last_read.as_ref(), false, cx);
                });
                self.sync_thread_sidebar_counts(cx);
            }
            Event::ActivityView {
                filter,
                feed,
                cursor,
            } => match feed.as_deref() {
                Ok(feed) => {
                    self.activity.update(cx, |view, cx| {
                        if let Some(cursor) = cursor.as_deref() {
                            view.append_remote_for_filter(filter, cursor, feed.clone(), cx);
                        } else {
                            view.show_remote_for_filter(filter, feed.clone(), cx);
                        }
                    });
                }
                Err(text) => {
                    self.activity.update(cx, |view, cx| {
                        if let Some(cursor) = cursor.as_deref() {
                            view.show_more_error_for_filter(filter, cursor, text, cx);
                        } else {
                            view.show_error_for_filter(filter, text, cx);
                        }
                    });
                }
            },
            Event::ConversationOpened(channel) => {
                self.select(channel.clone(), cx);
                let waiting = self
                    .pending_dm
                    .as_ref()
                    .map(|pending| pending.users.clone());
                if let Some(users) = waiting {
                    self.deliver_pending_dm(users, channel.clone(), window, cx);
                }
            }
            Event::ChannelManagers { channel, users } => {
                self.ws
                    .channel_managers
                    .insert(channel.clone(), users.clone());
                self.details.update(cx, |details, cx| {
                    details.set_managers(channel, users.clone(), cx)
                });
            }
            Event::ChannelPrefs { channel, prefs } => {
                let restricted = prefs.enable_at_channel == Some(false);
                self.ws
                    .channel_prefs
                    .insert(channel.clone(), (**prefs).clone());
                if restricted
                    && !self.fixtures.sample
                    && self.ws.channel_managers_requested.insert(channel.clone())
                {
                    self.bridge.send(ChannelCommand::FetchChannelManagers {
                        channel: channel.clone(),
                    });
                }
                cx.notify();
            }
            Event::ConnectInvitesLoaded(invites) => {
                self.tools_page
                    .update(cx, |tp, cx| tp.set_connect_invites(invites.clone(), cx));
            }
            Event::SharedInviteSent { .. } => {
                notify(
                    "Slack Connect invitation sent",
                    "The external organization has been invited.",
                    window,
                    cx,
                );
                self.bridge.send(ChannelCommand::ListConnectInvites);
            }
            Event::SharedInviteAccepted { channel_id, .. } => {
                notify(
                    "Slack Connect invitation accepted",
                    "You joined the shared channel.",
                    window,
                    cx,
                );
                self.bridge.send(ChannelCommand::ListConnectInvites);
                if let Some(ch) = channel_id {
                    self.select(ch.clone(), cx);
                }
            }
            Event::SharedInviteRevoked { .. } => {
                notify(
                    "Slack Connect invitation revoked",
                    "The outgoing invitation was cancelled.",
                    window,
                    cx,
                );
                self.bridge.send(ChannelCommand::ListConnectInvites);
            }
            Event::ConversationInfo {
                channel,
                num_members,
                num_apps,
                members,
            } => self.on_conversation_info_event(channel, *num_members, *num_apps, members, cx),
            Event::PinsLoaded { channel, pins } => {
                // File pins are left to the Files & links tab; the panel lists messages.
                let messages = pins.as_ref().map_err(Clone::clone).map(|pins| {
                    pins.iter()
                        .filter_map(|pin| pin.message.clone())
                        .collect::<Vec<_>>()
                });
                if let Ok(messages) = &messages {
                    self.resolve_named_users(messages);
                }
                self.ws.pins.insert(channel.clone(), messages);
                cx.notify();
            }
            Event::BookmarksLoaded { channel, bookmarks } => {
                self.ws.bookmarks.insert(channel.clone(), bookmarks.clone());
                cx.notify();
            }
            Event::Connection(state) => {
                let became_connected = matches!(
                    state,
                    slackless_core::rtm::ConnectionState::Connected { .. }
                ) && !matches!(
                    self.ws.connection,
                    Some(slackless_core::rtm::ConnectionState::Connected { .. })
                );
                if matches!(
                    state,
                    slackless_core::rtm::ConnectionState::Connected { .. }
                ) {
                    self.ws.auth_expired = None;
                }
                let was_offline = self.is_connection_offline();
                // Keep the workspace visibly offline across repeated RTM dial retries so
                // `is_connection_offline()`, `ThreadPanel`, and the connection banner never flip
                // online or flash "Reconnected" before a socket actually connects.
                if !(was_offline
                    && matches!(state, slackless_core::rtm::ConnectionState::Connecting))
                {
                    self.ws.connection = Some(state.clone());
                }
                let offline = self.is_connection_offline();
                self.thread
                    .update(cx, |panel, cx| panel.set_offline(offline, cx));
                if became_connected && !self.fixtures.sample {
                    self.bridge.send(MessagingCommand::LoadScheduledMessages);
                    crate::media::retry_failed_images(cx, true);
                    self.ws.in_flight_attached_older = None;
                    self.ws.attached_older_retry_after.clear();
                    self.ws.initial_history_requested.clear();
                    let open_channel = self.channel.clone();
                    self.messages.update(cx, |list, cx| {
                        list.clear_detached_retry_backoffs(cx);
                        if list.detached_source(&open_channel).is_none() {
                            list.forget_older_request();
                        }
                    });
                    if self.ws.unverified_history_anchor.get(&open_channel) == Some(&None)
                        && self.bridge.is_live()
                        && self
                            .ws
                            .initial_history_requested
                            .insert(open_channel.clone())
                    {
                        self.bridge
                            .send(ChannelCommand::FetchLatestHistory(open_channel));
                    } else if self.bridge.is_live()
                        && !open_channel.as_str().is_empty()
                        && let Some(read_state) =
                            self.bridge.history_floor_state(open_channel.clone())
                    {
                        let epoch = self.workspace_epoch;
                        cx.spawn(async move |this, cx| {
                            let state = cx.background_executor().spawn(read_state).await;
                            if state.is_some_and(|st| !st.tail_verified) {
                                let _ = this.update(cx, |app, _| {
                                    if app.workspace_epoch == epoch
                                        && app.channel == open_channel
                                        && !app.is_connection_offline()
                                        && app.bridge.is_live()
                                        && app
                                            .ws
                                            .initial_history_requested
                                            .insert(open_channel.clone())
                                    {
                                        app.bridge
                                            .send(ChannelCommand::FetchLatestHistory(open_channel));
                                    }
                                });
                            }
                        })
                        .detach();
                    }
                    if self.thread_visible()
                        && let Some((thread_channel, thread_ts)) =
                            self.thread.read(cx).open_thread()
                    {
                        self.bridge.send(MessagingCommand::OpenThread {
                            channel: thread_channel,
                            thread_ts,
                        });
                    }
                    let team = self
                        .bridge
                        .team_id()
                        .or_else(|| self.fixtures.own_team_id())
                        .cloned();
                    crate::popout::resync_on_reconnect(self.workspace, team.as_ref(), cx);
                } else if offline
                    && !was_offline
                    && !self.fixtures.sample
                    && self.messages.read(cx).oldest_loaded(cx).is_none()
                {
                    // Floor-unknown channel showing empty while online: fall back to raw stored
                    // rows as soon as the connection drops offline.
                    let open_channel = self.channel.clone();
                    self.load_history(&open_channel, cx);
                }
                if became_connected {
                    self.dnd_connected(self.workspace, cx);
                }
                cx.notify();
            }
            Event::OfflineQueueChanged(count) => {
                self.ws.offline_queued = *count;
                cx.notify();
            }
            Event::OutboxUpdated(items) => {
                let prev_ids: HashSet<i64> = self.ws.outbox.iter().map(|i| i.id).collect();
                let new_in_open_channel = items.iter().any(|i| {
                    !prev_ids.contains(&i.id)
                        && i.channel_id == self.channel
                        && i.thread_ts.is_none()
                });
                let open_thread = self.thread.read(cx).open_thread();
                let new_in_open_thread = open_thread.as_ref().is_some_and(|(ch, ts)| {
                    items.iter().any(|i| {
                        !prev_ids.contains(&i.id)
                            && i.channel_id == *ch
                            && i.thread_ts.as_ref() == Some(ts)
                    })
                });
                self.ws.outbox = items.clone();
                self.thread
                    .update(cx, |panel, cx| panel.set_outbox(items.clone(), cx));
                // If an online send transiently failed and moved into the durable outbox, reload
                // the channel/thread from SQLite so the unsaved optimistic echo does not duplicate
                // the inline outbox card.
                if new_in_open_channel && !self.fixtures.sample {
                    let ch = self.channel.clone();
                    self.load_history(&ch, cx);
                }
                if new_in_open_thread
                    && !self.fixtures.sample
                    && let Some((ch, ts)) = open_thread
                {
                    self.load_thread(&ch, &ts, cx);
                }
                cx.notify();
            }
            Event::OfflineMutationFailed(failed) => {
                if !self.ws.failed_mutations.iter().any(|m| m.id == failed.id) {
                    self.ws.failed_mutations.push(failed.clone());
                    cx.notify();
                }
            }
            Event::SelfDndUpdated(_) | Event::SelfDndAnswered(_) | Event::SelfDndRead(_) => {
                self.dnd_event(self.workspace, event, cx);
            }
            Event::MessageScheduled {
                channel,
                scheduled_message_id,
                post_at,
            } => {
                self.on_message_scheduled(
                    self.workspace,
                    channel,
                    scheduled_message_id,
                    *post_at,
                    window,
                    cx,
                );
            }
            Event::ScheduledMessagesLoaded(Ok(list)) => {
                let workspace = self.workspace;
                let entries: Vec<Entry> = list
                    .iter()
                    .map(|m| Entry {
                        id: Some(m.id.clone()),
                        workspace,
                        channel: m.channel_id.clone(),
                        thread_ts: m.thread_ts.clone(),
                        label: self.label(&m.channel_id),
                        text: m.text.clone(),
                        at: m.post_at,
                    })
                    .collect();
                self.drafts.update(cx, |drafts, cx| {
                    drafts.set_remote_scheduled(workspace, entries, cx)
                });
                cx.notify();
            }
            Event::ScheduledMessagesLoaded(Err(error)) => {
                tracing::warn!(error = %error, "failed to load scheduled messages");
            }
            Event::Usergroups(groups) => {
                self.ws.usergroups = groups.clone();
                self.reload_live(window, cx);
            }
            Event::SelfUsergroups(ids) => {
                self.ws.self_usergroups = ids.iter().cloned().collect();
                self.reload_live(window, cx);
            }
            Event::SelfUsergroupChanged { usergroup, added } => {
                let changed = if *added {
                    self.ws.self_usergroups.insert(usergroup.clone())
                } else {
                    self.ws.self_usergroups.remove(usergroup)
                };
                if changed {
                    self.reload_live(window, cx);
                }
            }
            Event::HuddleBackgrounds(backgrounds) => {
                cx.set_global(crate::huddle_state::HuddleBackgrounds(
                    backgrounds.clone().into(),
                ));
            }
            Event::UsergroupCreated(group) => {
                self.announce_usergroup_created(&group.name, &group.handle, window, cx);
            }
            Event::AppCommands(commands) => {
                self.ws.app_commands = commands.clone();
                self.reload_live(window, cx);
            }
            Event::QuickSwitchResults { query, results } => {
                self.switcher.update(cx, |switcher, cx| {
                    switcher.set_remote_results(query, (**results).clone(), cx);
                });
            }
            Event::GifResults { query, gifs } => {
                self.emoji_picker.update(cx, |picker, cx| {
                    picker.set_gif_results(query, gifs.clone(), cx);
                });
                crate::popout::notify_gif_results(query.clone(), gifs.clone(), cx);
            }
            Event::SavedLoaded(Ok(items)) => {
                let ws = self.workspace;
                self.apply_saved_loaded(ws, items, cx);
            }
            Event::ActivitySettingFailed { pref, error } => {
                tracing::warn!(pref = %pref, error = %error, "activity setting update failed");
                self.activity
                    .update(cx, |feed, cx| feed.clear_pending_setting(pref, cx));
                notify(
                    "Could not update Activity setting",
                    error.clone(),
                    window,
                    cx,
                );
            }
            Event::RemoteMessagesPage {
                query,
                sort,
                page,
                result,
            } => {
                let mapped = result.as_ref().map(|p| (**p).clone()).map_err(Clone::clone);
                self.results.update(cx, |view, cx| {
                    view.set_remote_messages(query, *sort, *page, mapped, cx);
                });
            }
            Event::RemoteFilesPage {
                query,
                sort,
                page,
                result,
            } => {
                let mapped = result.as_ref().map(|p| (**p).clone()).map_err(Clone::clone);
                self.results.update(cx, |view, cx| {
                    view.set_remote_files(query, *sort, *page, mapped, cx);
                });
            }
            Event::Huddle(huddle_ev) => {
                self.on_huddle_core_event(self.workspace, huddle_ev, window, cx);
            }
            Event::UserProfileLoaded {
                user,
                pronouns,
                fields,
                locked_fields,
            } => {
                self.profile.update(cx, |profile, cx| {
                    profile.set_user_profile(
                        user.clone(),
                        pronouns.clone(),
                        fields.clone(),
                        locked_fields.clone(),
                        cx,
                    );
                });
            }
            Event::ModalOpened(view) => self.open_block_modal(view.clone(), window, cx),
            Event::ModalUpdated(view) => self.update_block_modal(view.clone(), window, cx),
            Event::ModalClosed(view_id) => self.close_block_modal(view_id, window, cx),
            Event::ModalSubmitResult { view_id, outcome } => {
                self.handle_modal_submit_result(view_id, outcome.clone(), window, cx);
            }
            Event::LegacyDialogOpened { dialog_id, dialog } => {
                self.open_legacy_dialog(dialog_id.clone(), (**dialog).clone(), window, cx);
            }
            Event::LegacyDialogSubmitResult { dialog_id, outcome } => {
                self.handle_legacy_dialog_submit_result(dialog_id, outcome.clone(), window, cx);
            }
            Event::CloudDrafts(cloud_drafts) => self.on_cloud_drafts_event(cloud_drafts, cx),
            Event::BlockSuggestions { key, options } => {
                if key.starts_with(super::dialogs::legacy_dialog::LEGACY_DIALOG_SUGGEST_PREFIX) {
                    self.handle_legacy_dialog_suggestions(key, options.clone(), cx);
                } else if key.starts_with("modal-") {
                    self.modal_stack.update(cx, |stack, cx| {
                        stack.set_suggestions(key, options.clone(), cx);
                    });
                } else if key.starts_with("home-") {
                    self.app_home_kit.update(cx, |kit, cx| {
                        kit.set_suggestions(key.clone(), options.clone());
                        cx.notify();
                    });
                } else if let Some(stripped) = key.strip_prefix("thread-") {
                    self.thread.update(cx, |panel, cx| {
                        panel.set_block_suggestions(stripped.to_owned(), options.clone(), cx);
                    });
                } else if let Some(stripped) = key.strip_prefix("unreads-") {
                    self.unreads.update(cx, |view, cx| {
                        view.set_block_suggestions(stripped.to_owned(), options.clone(), cx);
                    });
                } else if let Some(stripped) = key.strip_prefix("threads-") {
                    self.threads.update(cx, |view, cx| {
                        view.set_block_suggestions(stripped.to_owned(), options.clone(), cx);
                    });
                } else if let Some(stripped) = key.strip_prefix("search-") {
                    self.results.update(cx, |view, cx| {
                        view.set_block_suggestions(stripped.to_owned(), options.clone(), cx);
                    });
                } else if let Some(stripped) = key.strip_prefix("pins-") {
                    self.set_pins_block_suggestions(stripped.to_owned(), options.clone(), cx);
                } else {
                    self.messages.update(cx, |list, cx| {
                        list.set_block_suggestions(key.clone(), options.clone(), cx);
                    });
                }
            }
            Event::ChannelCanvasCreated { .. }
            | Event::CanvasLoaded { .. }
            | Event::CanvasMetaLoaded { .. }
            | Event::CanvasDeleted { .. }
            | Event::CanvasAccessUpdated { .. }
            | Event::CanvasCommentsLoaded { .. }
            | Event::CanvasCommentPosted { .. }
            | Event::CanvasCommentResolved { .. }
            | Event::CanvasCreated { .. } => self.on_canvas_event(event, window, cx),
            Event::ListLoaded { .. }
            | Event::ListMetaLoaded { .. }
            | Event::ListAccessUpdated { .. }
            | Event::ListCreated { .. }
            | Event::MessageAddedToList { .. }
            | Event::ListRecordComments { .. } => self.on_list_event(event, window, cx),
            Event::FilesLoaded { .. }
            | Event::FilePermissionRequested { .. }
            | Event::FilesExtrasLoaded { .. }
            | Event::FileRestored { .. }
            | Event::FileDeleted { .. } => self.on_files_event(event, window, cx),
            Event::FileTranscriptReady {
                file_id,
                text,
                cues,
            } => {
                let was_manual = crate::media::finish_transcription(file_id, cx);
                if !text.trim().is_empty() {
                    let updated = Arc::new(self.fixtures.with_file_transcript_cues(
                        file_id.clone(),
                        text.clone(),
                        cues.clone(),
                    ));
                    self.fixtures = updated.clone();
                    self.sync_all_views_fixtures(updated, cx);
                    if self.page == MainPage::Search {
                        self.results.update(cx, |view, cx| view.refresh_local(cx));
                    }
                    if was_manual {
                        notify(
                            "Transcript saved",
                            "Transcript saved \u{2014} video is now searchable in Messages",
                            window,
                            cx,
                        );
                    }
                } else if was_manual {
                    notify(
                        "No speech detected",
                        "No spoken audio was found in this media clip.",
                        window,
                        cx,
                    );
                }
                window.refresh();
                cx.notify();
            }
            Event::FileTranscriptFailed { file_id, error } => {
                crate::media::finish_transcription(file_id, cx);
                tracing::warn!(file_id = %file_id, error = %error, "file transcription failed");
                notify("Transcription failed", error.clone(), window, cx);
                window.refresh();
            }
            Event::AppHomeLoaded { .. } | Event::AppHomeUpdated(_) => {
                self.on_app_home_event(event, cx)
            }
            Event::BackfillProgress(progress) => {
                self.ws.backfill_progress = Some(progress.clone());
                let snap = progress.clone();
                self.preferences.update(cx, |prefs, cx| {
                    prefs.set_backfill_progress(Some(snap), cx);
                });
                // This window shows it only in the Archive & Storage dialog, and the always-on
                // backfill reports every page: redraw only while a dialog is up.
                if window.has_active_dialog(cx) {
                    window.refresh();
                }
            }
            Event::WorkflowTripped {
                is_slow_workflow,
                contains_ai_steps,
                ..
            } => {
                let detail = match (*is_slow_workflow, *contains_ai_steps) {
                    (true, true) => "Workflow started (AI steps running — this may take a moment).",
                    (true, false) => {
                        "Workflow started — this workflow may take a moment to finish."
                    }
                    (false, true) => "Workflow with AI steps started.",
                    (false, false) => "Workflow trigger dispatched.",
                };
                notify("Workflow started", detail, window, cx);
            }
            Event::WorkflowTriggerInfoLoaded { trigger_id, info } => {
                if let Some(view) = self
                    .workflow_details
                    .as_ref()
                    .and_then(gpui_kit::gpui::WeakEntity::upgrade)
                {
                    let mapped = info.as_ref().map(|b| (**b).clone()).map_err(Clone::clone);
                    view.update(cx, |v, cx| v.apply_loaded(trigger_id, mapped, cx));
                } else {
                    self.workflow_details = None;
                }
            }
            Event::CallInfoLoaded { call_id, call } => match call {
                Ok(info) => {
                    let call_info = (**info).clone();
                    self.messages.update(cx, |list, cx| {
                        list.set_call_info(call_id.clone(), call_info.clone(), cx);
                    });
                    self.thread.update(cx, |panel, cx| {
                        panel.set_call_info(call_id.clone(), call_info.clone(), cx);
                    });
                    self.unreads.update(cx, |view, cx| {
                        view.set_call_info(call_id.clone(), call_info.clone(), cx);
                    });
                    self.threads.update(cx, |view, cx| {
                        view.set_call_info(call_id.clone(), call_info.clone(), cx);
                    });
                    self.results.update(cx, |view, cx| {
                        view.set_call_info(call_id.clone(), call_info.clone(), cx);
                    });
                    self.set_pins_call_info(call_id.clone(), call_info.clone(), cx);
                    self.app_home_kit.update(cx, |kit, cx| {
                        kit.set_call_info(call_id.clone(), call_info.clone());
                        cx.notify();
                    });
                    crate::popout::notify_call_info_loaded(call_id.clone(), call_info, cx);
                }
                Err(err) => {
                    notify("Call update failed", err.clone(), window, cx);
                }
            },
            _ => {}
        }
    }

    /// Repaint the currently mounted views that draw people (presence dots, bot badges) after
    /// `ws.presence` or `ws.bots` changed in place; unmounted tabs re-render fresh on switch and
    /// every other cached pane stays untouched.
    fn notify_people_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |_, cx| cx.notify());
        if self.transcript_visible(cx) {
            self.messages.update(cx, |_, cx| cx.notify());
        }
        if self.thread_visible() {
            self.thread.update(cx, |_, cx| cx.notify());
        }
        if matches!(self.right_pane, RightPane::Profile { .. }) {
            self.profile.update(cx, |_, cx| cx.notify());
        }
        if window.has_active_dialog(cx) {
            self.details.update(cx, |_, cx| cx.notify());
        }
        match self.page {
            MainPage::Threads => self.threads.update(cx, |_, cx| cx.notify()),
            MainPage::Unreads => self.unreads.update(cx, |_, cx| cx.notify()),
            MainPage::Activity => self.activity.update(cx, |_, cx| cx.notify()),
            MainPage::Directory => self.directory.update(cx, |_, cx| cx.notify()),
            MainPage::Tools => self.tools_page.update(cx, |_, cx| cx.notify()),
            MainPage::Huddles => self.huddles.update(cx, |_, cx| cx.notify()),
            MainPage::Search => self.results.update(cx, |_, cx| cx.notify()),
            MainPage::Channel
            | MainPage::CatchUp
            | MainPage::Drafts
            | MainPage::Later
            | MainPage::Compose
            | MainPage::Files => {}
        }
        let team = self
            .bridge
            .team_id()
            .or_else(|| self.fixtures.own_team_id())
            .cloned();
        crate::popout::notify_workspace_popouts(self.workspace, team.as_ref(), cx);
    }

    fn on_counts_event(
        &mut self,
        counts: &slackless_core::api::ClientCounts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let threads = &counts.threads;
        let (has_unreads, mentions) = (threads.has_unreads, threads.mention_count);
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_thread_counts(has_unreads, mentions, cx)
        });
        let newly_unread = self.ws.fold_counts(counts);
        if !newly_unread.is_empty() {
            self.sidebar.update(cx, |sidebar, cx| {
                for id in &newly_unread {
                    sidebar.mark_unread(id, cx);
                }
            });
        }
        // Fast path: when every conversation in `counts` is already known in the sidebar,
        // update counts + `last_read` in-place without re-reading the whole SQLite store.
        let all_known = !self.fixtures.sample
            && !self.fixtures.channels.is_empty()
            && self
                .ws
                .counts
                .keys()
                .all(|id| self.fixtures.is_sidebar_conversation(id));
        if all_known {
            self.sync_counts_to_views(cx);
            self.keep_or_pick_conversation(cx);
        } else {
            self.reload_live(window, cx);
        }
        // Cold launch can open a DM before `client.counts` arrives: once counts report it
        // unread, mark the visible open conversation read right away.
        if self
            .ws
            .counts
            .get(&self.channel)
            .is_some_and(ConversationCounts::is_unread)
        {
            self.maybe_mark_open_read(cx);
        }
    }

    fn on_store_changed_event(&mut self, channel: &ChannelId, cx: &mut Context<Self>) {
        if *channel == self.channel {
            self.load_history(channel, cx);
            if self.messages.read(cx).detached_source(channel)
                == Some(crate::messages::DetachedSource::Local)
            {
                self.refresh_detached_window(channel, cx);
            }
            // The channel's people are the history's recent authors: stale now.
            self.channel_people = None;
            self.load_join_people(cx);
        }
        self.refresh_dm_latest(channel, cx);
        // The open Unreads view follows a message landing in any channel.
        if self.page == MainPage::Unreads {
            self.refresh_unreads(cx);
        }
        // The open thread: a fetched replies page landed, or a live reply arrived.
        if self.thread_visible() {
            let open = self.thread.read(cx).open_thread();
            if let Some((thread_channel, thread_ts)) = open
                && thread_channel == *channel
            {
                self.load_thread(&thread_channel, &thread_ts, cx);
            }
        }
        // Any visible card (collapsed or expanded) in the Threads view refreshes when its
        // channel store changes (new replies, edits, reactions, or deletions).
        if self.page == MainPage::Threads {
            let cards = self.threads.read(cx).cards_in(channel);
            for thread_ts in cards {
                if let Some(read) = self.bridge.thread(channel.clone(), thread_ts.clone()) {
                    let epoch = self.workspace_epoch;
                    let (ch, ts) = (channel.clone(), thread_ts);
                    cx.spawn(async move |this, cx| {
                        let msgs = cx.background_executor().spawn(read).await;
                        let _ = this.update(cx, |app, cx| {
                            if app.workspace_epoch != epoch {
                                return;
                            }
                            app.resolve_named_users(&msgs);
                            let mut root = None;
                            let mut replies = Vec::new();
                            for m in msgs {
                                if m.ts == ts {
                                    root = Some(m);
                                } else {
                                    replies.push(m);
                                }
                            }
                            app.threads.update(cx, |view, cx| {
                                view.update_card_from_store(&ch, &ts, root, replies, cx);
                            });
                        });
                    })
                    .detach();
                }
            }
        }
    }

    /// Reload currently visible message surfaces from local SQLite (without issuing network
    /// fetches) so optimistic edits, deletions, reactions, pins, or permanently failed sends
    /// roll back immediately to the authoritative store state.
    pub(in crate::app) fn reload_visible_messages_from_store(&mut self, cx: &mut Context<Self>) {
        let ch = self.channel.clone();
        self.load_history(&ch, cx);
        if self.messages.read(cx).detached_source(&ch)
            == Some(crate::messages::DetachedSource::Local)
        {
            self.refresh_detached_window(&ch, cx);
        }
        if self.thread_visible()
            && let Some((thread_channel, thread_ts)) = self.thread.read(cx).open_thread()
        {
            self.load_thread(&thread_channel, &thread_ts, cx);
        }
        if self.page == MainPage::Unreads {
            self.refresh_unreads(cx);
        }
        if self.page == MainPage::Threads {
            let cards = self.threads.read(cx).all_message_cards();
            for (channel, thread_ts) in cards {
                if let Some(read) = self.bridge.thread(channel.clone(), thread_ts.clone()) {
                    let epoch = self.workspace_epoch;
                    cx.spawn(async move |this, cx| {
                        let msgs = cx.background_executor().spawn(read).await;
                        let _ = this.update(cx, |app, cx| {
                            if app.workspace_epoch != epoch {
                                return;
                            }
                            app.resolve_named_users(&msgs);
                            let mut root = None;
                            let mut replies = Vec::new();
                            for m in msgs {
                                if m.ts == thread_ts {
                                    root = Some(m);
                                } else {
                                    replies.push(m);
                                }
                            }
                            app.threads.update(cx, |view, cx| {
                                view.update_card_from_store(
                                    &channel, &thread_ts, root, replies, cx,
                                );
                            });
                        });
                    })
                    .detach();
                }
            }
        }
    }

    fn on_conversation_info_event(
        &mut self,
        channel: &ChannelId,
        num_members: Option<u32>,
        num_apps: Option<u32>,
        members: &[UserId],
        cx: &mut Context<Self>,
    ) {
        if let Some(count) = num_members {
            self.ws.member_counts.insert(channel.clone(), count);
        }
        if let Some(apps) = num_apps {
            self.ws.app_counts.insert(channel.clone(), apps);
        }
        if (num_members.is_some() || num_apps.is_some())
            && let Some(write) = self.bridge.remember(
                &CHANNEL_COUNTS_CACHE,
                &(self.ws.member_counts.clone(), self.ws.app_counts.clone()),
            )
        {
            cx.background_executor().spawn(write).detach();
        }
        if !members.is_empty() {
            self.ws
                .members_cache
                .insert(channel.clone(), members.to_vec());
        }
        // A late answer for a channel left since is moot: the open one's follows.
        if *channel == self.channel {
            if !members.is_empty() {
                self.open_members = Some((channel.clone(), members.to_vec()));
                // Members `users.list` leaves out - another organization's people
                // (a connect channel's, or guests invited to this one) - resolve on
                // demand, the same way unknown DM peers do; the members an ordinary
                // channel lists all sit in the directory, so nothing is asked.
                self.resolve_users(members.iter().cloned());
            }
            self.sync_connect_orgs(cx);
            // An empty list (the fetch failed) turns the dialog's Members tab from
            // loading to its inline error.
            self.details.update(cx, |details, cx| {
                details.set_conversation_info(channel, members.to_vec(), cx)
            });
        }
        cx.notify();
    }

    fn on_cloud_drafts_event(
        &mut self,
        cloud_drafts: &[slackless_core::api::CloudDraft],
        cx: &mut Context<Self>,
    ) {
        let mut added = false;
        for draft in cloud_drafts {
            if let Some(root) = draft
                .thread_ts
                .as_ref()
                .filter(|ts| !ts.as_str().is_empty())
            {
                let channel = draft.channel.clone();
                let root = root.clone();
                let text = draft.text.clone();
                self.thread.update(cx, |panel, cx| {
                    panel.merge_cloud_draft(channel, root, text, cx);
                });
                continue;
            }
            let has_local = self
                .drafts
                .read(cx)
                .draft(self.workspace, &draft.channel)
                .is_some();
            if !has_local {
                if draft.channel == self.channel {
                    let current = self.composer.read(cx).text();
                    if !current.is_empty() {
                        // Do not clobber text the user is actively typing in the open composer.
                        continue;
                    }
                    self.composer
                        .update(cx, |composer, cx| composer.load_draft(&draft.text, cx));
                }
                let entry = Entry {
                    id: Some(draft.id.clone()),
                    workspace: self.workspace,
                    channel: draft.channel.clone(),
                    thread_ts: None,
                    label: self.label(&draft.channel),
                    text: draft.text.clone(),
                    at: draft.updated_secs.unwrap_or_else(now_secs),
                };
                self.drafts
                    .update(cx, |drafts, cx| drafts.set_draft(entry, cx));
                added = true;
            }
        }
        if added {
            let count = self.drafts.read(cx).draft_count_for(self.workspace);
            self.sidebar
                .update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
            self.persist_drafts(cx);
        }
    }

    fn on_canvas_event(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::ChannelCanvasCreated { channel, canvas_id } if *channel == self.channel => {
                if !canvas_id.is_empty() {
                    self.open_live_canvas(canvas_id.clone(), cx);
                }
                notify("Canvas created", "Channel canvas is ready.", window, cx);
            }
            Event::CanvasLoaded {
                file_id,
                title,
                html,
            } => {
                let was_loaded = self.ws.canvases.get(file_id).is_some_and(Result::is_ok);
                let parsed = match html {
                    Ok(raw) => Ok(crate::canvas::CanvasDoc::from_html_with_emoji(
                        title.clone(),
                        raw,
                        &|code| {
                            crate::emoji::resolve(code, &self.fixtures)
                                .glyph()
                                .map(str::to_owned)
                        },
                    )),
                    Err(err) => Err(slackless_core::api::format_canvas_error(err)),
                };
                if was_loaded && parsed.is_ok() {
                    self.ws
                        .canvas_updated_notes
                        .insert(file_id.clone(), format!("Canvas updated: “{title}”"));
                }
                self.ws.canvases.insert(file_id.clone(), parsed);
                cx.notify();
            }
            Event::CanvasMetaLoaded { file_id, meta } => {
                self.ws.canvas_metas.insert(file_id.clone(), meta.clone());
                cx.notify();
            }
            Event::CanvasDeleted { canvas_id, result } => match result {
                Ok(()) => {
                    self.ws.canvases.remove(canvas_id);
                    self.ws.canvas_metas.remove(canvas_id);
                    self.ws.canvas_comments.remove(canvas_id);
                    self.ws.canvas_status.remove(canvas_id);
                    self.ws.canvas_updated_notes.remove(canvas_id);
                    if self.ws.active_canvas.as_deref() == Some(canvas_id.as_str()) {
                        self.ws.active_canvas = None;
                        self.tab = ConversationTab::Messages;
                    }
                    notify("Canvas deleted", "Canvas permanently deleted.", window, cx);
                    cx.notify();
                }
                Err(err) => {
                    let msg = slackless_core::api::format_canvas_error(err);
                    self.ws
                        .canvas_status
                        .insert(canvas_id.clone(), (true, msg.clone()));
                    notify("Could not delete canvas", msg, window, cx);
                    cx.notify();
                }
            },
            Event::CanvasAccessUpdated {
                canvas_id,
                summary,
                result,
            } => match result {
                Ok(()) => {
                    self.ws
                        .canvas_status
                        .insert(canvas_id.clone(), (false, summary.clone()));
                    self.bridge.send(CollabCommand::LoadCanvas {
                        file_id: canvas_id.clone(),
                    });
                    notify("Canvas access updated", summary.clone(), window, cx);
                    cx.notify();
                }
                Err(err) => {
                    let msg = slackless_core::api::format_canvas_error(err);
                    self.ws
                        .canvas_status
                        .insert(canvas_id.clone(), (true, msg.clone()));
                    notify("Access update failed", msg, window, cx);
                    cx.notify();
                }
            },
            Event::CanvasCommentsLoaded { canvas_id, result } => match result {
                Ok(threads) => {
                    self.ws
                        .canvas_comments
                        .insert(canvas_id.clone(), threads.clone());
                    cx.notify();
                }
                Err(err) => {
                    let msg = slackless_core::api::format_canvas_error(err);
                    self.ws.canvas_status.insert(canvas_id.clone(), (true, msg));
                    cx.notify();
                }
            },
            Event::CanvasCommentPosted { canvas_id, result } => match result {
                Ok(()) => {
                    self.bridge.send(CollabCommand::LoadCanvasComments {
                        canvas_id: canvas_id.clone(),
                    });
                    cx.notify();
                }
                Err(err) => {
                    let msg = slackless_core::api::format_canvas_error(err);
                    self.ws
                        .canvas_status
                        .insert(canvas_id.clone(), (true, msg.clone()));
                    notify("Comment failed", msg, window, cx);
                    cx.notify();
                }
            },
            Event::CanvasCommentResolved {
                canvas_id,
                thread_ts,
                resolved,
                result,
            } => match result {
                Ok(()) => {
                    if let Some(threads) = self.ws.canvas_comments.get_mut(canvas_id) {
                        if thread_ts.as_str().is_empty() {
                            for t in threads.iter_mut() {
                                t.resolved = *resolved;
                            }
                        } else if let Some(t) = threads.iter_mut().find(|t| t.root_ts == *thread_ts)
                        {
                            t.resolved = *resolved;
                        }
                    }
                    self.bridge.send(CollabCommand::LoadCanvasComments {
                        canvas_id: canvas_id.clone(),
                    });
                    cx.notify();
                }
                Err(err) => {
                    let msg = slackless_core::api::format_canvas_error(err);
                    self.ws
                        .canvas_status
                        .insert(canvas_id.clone(), (true, msg.clone()));
                    notify("Could not update comment thread", msg, window, cx);
                    cx.notify();
                }
            },
            Event::CanvasCreated { file_id, title, .. } => {
                if !file_id.is_empty() {
                    self.open_live_canvas(file_id.clone(), cx);
                }
                notify("Canvas created", title.clone(), window, cx);
            }
            _ => {}
        }
    }

    fn on_list_event(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::ListLoaded { file_id, list } => {
                let value = match list {
                    Ok(data) => {
                        crate::lists::reconcile_list_loaded(file_id, data, cx);
                        Ok((**data).clone())
                    }
                    Err(err) => Err(err.clone()),
                };
                self.ws.lists.insert(file_id.clone(), value);
                cx.notify();
            }
            Event::ListMetaLoaded { file_id, meta } => {
                crate::lists::set_list_meta(file_id, (**meta).clone(), cx);
                window.refresh();
                cx.notify();
            }
            Event::ListAccessUpdated {
                list_id,
                summary,
                result,
            } => {
                match result {
                    Ok(()) => {
                        crate::lists::set_list_status(list_id, false, summary.clone(), cx);
                        notify("List sharing updated", summary.clone(), window, cx);
                        self.bridge.send(CollabCommand::LoadList {
                            file_id: list_id.clone(),
                        });
                    }
                    Err(err) => {
                        let friendly = slackless_core::api::format_list_error(err);
                        crate::lists::set_list_status(list_id, true, friendly.clone(), cx);
                        notify("Could not update list sharing", friendly, window, cx);
                    }
                }
                window.refresh();
                cx.notify();
            }
            Event::ListCreated { file_id, name } => {
                if !file_id.is_empty() {
                    self.open_live_list(file_id.clone(), cx);
                }
                notify("List created", name.clone(), window, cx);
            }
            Event::MessageAddedToList { list_id, .. } => {
                self.bridge.send(CollabCommand::LoadList {
                    file_id: list_id.clone(),
                });
                notify(
                    "Added to list",
                    "Message added as a new list item.",
                    window,
                    cx,
                );
            }
            Event::ListRecordComments {
                list_id,
                record_id,
                messages,
            } => {
                let items: Vec<(String, String)> = messages
                    .iter()
                    .map(|m| {
                        let author = m
                            .user
                            .as_ref()
                            .and_then(|u| self.fixtures.user(u))
                            .map(|u| u.display_name().to_owned())
                            .or_else(|| m.username.clone())
                            .unwrap_or_else(|| "Teammate".to_owned());
                        (author, m.text.clone())
                    })
                    .collect();
                crate::lists::set_record_comments(list_id, record_id, items, cx);
                crate::lists::set_record_comment_target(
                    list_id,
                    record_id,
                    crate::lists::derive_record_comment_target(list_id, messages),
                    cx,
                );
                if !messages.is_empty() {
                    let (list_title, item_title) = self
                        .ws
                        .lists
                        .get(list_id)
                        .and_then(|res| res.as_ref().ok())
                        .map(|data| {
                            let list_title = if data.title.is_empty() {
                                "List".to_owned()
                            } else {
                                data.title.clone()
                            };
                            let item_title =
                                data.rows
                                    .iter()
                                    .find(|row| row.id == *record_id)
                                    .and_then(|row| {
                                        let primary = data
                                            .columns
                                            .iter()
                                            .find(|c| c.is_primary)
                                            .or_else(|| data.columns.first())?;
                                        match slackless_core::domain::lists::row_cell(row, primary)
                                        {
                                            Some(
                                                slackless_core::api::SlackListCellValue::Text(s),
                                            ) if !s.trim().is_empty() => Some(s.clone()),
                                            _ => None,
                                        }
                                    })
                                    .unwrap_or_else(|| format!("Item {record_id}"));
                            (list_title, item_title)
                        })
                        .unwrap_or_else(|| ("List".to_owned(), format!("Item {record_id}")));
                    let meta = crate::threads_cards::ListItemThreadMeta {
                        list_id: list_id.clone(),
                        list_title,
                        record_id: record_id.clone(),
                        item_title,
                    };
                    self.threads.update(cx, |view, cx| {
                        view.upsert_list_item_thread(meta, messages.clone(), cx);
                    });
                }
                window.refresh();
                cx.notify();
            }
            _ => {}
        }
    }

    fn on_files_event(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::FilesLoaded { filter, files } => {
                if let Ok(files) = files {
                    self.resolve_users(files.iter().filter_map(|file| file.user.clone()));
                }
                match &filter.channel {
                    Some(channel) => {
                        self.ws.files.insert(channel.clone(), files.clone());
                    }
                    // A workspace-wide list answers the Files view.
                    None => self
                        .files_page
                        .update(cx, |page, cx| page.land(filter, files, cx)),
                }
                cx.notify();
            }
            Event::FilePermissionRequested { .. } => {
                notify("Access requested", "Edit access request sent.", window, cx);
            }
            Event::FilesExtrasLoaded {
                favorites,
                collections,
                deleted,
            } => {
                self.files_page.update(cx, |page, cx| {
                    page.set_extras(favorites.clone(), collections.clone(), deleted.clone(), cx);
                });
            }
            Event::FileRestored { file_id } => {
                self.files_page
                    .update(cx, |page, cx| page.mark_restored(file_id, cx));
                notify("Restored", "Restored item from trash.", window, cx);
                cx.notify();
            }
            Event::FileDeleted { file_id } => {
                let ws = self.workspace;
                self.later.update(cx, |later, cx| {
                    later.remove_saved_file(ws, file_id, cx);
                });
                self.files_page
                    .update(cx, |page, cx| page.remove_file(file_id, cx));
                for list in self.ws.files.values_mut().flatten() {
                    list.retain(|f| f.id.as_str() != file_id);
                }
                notify("File deleted", "Removed file from Slack.", window, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    fn on_app_home_event(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::AppHomeLoaded { channel, home } => {
                let value = match home {
                    Ok(data) => Ok((**data).clone()),
                    Err(err) => Err(err.clone()),
                };
                self.ws.app_homes.insert(channel.clone(), value);
                cx.notify();
            }
            Event::AppHomeUpdated(view) => {
                let app_id = view.get("app_id").and_then(|v| v.as_str());
                let mut updated = false;
                if let Some(target_app) = app_id {
                    for entry in self.ws.app_homes.values_mut().flatten() {
                        if entry
                            .home_view
                            .as_ref()
                            .and_then(|v| v.get("app_id"))
                            .and_then(|v| v.as_str())
                            == Some(target_app)
                        {
                            entry.home_tab_enabled = true;
                            entry.home_view = Some(view.clone());
                            updated = true;
                        }
                    }
                }
                let open_app_conflict = self
                    .ws
                    .app_homes
                    .get(&self.channel)
                    .and_then(|res| res.as_ref().ok())
                    .and_then(|entry| entry.home_view.as_ref())
                    .and_then(|v| v.get("app_id"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|existing| app_id.is_some_and(|incoming| existing != incoming));
                if !updated && self.tab == ConversationTab::Home && !open_app_conflict {
                    self.ws.app_homes.insert(
                        self.channel.clone(),
                        Ok(slackless_core::api::AppHomeResponse {
                            home_tab_enabled: true,
                            messages_tab_enabled: true,
                            home_view: Some(view.clone()),
                        }),
                    );
                }
                cx.notify();
            }
            _ => {}
        }
    }
}

impl App {
    /// The conversation the core just opened, offered to the New message waiting on
    /// [`ChannelCommand::OpenDm`] for `users`: the text goes through the send pipeline only when
    /// the stored conversation is the DM with exactly those people, and keeps waiting otherwise
    /// (something else opened meanwhile). The core stores the conversation before announcing
    /// it; the snapshot reload lands later.
    fn deliver_pending_dm(
        &mut self,
        users: Vec<UserId>,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((store, team)) = self
            .bridge
            .read_store_clone()
            .zip(self.bridge.team_id().cloned())
        else {
            return;
        };
        let fixtures = self.fixtures.clone();
        let epoch = self.workspace_epoch;
        cx.spawn_in(window, async move |this, cx| {
            let opened_channel = channel.clone();
            let opened = cx
                .background_executor()
                .spawn(async move {
                    let store = store.lock().ok()?;
                    store.conversation(&team, &opened_channel).ok().flatten()
                })
                .await;
            if !opened.is_some_and(|conv| is_dm_with(&fixtures, &conv, &users)) {
                return;
            }
            let _ = this.update_in(cx, |app, window, cx| {
                if app.workspace_epoch != epoch {
                    return;
                }
                // Once, even when the same DM is announced twice.
                if let Some(pending) = app.pending_dm.take_if(|waiting| waiting.users == users) {
                    if !pending.files.is_empty() {
                        app.upload_files(channel, None, pending.content, pending.files, window, cx);
                    } else if let Some(content) = pending.content {
                        app.submit(
                            messaging::OutgoingMessage {
                                workspace: app.workspace,
                                channel,
                                thread_ts: None,
                                broadcast: false,
                                content,
                                files: None,
                                origin: messaging::OutgoingOrigin::External,
                            },
                            window,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }
}

/// Whether `conversation` is the DM or group DM with exactly `users`, by the snapshot's notion of
/// a DM's peers (an IM's other party, an MPIM's members but the signed-in user).
fn is_dm_with(fixtures: &Fixtures, conversation: &Conversation, users: &[UserId]) -> bool {
    let peers = fixtures.peers(conversation);
    peers.len() == users.len()
        && users.iter().all(|user| peers.contains(&user))
        && peers.iter().all(|peer| users.contains(peer))
}

/// Whether `error` is a permanent message-mutation failure whose optimistic UI state (edits,
/// deletes, reactions, pins, or optimistic sends) must roll back from SQLite.
pub(super) fn is_message_mutation_error(error: &str) -> bool {
    error.starts_with("chat.update:")
        || error.starts_with("chat.delete:")
        || error.starts_with("reactions.add:")
        || error.starts_with("reactions.remove:")
        || error.starts_with("pins.add:")
        || error.starts_with("pins.remove:")
        || error.starts_with("chat.postMessage:")
}

/// Maps user-triggered mutation error prefixes to a toast title so failures surface in the UI,
/// while keeping background hydration/sync/presence/websocket errors log-only.
pub(crate) fn user_facing_error_title(error: &str) -> Option<&'static str> {
    const PREFIXES: &[(&str, &str)] = &[
        ("chat.scheduleMessage:", "Could not schedule message"),
        (
            "chat.deleteScheduledMessage:",
            "Could not cancel scheduled message",
        ),
        ("chat.postMessage:", "Could not send message"),
        ("chat.command:", "Slash command failed"),
        ("chat.update:", "Could not edit message"),
        ("chat.delete:", "Could not delete message"),
        ("reactions.add:", "Could not add reaction"),
        ("reactions.remove:", "Could not remove reaction"),
        ("files.upload:", "Could not upload file"),
        ("files.delete:", "Could not delete file"),
        ("files.undelete:", "Could not restore file"),
        ("files.requestPermission:", "Could not request file access"),
        ("files.collections.create:", "Could not create collection"),
        ("files.collections.delete:", "Could not delete collection"),
        ("canvases.create:", "Could not create canvas"),
        ("conversations.canvases.create:", "Could not create canvas"),
        ("canvases.edit:", "Could not save canvas"),
        ("canvases.delete:", "Could not delete canvas"),
        ("canvases.access.set:", "Could not share canvas"),
        ("canvases.access.delete:", "Could not update canvas access"),
        ("canvas.comment.post:", "Could not post comment"),
        ("quip.thread.", "Could not update comment thread"),
        ("lists.create:", "Could not create list"),
        ("lists.records.create:", "Could not create list item"),
        ("lists.records.delete:", "Could not delete list item"),
        ("lists.records.archive:", "Could not archive list item"),
        ("lists.cells.update:", "Could not update list cell"),
        ("lists.addToList:", "Could not add to list"),
        ("slackLists.access.set:", "Could not share list"),
        ("slackLists.access.delete:", "Could not update list access"),
        ("pins.add:", "Could not pin message"),
        ("pins.remove:", "Could not unpin message"),
        ("bookmarks.add:", "Could not add bookmark"),
        ("bookmarks.remove:", "Could not remove bookmark"),
        ("saved.add", "Could not save for later"),
        ("saved.update:", "Could not update saved item"),
        ("saved.delete:", "Could not remove saved item"),
        ("saved.clearCompleted:", "Could not clear completed items"),
        ("activity.archive:", "Could not clear activity items"),
        ("conversations.create:", "Could not create channel"),
        ("conversations.open:", "Could not open conversation"),
        ("conversations.join:", "Could not join channel"),
        ("conversations.leave:", "Could not leave channel"),
        ("conversations.rename:", "Could not rename channel"),
        ("conversations.archive:", "Could not archive channel"),
        ("conversations.unarchive:", "Could not unarchive channel"),
        (
            "conversations.convertToPrivate:",
            "Could not make channel private",
        ),
        ("admin.conversations.delete:", "Could not delete channel"),
        ("conversations.invite:", "Could not invite member"),
        (
            "conversations.inviteShared:",
            "Could not send Slack Connect invitation",
        ),
        (
            "conversations.acceptSharedInvite:",
            "Could not accept Slack Connect invitation",
        ),
        (
            "conversations.revokeSharedInvite:",
            "Could not revoke Slack Connect invitation",
        ),
        ("conversations.setTopic:", "Could not update topic"),
        ("conversations.setPurpose:", "Could not update description"),
        ("conversations.addTab:", "Could not add tab"),
        ("conversations.removeTab:", "Could not remove tab"),
        ("conversations.moveTab:", "Could not reorder tab"),
        ("users.channelSections.create:", "Could not create section"),
        ("users.channelSections.set:", "Could not update section"),
        ("users.channelSections.delete:", "Could not delete section"),
        (
            "users.channelSections.channels.bulkUpdate:",
            "Could not move channel",
        ),
        ("users.profile.set:", "Could not update profile"),
        ("users.setPhoto:", "Could not update profile photo"),
        (
            "users.prefs.setNotifications",
            "Could not update notification settings",
        ),
        ("users.prefs.set:", "Could not update preference"),
        ("presence.set:", "Could not update presence"),
        ("auth.revoke:", "Could not sign out"),
        ("usergroups.create:", "Could not create user group"),
        ("usergroups.update:", "Could not update user group"),
        ("usergroups.disable:", "Could not disable user group"),
        ("usergroups.enable:", "Could not enable user group"),
        (
            "usergroups.users.update:",
            "Could not update user group members",
        ),
        ("dnd.setSnooze:", "Could not pause notifications"),
        ("dnd.endSnooze:", "Could not resume notifications"),
        ("workflows.triggers.trip:", "Could not run workflow"),
        ("views.submit:", "Could not submit form"),
        ("dialog.submit:", "Could not submit form"),
        ("blocks.actions:", "Action failed"),
        ("chat.attachmentAction:", "Action failed"),
        ("rooms.join:", "Could not join huddle"),
        ("rooms.notifyMember:", "Could not invite to huddle"),
        ("rooms.getLink:", "Could not get huddle link"),
        (
            "rooms.inviteResponse:",
            "Could not respond to huddle invite",
        ),
        ("screenhero.rooms.rename:", "Could not rename huddle"),
        ("huddles.update:", "Could not update huddle"),
        ("stars.add:", "Could not star conversation"),
        ("stars.remove:", "Could not unstar conversation"),
    ];
    if error.starts_with("chat.postMessage:")
        && (error.contains("at_channel_restricted")
            || error.contains("restricted_action")
            || error.contains("too_many_mentions"))
    {
        return Some("Channel mention restricted");
    }
    PREFIXES
        .iter()
        .find_map(|(prefix, title)| error.starts_with(prefix).then_some(*title))
}

#[cfg(test)]
mod tests {
    use super::user_facing_error_title;

    #[test]
    fn user_facing_error_title_surfaces_mutations_and_hides_background_noise() {
        assert_eq!(
            user_facing_error_title("chat.scheduleMessage: slack api error: invalid_arguments"),
            Some("Could not schedule message")
        );
        assert_eq!(
            user_facing_error_title("chat.postMessage: network error"),
            Some("Could not send message")
        );
        assert_eq!(
            user_facing_error_title("canvases.access.set: slack api error: not_allowed"),
            Some("Could not share canvas")
        );
        assert_eq!(
            user_facing_error_title("rooms.join: slack api error: cannot_huddle_here"),
            Some("Could not join huddle")
        );
        assert_eq!(
            user_facing_error_title("conversations.open: slack api error: user_not_found"),
            Some("Could not open conversation")
        );
        for code in [
            "at_channel_restricted",
            "restricted_action",
            "too_many_mentions",
        ] {
            assert_eq!(
                user_facing_error_title(&format!("chat.postMessage: slack api error: {code}")),
                Some("Channel mention restricted"),
                "code={code}"
            );
        }
        // Background sync/hydration/presence noise must stay log-only.
        for bg in [
            "websocket: connection reset",
            "bots.info: slack api error: bot_not_found",
            "users.info: timeout",
            "typing: socket closed",
            "presence_sub: timeout",
            "backfill C1: timeout",
            "client.counts: timeout",
        ] {
            assert_eq!(
                user_facing_error_title(bg),
                None,
                "unexpected toast for {bg}"
            );
        }
    }

    /// Structural regression guard: every `self.spawn("<ctx>", ...)` in
    /// `slackless-core/src/client/commands/*.rs` must either be mapped to a user-facing toast in
    /// `user_facing_error_title` OR explicitly allowlisted below as a background/read operation.
    /// Prevents new user mutations from silently swallowing errors as log-only.
    #[test]
    fn every_core_command_spawn_context_is_classified_for_error_toasts() {
        const READ_OR_BACKGROUND: &[&str] = &[
            "activity.mark",
            "admin.roles.entity.listAssignments",
            "apps.home.open",
            "blocks.suggestions",
            "bookmarks.list",
            "bots.info",
            "calls.info",
            "canvas.comments.list",
            "chat.attachmentSuggestion",
            "chat.scheduledMessages.list",
            "conversations.history",
            "conversations.info(app_home)",
            "conversations.listConnectInvites",
            "conversations.listPrefs",
            "conversations.mark",
            "conversations.replies",
            "dialog.notifyCancel",
            "dialog.selectSuggestion",
            "drafts.list",
            "drafts.sync",
            "edgeapi.search",
            "files.extras",
            "files.favorites",
            "files.info(canvas)",
            "files.list",
            "huddles.listBackgrounds",
            "lists.getThreadsForRecord",
            "lists.records.list",
            "media.transcribe",
            "pins.list",
            "search.modules.files",
            "search.modules.messages",
            "subscriptions.thread.getView",
            "subscriptions.thread.mark",
            "usergroups.users.list",
            "users.markAllRead",
            "users.profile.get",
            "views.close",
            "workflows.triggers.info",
        ];

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/slackless-core/src/client/commands");
        let mut unclassified = Vec::new();
        let mut count = 0usize;
        for entry in std::fs::read_dir(&dir).expect("read commands dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("read command source");
            let mut rest = src.as_str();
            while let Some(idx) = rest.find("self.spawn(\"") {
                rest = &rest[idx + "self.spawn(\"".len()..];
                let Some(end) = rest.find('"') else {
                    break;
                };
                let ctx = &rest[..end];
                rest = &rest[end + 1..];
                count += 1;
                let probe = format!("{ctx}: slack api error");
                let has_toast = user_facing_error_title(&probe).is_some();
                let is_bg = READ_OR_BACKGROUND.contains(&ctx);
                if !has_toast && !is_bg {
                    unclassified.push(format!("{} ({})", ctx, path.display()));
                }
                assert!(
                    !(has_toast && is_bg),
                    "context {ctx} is both toasted and listed in READ_OR_BACKGROUND"
                );
            }
        }
        assert!(
            count >= 40,
            "expected >= 40 command spawn contexts, found {count}"
        );
        assert!(
            unclassified.is_empty(),
            "unclassified slackless-core command spawn contexts (add to user_facing_error_title or READ_OR_BACKGROUND):\n{}",
            unclassified.join("\n")
        );
    }

    #[test]
    fn is_dm_with_enforces_exact_peer_set() {
        use super::{Conversation, UserId, is_dm_with};

        let mut fx = crate::fixtures::load();
        fx.self_user = UserId::from("U_ME");
        let u1 = UserId::from("U1");
        let u2 = UserId::from("U2");
        let u3 = UserId::from("U3");

        let channel = Conversation {
            is_channel: true,
            members: vec![fx.self_user.clone(), u1.clone()],
            ..Default::default()
        };
        let im = Conversation {
            is_im: true,
            user: Some(u1.clone()),
            ..Default::default()
        };
        let mpim = Conversation {
            is_mpim: true,
            members: vec![fx.self_user.clone(), u1.clone(), u2.clone()],
            ..Default::default()
        };

        let cases: &[(&str, &Conversation, &[UserId], bool)] = &[
            (
                "channel never matches",
                &channel,
                std::slice::from_ref(&u1),
                false,
            ),
            ("im exact", &im, std::slice::from_ref(&u1), true),
            ("im wrong peer", &im, std::slice::from_ref(&u2), false),
            ("im superset", &im, &[u1.clone(), u2.clone()], false),
            (
                "mpim order-independent",
                &mpim,
                &[u2.clone(), u1.clone()],
                true,
            ),
            ("mpim subset", &mpim, std::slice::from_ref(&u1), false),
            ("mpim wrong peer", &mpim, &[u1.clone(), u3], false),
            (
                "mpim duplicate user list",
                &mpim,
                &[u1.clone(), u1.clone()],
                false,
            ),
        ];
        for &(label, conv, users, expected) in cases {
            assert_eq!(is_dm_with(&fx, conv, users), expected, "{label}");
        }
    }

    #[gpui_kit::gpui::test]
    fn list_record_comments_event_populates_real_thread_target(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};
        use slackless_core::{Event, SharedStore};

        use super::{App, CoreBridge};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::lists::clear_ui_store(cx);
        });

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from("T0TEST");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Test".into(),
                        domain: "test".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from("C0GEN"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://test.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let _app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // Before Event::ListRecordComments, posting falls back to synthetic target.
        vcx.update(|_, cx| {
            assert_eq!(
                crate::lists::resolve_record_comment_target("F0LIST9", "Rec42", cx),
                (
                    slackless_core::api::list_comment_channel_id("F0LIST9"),
                    Ts::from("F0LIST9-Rec42"),
                )
            );
        });

        // After Event::ListRecordComments loads a real root, target resolves to (C_REAL, 1700.1).
        vcx.update(|_, cx| {
            handle.emit(
                Event::ListRecordComments {
                    list_id: "F0LIST9".into(),
                    record_id: "Rec42".into(),
                    messages: vec![Message {
                        channel: Some(ChannelId::from("C_REAL")),
                        ts: Ts::from("1700.1"),
                        text: "Existing list comment".into(),
                        ..Default::default()
                    }],
                },
                cx,
            );
        });
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            assert_eq!(
                crate::lists::resolve_record_comment_target("F0LIST9", "Rec42", cx),
                (ChannelId::from("C_REAL"), Ts::from("1700.1"))
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn block_suggestions_routes_thread_prefix_and_unprefixed_exclusively(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{BotId, ChannelId, Conversation, Team, TeamId, Ts, UserId};
        use slackless_core::{CollabCommand, Command, Event, SharedStore};

        use super::{App, CoreBridge};
        use crate::blockkit::{LegacySuggestTarget, SuggestRequest};
        use crate::threads::ThreadBlockSuggestions;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from("T0SUGG");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Suggest".into(),
                        domain: "suggest".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from("C0GEN"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://suggest.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        // 1. Outgoing thread block & legacy attachment suggestions must carry the "thread-" prefix.
        vcx.update(|_, cx| {
            let cb = app
                .read(cx)
                .thread
                .read(cx)
                .block_suggestions_handler_for_test()
                .expect("ThreadPanel suggestions handler must be wired");
            cb(
                ThreadBlockSuggestions {
                    channel: ChannelId::from("C0GEN"),
                    message_ts: Ts::from("1700090000.000100"),
                    bot: BotId::from("B0APP"),
                    app_id: "A0APP".into(),
                    team: Some(TeamId::from("T0SUGG")),
                    is_ephemeral: false,
                    request: SuggestRequest {
                        key: "k_shared#seq=1".into(),
                        action_id: "a_ext".into(),
                        block_id: "b_ext".into(),
                        value: "iss".into(),
                        attachment: None,
                        legacy_attachment: None,
                    },
                },
                cx,
            );
            cb(
                ThreadBlockSuggestions {
                    channel: ChannelId::from("C0GEN"),
                    message_ts: Ts::from("1700090000.000100"),
                    bot: BotId::from("B0APP"),
                    app_id: "A0APP".into(),
                    team: Some(TeamId::from("T0SUGG")),
                    is_ephemeral: false,
                    request: SuggestRequest {
                        key: "k_legacy#seq=1".into(),
                        action_id: "a_leg".into(),
                        block_id: "b_leg".into(),
                        value: "leg".into(),
                        attachment: Some(1),
                        legacy_attachment: Some(LegacySuggestTarget {
                            attachment_id: "1".into(),
                            callback_id: "cb_1".into(),
                        }),
                    },
                },
                cx,
            );
        });
        let cmds = handle.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Collab(CollabCommand::BlockSuggestions { key, .. })
                    if key == "thread-k_shared#seq=1"
            )),
            "thread BlockSuggestions must prefix key with 'thread-'; cmds={cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Collab(CollabCommand::AttachmentSuggestions { key, .. })
                    if key == "thread-k_legacy#seq=1"
            )),
            "thread AttachmentSuggestions must prefix key with 'thread-'; cmds={cmds:?}"
        );

        // 2. Incoming Event::BlockSuggestions routes "thread-..." exclusively to ThreadPanel
        //    (stripping the prefix) and unprefixed keys exclusively to MessageList.
        let thread_notifies = Rc::new(Cell::new(0usize));
        let messages_notifies = Rc::new(Cell::new(0usize));
        let (thread_kit, _subs) = vcx.update(|_, cx| {
            let thread = app.read(cx).thread.clone();
            let messages = app.read(cx).messages.clone();
            let kit = thread.read(cx).block_kit_for_test();
            // Arm a sequenced request on ThreadPanel's kit so we prove "thread-" is stripped.
            let seq_key = kit.update(cx, |k, _| k.begin_suggestion_request("k_shared", "q"));
            assert_eq!(seq_key.as_deref(), Some("k_shared#seq=1"));

            let t_cnt = thread_notifies.clone();
            let m_cnt = messages_notifies.clone();
            let s1 = cx.observe(&thread, move |_, _| t_cnt.set(t_cnt.get() + 1));
            let s2 = cx.observe(&messages, move |_, _| m_cnt.set(m_cnt.get() + 1));
            (kit, (s1, s2))
        });

        // Unprefixed key must route ONLY to MessageList, leaving ThreadPanel untouched and still loading.
        vcx.update(|_, cx| {
            handle.emit(
                Event::BlockSuggestions {
                    key: "k_shared#seq=1".into(),
                    options: vec![("Message Option".into(), "m1".into())],
                },
                cx,
            );
        });
        vcx.run_until_parked();
        assert_eq!(
            messages_notifies.get(),
            1,
            "unprefixed Event::BlockSuggestions must route to MessageList"
        );
        assert_eq!(
            thread_notifies.get(),
            0,
            "unprefixed Event::BlockSuggestions must NOT route to ThreadPanel"
        );
        vcx.update(|_, cx| {
            // Same query is still deduplicated as in-flight on ThreadPanel's kit.
            let still_loading =
                thread_kit.update(cx, |k, _| k.begin_suggestion_request("k_shared", "q"));
            assert_eq!(
                still_loading, None,
                "unprefixed response must not clear ThreadPanel's pending suggestion request"
            );
        });

        // Prefixed "thread-" key must route ONLY to ThreadPanel and strip "thread-" so #seq=1 resolves.
        vcx.update(|_, cx| {
            handle.emit(
                Event::BlockSuggestions {
                    key: "thread-k_shared#seq=1".into(),
                    options: vec![("Thread Option".into(), "t1".into())],
                },
                cx,
            );
        });
        vcx.run_until_parked();
        assert_eq!(
            thread_notifies.get(),
            1,
            "'thread-' Event::BlockSuggestions must route to ThreadPanel"
        );
        assert_eq!(
            messages_notifies.get(),
            1,
            "'thread-' Event::BlockSuggestions must NOT route to MessageList"
        );
        vcx.update(|_, cx| {
            // Loading flag was cleared by stripped "k_shared#seq=1", so the same query can start #seq=2.
            let next_seq =
                thread_kit.update(cx, |k, _| k.begin_suggestion_request("k_shared", "q"));
            assert_eq!(
                next_seq.as_deref(),
                Some("k_shared#seq=2"),
                "stripping 'thread-' must match ThreadPanel's sequenced suggestion key"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn list_mutation_errors_roll_back_optimistic_pending_cells_and_archives(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::api::SlackListCellValue;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Team, TeamId, UserId};
        use slackless_core::{Event, SharedStore};

        use super::{App, CoreBridge};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::lists::clear_ui_store(cx);
        });

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from("T0LIST");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Lists".into(),
                        domain: "lists".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from("C0GEN"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://lists.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        let notifies = Rc::new(Cell::new(0usize));
        let _sub = vcx.update(|_, cx| {
            let n = notifies.clone();
            let sub = cx.observe(&app, move |_, _| n.set(n.get() + 1));
            crate::lists::seed_pending_cell_for_test(
                "F0LIST1",
                "R1",
                "C1",
                None,
                SlackListCellValue::Checkbox(true),
                cx,
            );
            crate::lists::seed_archived_row_for_test("F0LIST1", "R2", cx);
            crate::lists::seed_archived_row_for_test("F0LIST2", "R9", cx);
            assert_eq!(crate::lists::pending_cell_count_for_test(cx), 1);
            assert_eq!(crate::lists::archived_row_count_for_test("F0LIST1", cx), 1);
            assert_eq!(crate::lists::archived_row_count_for_test("F0LIST2", cx), 1);
            sub
        });

        // 1. lists.cells.update error clears pending_cells without disturbing archived_rows.
        vcx.update(|_, cx| {
            handle.emit(
                Event::Error("lists.cells.update: slack api error: not_allowed".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                crate::lists::pending_cell_count_for_test(cx),
                0,
                "lists.cells.update error must clear optimistic pending_cells"
            );
            assert_eq!(
                crate::lists::archived_row_count_for_test("F0LIST1", cx),
                1,
                "lists.cells.update error must not clear archived_rows"
            );
        });
        assert!(
            notifies.get() >= 1,
            "lists.cells.update rollback must notify the view"
        );

        // 2. lists.records.archive error clears archived_rows across all panels.
        let before_archive_notifies = notifies.get();
        vcx.update(|_, cx| {
            crate::lists::seed_pending_cell_for_test(
                "F0LIST1",
                "R1",
                "C1",
                None,
                SlackListCellValue::Text("keep".into()),
                cx,
            );
            handle.emit(
                Event::Error("lists.records.archive: slack api error: not_allowed".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                crate::lists::archived_row_count_for_test("F0LIST1", cx),
                0,
                "lists.records.archive error must clear archived_rows on panel 1"
            );
            assert_eq!(
                crate::lists::archived_row_count_for_test("F0LIST2", cx),
                0,
                "lists.records.archive error must clear archived_rows on panel 2"
            );
            assert_eq!(
                crate::lists::pending_cell_count_for_test(cx),
                1,
                "lists.records.archive error must not clear pending_cells"
            );
            crate::lists::clear_ui_store(cx);
        });
        assert!(
            notifies.get() > before_archive_notifies,
            "lists.records.archive rollback must notify the view"
        );
    }

    #[gpui_kit::gpui::test]
    fn delete_scheduled_message_error_reloads_scheduled_list_without_dropping_optimistic_entries(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Team, TeamId, UserId};
        use slackless_core::{Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge};
        use crate::drafts::{DraftsEvent, Entry};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let ch = ChannelId::from("C0GEN");
        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from("T0SCHED");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Sched".into(),
                        domain: "sched".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ch.clone(),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://sched.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        // Seed one confirmed scheduled entry ("Q1") and one in-flight optimistic entry (`id: None`).
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| {
                d.schedule(
                    Entry {
                        id: Some("Q1".into()),
                        workspace: 0,
                        channel: ch.clone(),
                        thread_ts: None,
                        label: "#general".into(),
                        text: "Confirmed scheduled".into(),
                        at: 1_900_000_100,
                    },
                    cx,
                );
                d.schedule(
                    Entry {
                        id: None,
                        workspace: 0,
                        channel: ch.clone(),
                        thread_ts: None,
                        label: "#general".into(),
                        text: "Optimistic scheduled".into(),
                        at: 1_900_000_200,
                    },
                    cx,
                );
            });
            // Cancel confirmed entry "Q1" while the optimistic entry is still pending.
            let q1 = drafts
                .update(cx, |d, cx| d.take_scheduled(0, cx))
                .expect("take confirmed Q1");
            assert_eq!(q1.id.as_deref(), Some("Q1"));
            drafts.update(cx, |_, cx| cx.emit(DraftsEvent::CancelScheduled(q1)));
        });
        vcx.run_until_parked();
        let cancel_cmds = handle.drain_commands();
        assert!(
            cancel_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    scheduled_message_id,
                    ..
                }) if scheduled_message_id == "Q1"
            )),
            "canceling Q1 must emit DeleteScheduledMessage: {cancel_cmds:?}"
        );

        // Inject `chat.deleteScheduledMessage:` error: must emit `LoadScheduledMessages` and keep
        // the unrelated optimistic (`id: None`) scheduled entry intact.
        vcx.update(|_, cx| {
            handle.emit(
                Event::Error("chat.deleteScheduledMessage: network_error".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        let reload_cmds = handle.drain_commands();
        assert!(
            reload_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::LoadScheduledMessages)
            )),
            "chat.deleteScheduledMessage error must re-send LoadScheduledMessages: {reload_cmds:?}"
        );
        vcx.read(|cx| {
            let remaining = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch);
            assert_eq!(
                remaining.len(),
                1,
                "chat.deleteScheduledMessage error must NOT drop optimistic scheduled entry"
            );
            assert_eq!(remaining[0].1.id, None);
            assert_eq!(remaining[0].1.text, "Optimistic scheduled");
        });

        // By contrast, `chat.scheduleMessage:` error still drops the optimistic entry and does not
        // send `LoadScheduledMessages`.
        vcx.update(|_, cx| {
            handle.emit(
                Event::Error("chat.scheduleMessage: network_error".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        let sched_err_cmds = handle.drain_commands();
        assert!(
            !sched_err_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::LoadScheduledMessages)
            )),
            "chat.scheduleMessage error should not emit LoadScheduledMessages: {sched_err_cmds:?}"
        );
        vcx.read(|cx| {
            assert!(
                app.read(cx)
                    .drafts
                    .read(cx)
                    .scheduled_for_channel(0, &ch)
                    .is_empty(),
                "chat.scheduleMessage error must drop pending optimistic scheduled entry"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn conversations_join_error_rolls_back_sidebar_joined_channels(cx: &mut gpui::TestAppContext) {
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Team, TeamId, UserId};
        use slackless_core::{Event, SharedStore};

        use super::{App, CoreBridge};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from("T0JOIN");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Join Co".into(),
                        domain: "joinco".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from("C0GEN"),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id,
                user_id: UserId::from("U0ME"),
                workspace_url: "https://joinco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        let opt_ch = ChannelId::from("C0OPTJOIN");
        let sidebar_notifies = Rc::new(Cell::new(0usize));
        let _sub = vcx.update(|_, cx| {
            let sidebar = app.read(cx).sidebar.clone();
            sidebar.update(cx, |s, cx| {
                s.add_channel(
                    Conversation {
                        id: opt_ch.clone(),
                        name: Some("optimistic".into()),
                        is_channel: true,
                        is_member: false,
                        ..Default::default()
                    },
                    cx,
                );
            });
            assert!(sidebar.read(cx).has_joined(&opt_ch));
            let n = sidebar_notifies.clone();
            cx.observe(&sidebar, move |_, _| n.set(n.get() + 1))
        });

        vcx.update(|_, cx| {
            handle.emit(
                Event::Error("conversations.join: slack api error: is_archived".into()),
                cx,
            );
        });
        vcx.run_until_parked();

        vcx.read(|cx| {
            assert!(
                !app.read(cx).sidebar.read(cx).has_joined(&opt_ch),
                "conversations.join error must roll back Sidebar::joined"
            );
        });
        assert!(
            sidebar_notifies.get() >= 1,
            "rolling back Sidebar::joined must notify Sidebar"
        );
    }

    #[gpui_kit::gpui::test]
    fn reconnect_resyncs_open_thread_panel_and_workspace_popouts(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex, PoisonError};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::rtm::ConnectionState;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Team, TeamId, Ts, UserId};
        use slackless_core::{ChannelCommand, Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let ch = ChannelId::from("C0GEN");
        let popout_ch = ChannelId::from("C0POP");
        let thread_root = Ts::from("1700000001.000100");
        let team_id = TeamId::from("T0RECON");
        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Recon".into(),
                        domain: "recon".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            for (id, name) in [(&ch, "general"), (&popout_ch, "popout")] {
                store
                    .upsert_conversation(
                        &team_id,
                        &Conversation {
                            id: id.clone(),
                            name: Some(name.into()),
                            is_channel: true,
                            is_member: true,
                            ..Default::default()
                        },
                    )
                    .expect("upsert channel");
            }
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id: team_id.clone(),
                user_id: UserId::from("U0ME"),
                workspace_url: "https://recon.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = Arc::new(bridge.snapshot(&HashMap::new()).expect("snapshot"));
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let fx_for_app = Arc::clone(&fx);
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(fx_for_app, vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // Open the Thread right pane in the main window.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.open_thread(ch.clone(), thread_root.clone(), cx);
                assert!(a.right_pane.is_thread());
            });
        });

        // Mount one Conversation popout belonging to workspace 0 (reconnected) and one belonging to
        // a different workspace (must NOT be resynced).
        let ws0_cmds: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let ws0_cmds_in = Arc::clone(&ws0_cmds);
        let other_cmds: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let other_cmds_in = Arc::clone(&other_cmds);
        let popout_ch_in = popout_ch.clone();
        let team_in = team_id.clone();
        let fx_ws0 = Arc::clone(&fx);
        let fx_other = Arc::clone(&fx);
        let later_weak = vcx.read(|cx| app.read(cx).later.downgrade());
        vcx.update(|_, cx| {
            crate::popout::open_popout(
                crate::popout::PopoutRequest {
                    kind: crate::popout::PopoutKind::Conversation {
                        channel: popout_ch_in,
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# popout".into(),
                    fixtures: fx_ws0,
                    store: None,
                    team: Some(team_in),
                    send: Arc::new(move |cmd| {
                        ws0_cmds_in
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(cmd);
                    }),
                    later_sync: Some((later_weak, 0)),
                    display_id: None,
                },
                cx,
            )
            .detach();
            crate::popout::open_popout(
                crate::popout::PopoutRequest {
                    kind: crate::popout::PopoutKind::Conversation {
                        channel: ChannelId::from("C9OTHER"),
                        on_jump: Rc::new(|_, _, _, _| {}),
                    },
                    title: "# other".into(),
                    fixtures: fx_other,
                    store: None,
                    team: Some(TeamId::from("T9OTHER")),
                    send: Arc::new(move |cmd| {
                        other_cmds_in
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(cmd);
                    }),
                    later_sync: None,
                    display_id: None,
                },
                cx,
            )
            .detach();
        });
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        // Simulate disconnect -> reconnect Connected event.
        vcx.update(|_, cx| {
            handle.emit(
                Event::Connection(ConnectionState::Reconnecting {
                    attempt: 1,
                    delay: std::time::Duration::from_secs(1),
                    reason: "network drop".into(),
                }),
                cx,
            );
            handle.emit(
                Event::Connection(ConnectionState::Connected {
                    fast_reconnect: false,
                }),
                cx,
            );
        });
        vcx.run_until_parked();

        let cmds = handle.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::OpenThread {
                    channel,
                    thread_ts,
                }) if *channel == ch && *thread_ts == thread_root
            )),
            "Connected reconnect with RightPane::Thread open must dispatch OpenThread: {cmds:?}"
        );
        let got_ws0 = ws0_cmds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            got_ws0.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchLatestHistory(c)) if *c == popout_ch
            )),
            "Connected reconnect must trigger FetchLatestHistory on open workspace popout: {got_ws0:?}"
        );
        let got_other = other_cmds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            got_other.is_empty(),
            "Connected reconnect must NOT resync popouts belonging to a different workspace: {got_other:?}"
        );
    }

    /// Regression (Wave 23-2): permanent mutation errors (`chat.update:`, `chat.delete:`,
    /// `reactions.add:`, `chat.postMessage:`) reload the active transcript and open thread panel
    /// from SQLite so phantom optimistic edits, deletes, reactions, and failed sends roll back
    /// immediately without spamming network requests.
    #[gpui_kit::gpui::test]
    fn permanent_mutation_errors_reload_transcript_and_thread_to_rollback_optimistic_state(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::api::MessageContent;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};
        use slackless_core::{ChannelCommand, Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, MainPage};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let team_id = TeamId::from("T0ROLL");
        let ch = ChannelId::from("C0GEN");
        let me = UserId::from("U0ME");
        let ts1 = Ts::from("1700000001.000100");
        let r1_ts = Ts::from("1700000001.000200");
        let root_msg = Message {
            channel: Some(ch.clone()),
            ts: ts1.clone(),
            user: Some(me.clone()),
            text: "authoritative channel text".into(),
            reply_count: Some(1),
            ..Default::default()
        };
        let reply_msg = Message {
            channel: Some(ch.clone()),
            ts: r1_ts.clone(),
            thread_ts: Some(ts1.clone()),
            user: Some(me.clone()),
            text: "authoritative reply text".into(),
            ..Default::default()
        };

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Roll".into(),
                        domain: "roll".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ch.clone(),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            store
                .upsert_messages(&team_id, &ch, &[root_msg.clone(), reply_msg.clone()])
                .expect("seed messages");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id: team_id.clone(),
                user_id: me.clone(),
                workspace_url: "https://roll.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        });

        let fx = Arc::new(bridge.snapshot(&HashMap::new()).expect("snapshot"));
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(fx, vec![bridge], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.select(ch.clone(), cx);
                a.open_thread(ch.clone(), ts1.clone(), cx);
            });
        });
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        // 1. chat.update error rolls back optimistic edits in both MessageList and ThreadPanel.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                let mut edited_root = root_msg.clone();
                edited_root.text = "phantom edited channel text".into();
                let mut edited_reply = reply_msg.clone();
                edited_reply.text = "phantom edited reply text".into();
                a.messages.update(cx, |list, cx| {
                    list.set_history(ch.clone(), vec![edited_root], cx)
                });
                a.thread.update(cx, |panel, cx| {
                    panel.set_thread(
                        ch.clone(),
                        ts1.clone(),
                        vec![root_msg.clone(), edited_reply],
                        cx,
                    );
                });
            });
            handle.emit(
                Event::Error("chat.update: slack api error: cant_update_message".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let ch_text = app
                .read(cx)
                .messages
                .read(cx)
                .message_by_ts(&ch, &ts1, cx)
                .map(|m| m.text);
            assert_eq!(ch_text.as_deref(), Some("authoritative channel text"));
            let th_text = app
                .read(cx)
                .thread
                .read(cx)
                .message_for_test(&r1_ts)
                .map(|m| m.text);
            assert_eq!(th_text.as_deref(), Some("authoritative reply text"));
        });

        // 2. chat.delete error restores optimistically deleted channel message.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.messages.update(cx, |list, cx| list.delete(&ts1, cx));
            });
            let _ = handle.drain_commands();
            handle.emit(
                Event::Error("chat.delete: slack api error: message_not_found".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let restored = app.read(cx).messages.read(cx).message_by_ts(&ch, &ts1, cx);
            assert_eq!(
                restored.as_ref().map(|m| m.text.as_str()),
                Some("authoritative channel text"),
                "chat.delete error must restore optimistically deleted message from SQLite"
            );
        });

        // 3. reactions.add error rolls back optimistic reactions in channel & open thread.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.messages
                    .update(cx, |list, cx| list.add_reaction(&ch, &ts1, "tada", cx));
                a.thread
                    .update(cx, |panel, cx| panel.add_reaction(&r1_ts, "tada", cx));
            });
            let _ = handle.drain_commands();
            handle.emit(
                Event::Error("reactions.add: slack api error: invalid_name".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let ch_msg = app
                .read(cx)
                .messages
                .read(cx)
                .message_by_ts(&ch, &ts1, cx)
                .expect("channel message present");
            assert!(
                ch_msg.reactions.is_empty(),
                "reactions.add error must roll back optimistic channel reaction"
            );
            let th_msg = app
                .read(cx)
                .thread
                .read(cx)
                .message_for_test(&r1_ts)
                .expect("thread reply present");
            assert!(
                th_msg.reactions.is_empty(),
                "reactions.add error must roll back optimistic thread reaction"
            );
        });

        // 4. chat.postMessage error removes phantom optimistic channel & thread sends.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                let phantom = Message {
                    channel: Some(ch.clone()),
                    ts: Ts::from("1700000099.000100"),
                    user: Some(me.clone()),
                    text: "phantom channel post".into(),
                    ..Default::default()
                };
                a.messages
                    .update(cx, |list, cx| list.append(ch.clone(), phantom, cx));
                a.thread.update(cx, |panel, cx| {
                    panel.reply_for_test(MessageContent::plain("phantom thread post"), cx);
                });
            });
            let _ = handle.drain_commands();
            handle.emit(
                Event::Error("chat.postMessage: slack api error: not_in_channel".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert!(
                app.read(cx)
                    .messages
                    .read(cx)
                    .message_by_ts(&ch, &Ts::from("1700000099.000100"), cx)
                    .is_none(),
                "chat.postMessage error must remove phantom optimistic channel post"
            );
            assert_eq!(
                app.read(cx).thread.read(cx).reply_count_for_test(),
                1,
                "chat.postMessage error must remove phantom optimistic thread reply"
            );
        });

        let cmds = handle.drain_commands();
        assert!(
            !cmds.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchLatestHistory(_))
                    | Command::Messaging(MessagingCommand::OpenThread { .. })
            )),
            "SQLite rollback reloads must not spam FetchLatestHistory or OpenThread: {cmds:?}"
        );

        // 5. While MainPage::Threads is open in live mode, a `chat.postMessage:` error immediately
        //    discards synthetic optimistic replies on uncached/collapsed cards and triggers
        //    `FetchThreads` so uncached mutations roll back cleanly.
        let uncached_ch = ChannelId::from("C0UNCACHED");
        let uncached_root_ts = Ts::from("1700000500.000100");
        let uncached_root = Message {
            channel: Some(uncached_ch.clone()),
            ts: uncached_root_ts.clone(),
            user: Some(me.clone()),
            text: "uncached root".into(),
            ..Default::default()
        };
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.page = MainPage::Threads;
                a.threads.update(cx, |v, cx| {
                    v.set_remote(
                        slackless_core::api::ThreadsView {
                            threads: vec![slackless_core::api::ThreadSubscription {
                                root: uncached_root.clone(),
                                latest_replies: vec![],
                                unread_replies: vec![],
                            }],
                            has_more: false,
                            total_unread_replies: 0,
                        },
                        cx,
                    );
                    v.activate_thread(&uncached_ch, &uncached_root_ts, window, cx);
                    v.reply_for_test(MessageContent::plain("phantom uncached reply"), cx);
                });
            });
            let _ = handle.drain_commands();
            handle.emit(
                Event::Error("chat.postMessage: slack api error: channel_not_found".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let reply_count = app
                .read(cx)
                .threads
                .read(cx)
                .card_reply_count_for_test(&uncached_ch, &uncached_root_ts);
            assert_eq!(
                reply_count,
                Some(0),
                "chat.postMessage error must immediately discard optimistic reply on uncached ThreadsView card"
            );
        });
        let thread_cmds = handle.drain_commands();
        assert!(
            thread_cmds
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::FetchThreads))),
            "message mutation error on MainPage::Threads must trigger FetchThreads: {thread_cmds:?}"
        );
    }
}
