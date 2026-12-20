//! Typing indicators, incoming message notifications, notification rules, and sounds.

use super::super::*;

/// Owned snapshot of [`slackless_core::rules::RuleContext`] for off-thread semantic evaluation.
pub(super) struct OwnedRuleContext {
    pub(super) sender_id: Option<String>,
    pub(super) sender_handle: Option<String>,
    pub(super) sender_display_name: Option<String>,
    pub(super) channel_id: String,
    pub(super) channel_name: Option<String>,
    pub(super) text: String,
    pub(super) is_thread_reply: bool,
    pub(super) mentions_me: bool,
}

impl OwnedRuleContext {
    pub(super) fn as_rule_context(&self) -> slackless_core::rules::RuleContext<'_> {
        slackless_core::rules::RuleContext {
            sender_id: self.sender_id.as_deref(),
            sender_handle: self.sender_handle.as_deref(),
            sender_display_name: self.sender_display_name.as_deref(),
            channel_id: &self.channel_id,
            channel_name: self.channel_name.as_deref(),
            text: &self.text,
            is_thread_reply: self.is_thread_reply,
            mentions_me: self.mentions_me,
        }
    }
}

impl App {
    /// A system notification (a macOS banner) with the notification sound, as Slack's desktop
    /// notifications come.
    #[cfg(test)]
    pub(in crate::app) fn system_notification(
        &mut self,
        tag: &str,
        title: &str,
        body: &str,
        cx: &mut Context<Self>,
    ) {
        self.system_notification_kind(tag, title, body, false, cx);
    }

    #[cfg(test)]
    pub(in crate::app) fn system_notification_kind(
        &mut self,
        tag: &str,
        title: &str,
        body: &str,
        is_direct_or_mention: bool,
        cx: &mut Context<Self>,
    ) {
        self.system_notification_with_breakthrough(
            tag,
            title,
            body,
            is_direct_or_mention,
            false,
            cx,
        );
    }

    #[cfg(test)]
    pub(in crate::app) fn system_notification_with_breakthrough(
        &mut self,
        tag: &str,
        title: &str,
        body: &str,
        is_direct_or_mention: bool,
        breakthrough: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        self.system_notification_with_sound(
            self.workspace,
            tag,
            title,
            body,
            is_direct_or_mention,
            breakthrough,
            None,
            cx,
        )
    }

    /// Show a notification for workspace `ws_index`; its OS banner, dock bounce, and sound follow
    /// `desktop_notifications`, quiet hours, and that workspace's pause and focus mode.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn system_notification_with_sound(
        &mut self,
        ws_index: usize,
        tag: &str,
        title: &str,
        body: &str,
        is_direct_or_mention: bool,
        breakthrough: bool,
        sound_override: Option<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        let (desktop_notifications, bounce, bounce_once, allowed_now) = {
            let settings = self.preferences.read(cx).settings();
            (
                settings.desktop_notifications,
                settings.bounce_dock,
                settings.bounce_dock_once,
                settings.notifications_allowed_now(),
            )
        };
        let quiet = self
            .self_state(ws_index)
            .is_some_and(|state| state.paused() || state.focused());
        let banner_suppressed =
            !desktop_notifications || (!breakthrough && (quiet || !allowed_now));
        if banner_suppressed {
            return false;
        }
        // Duplicate-notification guard (`F-SHELL-181`): ignore identical notification tags
        // arriving within 60 seconds (e.g. reconnect replay or dual socket/poll delivery).
        let now = Instant::now();
        self.recent_notified_tags
            .retain(|(_, at)| now.duration_since(*at) < Duration::from_secs(60));
        if self.recent_notified_tags.iter().any(|(t, _)| t == tag) {
            return false;
        }
        self.recent_notified_tags.push((tag.to_owned(), now));
        if self.recent_notified_tags.len() > 128 {
            let drop_n = self.recent_notified_tags.len() - 128;
            self.recent_notified_tags.drain(..drop_n);
        }
        cx.show_system_notification(SystemNotification {
            tag: tag.to_owned().into(),
            title: title.to_owned().into(),
            body: body.to_owned().into(),
            actions: Vec::new(),
        });
        self.os.notify(title, body);
        if bounce {
            self.os.request_attention(!bounce_once);
        }
        self.play_notification_sound_with_breakthrough(
            is_direct_or_mention,
            breakthrough,
            quiet,
            sound_override,
            cx,
        );
        true
    }

    /// Check whether today's opt-in Daily Catch-Up reminder is due and fire it at most once per
    /// local calendar day. Clicking the resulting OS notification opens the Catch-Up view.
    pub(in crate::app) fn check_daily_catchup_reminder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now_utc = slackless_core::types::time::now_epoch_secs();
        let tz_offset = crate::messages::local_offset_now();
        self.check_daily_catchup_reminder_at(now_utc, tz_offset, window, cx);
    }

    pub(in crate::app) fn check_daily_catchup_reminder_at(
        &mut self,
        now_utc_secs: i64,
        tz_offset_secs: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (enabled, time_hhmm, last_fired) = {
            let settings = self.preferences.read(cx).settings();
            (
                settings.catchup_reminder_enabled,
                settings.catchup_reminder_time.clone(),
                settings.catchup_reminder_last_fired_day.clone(),
            )
        };
        let status = slackless_core::rules::check_catchup_reminder(
            enabled,
            &time_hhmm,
            last_fired.as_deref(),
            now_utc_secs,
            tz_offset_secs,
        );
        if !status.due {
            return;
        }
        let today = status.today;
        self.preferences.update(cx, |prefs, cx| {
            prefs.mark_catchup_reminder_fired(today.clone(), cx)
        });
        let tag = format!("catchup:{today}");
        let title = "Daily Catch-Up ready";
        let body = "Click to review unread channels, mentions, and threads across your workspaces.";
        self.post_notification(&tag, title, body, window, cx);
    }

    /// A notification mirrored as an in-app toast (Daily Catch-Up, demo), honoring DND, focus,
    /// quiet hours, and `desktop_notifications` suppression.
    pub(in crate::app) fn post_notification(
        &mut self,
        tag: &str,
        title: &str,
        body: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.post_notification_for_workspace(self.workspace, tag, title, body, window, cx);
    }

    /// Self usergroup memberships for the currently active workspace (falling back to fixture
    /// usergroups when tests populate `fixtures.self_usergroups` directly).
    fn active_self_usergroups(&self) -> &HashSet<slackless_core::types::UsergroupId> {
        if self.ws.self_usergroups.is_empty() {
            &self.fixtures.self_usergroups
        } else {
            &self.ws.self_usergroups
        }
    }

    /// A notification mirrored as an in-app toast (Later reminders), checking DND, focus, quiet
    /// hours, and `desktop_notifications` suppression against `ws_index` instead of the currently
    /// active workspace.
    pub(in crate::app) fn post_notification_for_workspace(
        &mut self,
        ws_index: usize,
        tag: &str,
        title: &str,
        body: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.system_notification_with_sound(ws_index, tag, title, body, false, false, None, cx) {
            notify(title, body.to_owned(), window, cx);
        }
    }

    /// Someone started or kept typing: show them until [`TYPING_TTL`] after their last
    /// announcement, as Slack does. The user's own typing (from another client) is not shown.
    pub(in crate::app) fn someone_typing(
        &mut self,
        channel: &ChannelId,
        user: &UserId,
        thread_ts: Option<&Ts>,
        cx: &mut Context<Self>,
    ) {
        if *user == self.fixtures.self_user {
            return;
        }
        let typists = self
            .typing
            .entry((channel.clone(), thread_ts.cloned()))
            .or_default();
        typists.retain(|(typist, _)| typist != user);
        typists.push((user.clone(), cx.background_executor().now() + TYPING_TTL));
        self.expire_typing(cx);
    }

    /// Drop typists whose announcement ran out, show who is left, and wake again when the
    /// next announcement runs out.
    pub(in crate::app) fn expire_typing(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        for typists in self.typing.values_mut() {
            typists.retain(|(_, until)| *until > now);
        }
        self.typing.retain(|_, typists| !typists.is_empty());
        self.show_typing(cx);
        let next = self
            .typing
            .values()
            .flatten()
            .map(|(_, until)| *until)
            .min();
        self.typing_expiry = match next {
            Some(next) => cx.spawn(async move |this, cx| {
                let wait = next.saturating_duration_since(cx.background_executor().now());
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |app, cx| app.expire_typing(cx));
            }),
            None => gpui::Task::ready(()),
        };
    }

    /// Put who is typing under the open conversation's box and the open thread's reply box.
    pub(in crate::app) fn show_typing(&self, cx: &mut Context<Self>) {
        let names = |key: (ChannelId, Option<Ts>)| {
            let names: Vec<SharedString> = (self.typing.get(&key).into_iter().flatten())
                .map(|(user, _)| self.fixtures.user_name(user).to_owned().into())
                .collect();
            TypingNames::of(&names)
        };
        let here = names((self.channel.clone(), None));
        self.composer
            .update(cx, |composer, cx| composer.set_typing(here, cx));
        let open = self.thread.read(cx).open_thread();
        let in_thread = open.and_then(|(channel, ts)| names((channel, Some(ts))));
        self.thread
            .update(cx, |thread, cx| thread.set_typing(in_thread, cx));
    }

    /// A message was just posted: its author stops typing there, and Slack's desktop
    /// notification rules decide whether it gets a banner and the notification sound.
    pub(in crate::app) fn message_posted(
        &mut self,
        channel: &ChannelId,
        message: &Message,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(author) = &message.user {
            let thread = message.thread_ts.clone().filter(|ts| *ts != message.ts);
            if let Some(typists) = self.typing.get_mut(&(channel.clone(), thread)) {
                typists.retain(|(typist, _)| typist != author);
            }
            self.expire_typing(cx);
        }
        let reply = message
            .thread_ts
            .as_ref()
            .is_some_and(|ts| *ts != message.ts);
        let broadcast = helpers::is_thread_broadcast(message.subtype.as_ref());
        let counts_in_channel = !message.hidden && !message.is_ephemeral && (!reply || broadcast);
        if !self.fixtures.sample && counts_in_channel {
            let from_self = message.user.as_ref() == Some(&self.fixtures.self_user);
            let settings = self.preferences.read(cx).settings();
            let allow_mark =
                settings.mark_read != 2 && (!settings.no_bg_mark_read || self.window_active);
            let viewing = *channel == self.channel && self.transcript_visible(cx);
            let at_live_bottom = viewing && self.messages.read(cx).is_at_live_bottom(cx);
            let arrival = if from_self {
                Arrival::Own
            } else if at_live_bottom && allow_mark && !self.ws.explicit_unread.contains(channel) {
                Arrival::Seen
            } else {
                let me = &self.fixtures.self_user;
                super::unread_arrival(
                    self.conversation_kind(channel, message),
                    helpers::mentions_me_for_notifications(
                        &message.text,
                        me,
                        self.active_self_usergroups(),
                        &settings.keywords,
                        settings.notify_channel_mentions,
                    ),
                )
            };
            let unread = matches!(arrival, Arrival::Unread { .. });
            self.ws.fold_message(channel, &message.ts, arrival);
            if unread {
                self.sidebar
                    .update(cx, |sidebar, cx| sidebar.mark_unread(channel, cx));
                self.sync_counts_to_views(cx);
            }
        }
        let has_semantic_rule = self
            .preferences
            .read(cx)
            .settings()
            .smart_notification_rules
            .iter()
            .any(|r| {
                r.enabled
                    && r.semantic_topic
                        .as_deref()
                        .is_some_and(|t| !t.trim().is_empty())
            });
        if !has_semantic_rule {
            let rule_eval = self.evaluate_smart_rules(channel, message, cx);
            self.dispatch_message_notification(channel, message, &rule_eval, window, cx);
            return;
        }
        // Off-thread semantic rule evaluation: keep the UI thread completely non-blocking when
        // an enabled rule uses `semantic_topic`.
        let (rules, owned_ctx) = self.build_owned_rule_context(channel, message, cx);
        let channel_owned = channel.clone();
        let message_owned = message.clone();
        let epoch = self.workspace_epoch;
        let window_handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let rule_eval = cx
                .background_executor()
                .spawn(async move {
                    let ctx = owned_ctx.as_rule_context();
                    let scorer = crate::preferences::compute_local_semantic_similarity;
                    slackless_core::rules::evaluate_rules_with_semantic(&rules, &ctx, Some(&scorer))
                })
                .await;
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    if app.workspace_epoch != epoch {
                        return;
                    }
                    app.dispatch_message_notification(
                        &channel_owned,
                        &message_owned,
                        &rule_eval,
                        window,
                        cx,
                    );
                });
            });
        })
        .detach();
    }

    /// What `channel` is to the shown workspace, also when `message` opens it
    /// ([`super::event_kind`]).
    fn conversation_kind(
        &self,
        channel: &ChannelId,
        message: &Message,
    ) -> Option<ConversationKind> {
        (self.fixtures.conversation(channel).map(Conversation::kind))
            .or_else(|| super::event_kind(channel, message))
    }

    fn dispatch_message_notification(
        &mut self,
        channel: &ChannelId,
        message: &Message,
        rule_eval: &slackless_core::rules::RuleEvaluation,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let decision = self.decide_notification_with_eval(channel, message, rule_eval, window, cx);
        if !decision.notify {
            return;
        }
        let Some(kind) = self.conversation_kind(channel, message) else {
            return;
        };
        let conversation = self.fixtures.conversation(channel);
        let sender = match &message.user {
            Some(user) => self.fixtures.user_name(user).to_owned(),
            None => (message.bot_profile.as_ref())
                .map(|bot| bot.name.clone())
                .unwrap_or_default(),
        };
        let text = if self.preferences.read(cx).settings().show_preview {
            let rendered = crate::messages::plain_text(&message.text, &*self.fixtures);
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
            ConversationKind::Im => (sender, text),
            // A group DM this message opens has no members to name yet.
            ConversationKind::Mpim => (
                conversation.map_or_else(
                    || "Group DM".to_owned(),
                    |conversation| self.fixtures.conversation_label(conversation),
                ),
                format!("{sender}: {text}"),
            ),
            ConversationKind::PublicChannel | ConversationKind::PrivateChannel => {
                // A channel the snapshot does not hold yet has no name to show.
                let Some(conversation) = conversation else {
                    return;
                };
                (
                    format!("#{}", conversation.name.clone().unwrap_or_default()),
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
            self.workspace,
            channel,
            &message.ts,
            message.thread_ts.as_ref(),
        );
        let vip_sound = decision
            .sender_is_vip
            .then(|| self.preferences.read(cx).settings().vip_sound);
        let shown = self.system_notification_with_sound(
            self.workspace,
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

    fn build_owned_rule_context(
        &self,
        channel: &ChannelId,
        message: &Message,
        cx: &gpui::App,
    ) -> (
        Vec<slackless_core::rules::NotificationRule>,
        OwnedRuleContext,
    ) {
        let settings = self.preferences.read(cx).settings();
        let user_obj = message.user.as_ref().and_then(|u| self.fixtures.user(u));
        let sender_id = message
            .user
            .as_ref()
            .map(|u| u.as_str().to_owned())
            .or_else(|| message.bot_id.as_ref().map(|b| b.as_str().to_owned()));
        let sender_handle = user_obj
            .map(|u| u.name.clone())
            .or_else(|| message.username.clone())
            .or_else(|| message.bot_profile.as_ref().map(|b| b.name.clone()));
        let sender_display = user_obj
            .map(|u| u.display_name().to_owned())
            .or_else(|| message.bot_profile.as_ref().map(|b| b.name.clone()));
        let channel_name = self
            .fixtures
            .conversation(channel)
            .and_then(|c| c.name.clone());
        let is_thread_reply = message
            .thread_ts
            .as_ref()
            .is_some_and(|ts| *ts != message.ts);
        let mentioned = helpers::mentions_me_for_notifications(
            &message.text,
            &self.fixtures.self_user,
            self.active_self_usergroups(),
            &settings.keywords,
            settings.notify_channel_mentions,
        );
        (
            settings.smart_notification_rules.clone(),
            OwnedRuleContext {
                sender_id,
                sender_handle,
                sender_display_name: sender_display,
                channel_id: channel.as_str().to_owned(),
                channel_name,
                text: message.text.clone(),
                is_thread_reply,
                mentions_me: mentioned,
            },
        )
    }

    /// Evaluate configured local smart notification rules for one incoming message.
    pub(in crate::app) fn evaluate_smart_rules(
        &self,
        channel: &ChannelId,
        message: &Message,
        cx: &gpui::App,
    ) -> slackless_core::rules::RuleEvaluation {
        let settings = self.preferences.read(cx).settings();
        if settings.smart_notification_rules.is_empty() {
            return slackless_core::rules::RuleEvaluation::default();
        }
        let user_obj = message.user.as_ref().and_then(|u| self.fixtures.user(u));
        let sender_id = message
            .user
            .as_ref()
            .map(UserId::as_str)
            .or_else(|| message.bot_id.as_ref().map(|b| b.as_str()));
        let sender_handle = user_obj
            .map(|u| u.name.as_str())
            .or(message.username.as_deref())
            .or_else(|| message.bot_profile.as_ref().map(|b| b.name.as_str()));
        let sender_display = user_obj
            .map(slackless_core::types::User::display_name)
            .or_else(|| message.bot_profile.as_ref().map(|b| b.name.as_str()));
        let channel_name = self
            .fixtures
            .conversation(channel)
            .and_then(|c| c.name.as_deref());
        let is_thread_reply = message
            .thread_ts
            .as_ref()
            .is_some_and(|ts| *ts != message.ts);
        let mentioned = helpers::mentions_me_for_notifications(
            &message.text,
            &self.fixtures.self_user,
            self.active_self_usergroups(),
            &settings.keywords,
            settings.notify_channel_mentions,
        );
        let ctx = slackless_core::rules::RuleContext {
            sender_id,
            sender_handle,
            sender_display_name: sender_display,
            channel_id: channel.as_str(),
            channel_name,
            text: &message.text,
            is_thread_reply,
            mentions_me: mentioned,
        };
        slackless_core::rules::evaluate_rules(&settings.smart_notification_rules, &ctx)
    }

    /// Slack's desktop notification rules for a message just posted, layered with local smart
    /// notification rules (`BreakThroughMute` > `Suppress` > `PriorityHighlight`).
    #[cfg(test)]
    pub(in crate::app) fn should_notify(
        &self,
        channel: &ChannelId,
        message: &Message,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        let eval = self.evaluate_smart_rules(channel, message, cx);
        self.decide_notification_with_eval(channel, message, &eval, window, cx)
            .notify
    }

    #[cfg(test)]
    pub(in crate::app) fn should_notify_with_window_active(
        &self,
        channel: &ChannelId,
        message: &Message,
        window_active: bool,
        cx: &gpui::App,
    ) -> bool {
        let eval = self.evaluate_smart_rules(channel, message, cx);
        self.decide_notification_with_eval_active(channel, message, &eval, window_active, cx)
            .notify
    }

    fn decide_notification_with_eval(
        &self,
        channel: &ChannelId,
        message: &Message,
        rule_eval: &slackless_core::rules::RuleEvaluation,
        window: &Window,
        cx: &gpui::App,
    ) -> super::NotificationDecision {
        self.decide_notification_with_eval_active(
            channel,
            message,
            rule_eval,
            window.is_window_active(),
            cx,
        )
    }

    fn decide_notification_with_eval_active(
        &self,
        channel: &ChannelId,
        message: &Message,
        rule_eval: &slackless_core::rules::RuleEvaluation,
        window_active: bool,
        cx: &gpui::App,
    ) -> super::NotificationDecision {
        let settings = self.preferences.read(cx).settings();
        let reply = message
            .thread_ts
            .as_ref()
            .is_some_and(|ts| *ts != message.ts);
        let broadcast = helpers::is_thread_broadcast(message.subtype.as_ref());
        let channel_visible = self.channel == *channel && self.transcript_visible(cx);
        let on_screen = if reply {
            (broadcast && channel_visible)
                || (self.thread_visible()
                    && self
                        .thread
                        .read(cx)
                        .open_thread()
                        .is_some_and(|(open, ts)| {
                            open == *channel && message.thread_ts.as_ref() == Some(&ts)
                        }))
        } else {
            channel_visible
        };
        super::decide_message_notification(&super::NotificationInput {
            self_user: &self.fixtures.self_user,
            self_usergroups: self.active_self_usergroups(),
            channel,
            message,
            sender: message.user.as_ref().and_then(|u| self.fixtures.user(u)),
            kind: self.conversation_kind(channel, message),
            level: self.fixtures.notify_levels.get(channel).copied(),
            on_screen_active: on_screen && window_active,
            paused: self.ws.self_state.paused(),
            focused: self.ws.self_state.focused(),
            settings,
            rule_eval,
        })
    }

    /// Play the notification sound chosen in Preferences, unless muted, `quiet` (the
    /// workspace's notifications are paused or in focus mode) or in quiet hours
    /// (`F-SHELL-180`); `breakthrough` skips the focus, pause and schedule checks.
    pub(in crate::app) fn play_notification_sound_with_breakthrough(
        &mut self,
        is_direct_or_mention: bool,
        breakthrough: bool,
        quiet: bool,
        sound_override: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let settings = self.preferences.read(cx).settings();
        if settings.mute_sounds {
            return;
        }
        if !breakthrough && (quiet || !settings.notifications_allowed_now()) {
            return;
        }
        let choice = sound_override.unwrap_or(if is_direct_or_mention {
            settings.dm_sound
        } else {
            settings.sound
        });
        self.play_sound(choice, cx);
    }

    /// Play Preferences' sound `choice` ("None" plays nothing): fetched from Slack's CDN
    /// through the core the first time, then kept for the next notifications.
    pub(in crate::app) fn play_sound(&mut self, choice: usize, cx: &mut Context<Self>) {
        let Some(url) = crate::preferences::SOUND_FILES
            .get(choice)
            .copied()
            .flatten()
        else {
            return;
        };
        if let Some((cached, data)) = &self.sound
            && *cached == choice
        {
            self.os.play_sound(data);
            return;
        }
        let Some(fetch) = crate::media::fetch(url.to_owned(), cx) else {
            return;
        };
        self.sound_fetch = cx.spawn(async move |this, cx| match fetch.await {
            Ok(data) => {
                let _ = this.update(cx, |app, _| {
                    app.os.play_sound(&data);
                    app.sound = Some((choice, data));
                });
            }
            Err(e) => tracing::warn!(error = %e, "notification sound not loaded"),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Mutex;

    use gpui_kit::base::Root;
    use slackless_core::auth::Session;
    use slackless_core::store::Store;
    use slackless_core::types::TeamId;

    use super::*;

    #[::gpui::test]
    fn system_notification_respects_desktop_toggle_dnd_focus_quiet_hours_and_breakthrough(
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

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.os = Rc::new(recorder);
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    s.schedule_enabled = false;
                    s.mute_sounds = true;
                    prefs.load_settings(s, window, cx);
                });
                app.recent_notified_tags.clear();

                // 1. Allowed normally: delivers OS banner and records tag.
                assert!(app.system_notification_with_sound(
                    0, "t:ok", "Normal", "Allowed", false, false, None, cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    1
                );

                // 2. desktop_notifications == false suppresses both normal and breakthrough.
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = false;
                    prefs.load_settings(s, window, cx);
                });
                assert!(!app.system_notification_with_sound(
                    0, "t:off1", "Off", "Normal", false, false, None, cx
                ));
                assert!(!app.system_notification_with_sound(
                    0, "t:off2", "Off", "Break", false, true, None, cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    1,
                    "desktop_notifications = false must suppress OS banners"
                );

                // 3. DND / Snooze suppresses normal banners (including Daily Catch-Up), allows breakthrough.
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    s.catchup_reminder_enabled = true;
                    s.catchup_reminder_time = "09:00".to_owned();
                    s.catchup_reminder_last_fired_day = None;
                    prefs.load_settings(s, window, cx);
                });
                app.ws.self_state.paused_until = Some(i64::MAX);
                assert!(!app.system_notification_with_sound(
                    0,
                    "t:dnd1",
                    "DND",
                    "Suppressed",
                    false,
                    false,
                    None,
                    cx
                ));
                // 2026-11-26 09:05 UTC
                let catchup_secs = 1_795_683_900;
                app.check_daily_catchup_reminder_at(catchup_secs, 0, window, cx);
                assert_eq!(
                    app.preferences
                        .read(cx)
                        .settings()
                        .catchup_reminder_last_fired_day
                        .as_deref(),
                    Some("2026-11-26"),
                    "Daily Catch-Up reminder must have been due and evaluated"
                );
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    1,
                    "DND must suppress regular and Daily Catch-Up OS banners"
                );
                assert!(app.system_notification_with_sound(
                    0, "t:dnd2", "DND", "Urgent", true, true, None, cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    2,
                    "breakthrough must bypass DND"
                );
                app.ws.self_state.paused_until = None;

                // 4. Focus Mode suppresses normal banners, allows breakthrough.
                app.ws.self_state.start_focus_with_status(
                    FOCUS_UNTIL_OFF,
                    false,
                    crate::messages::now_secs(),
                );
                assert!(!app.system_notification_with_sound(
                    0,
                    "t:focus1",
                    "Focus",
                    "Suppressed",
                    false,
                    false,
                    None,
                    cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    2,
                    "Focus Mode must suppress non-breakthrough OS banners"
                );
                assert!(app.system_notification_with_sound(
                    0, "t:focus2", "Focus", "Urgent", true, true, None, cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    3,
                    "breakthrough must bypass Focus Mode"
                );
                app.ws.self_state.end_focus();

                // 5. Quiet hours suppress normal banners, allow breakthrough.
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.schedule_enabled = true;
                    s.schedule_days = 2; // Custom days
                    s.schedule_custom_days = [false; 7];
                    prefs.load_settings(s, window, cx);
                });
                assert!(!app.system_notification_with_sound(
                    0,
                    "t:quiet1",
                    "Quiet",
                    "Suppressed",
                    false,
                    false,
                    None,
                    cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    3,
                    "quiet hours must suppress non-breakthrough OS banners"
                );
                assert!(app.system_notification_with_sound(
                    0, "t:quiet2", "Quiet", "Urgent", true, true, None, cx
                ));
                assert_eq!(
                    notified
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .len(),
                    4,
                    "breakthrough must bypass quiet hours"
                );
            });
        });
    }

    #[::gpui::test]
    fn message_posted_only_marks_seen_at_live_bottom_and_not_when_explicit_unread(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0READ");
        let ch = ChannelId::from("C0READ");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "ReadGuard".into(),
                    domain: "readguard".into(),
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
            workspace_url: "https://readguard.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, _handle) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();

        let history: Vec<Message> = (0..40)
            .map(|ix| Message {
                ts: Ts::from(format!("1700001{:03}.000100", ix)),
                user: Some(UserId::from("U0PEER")),
                text: format!("history message {ix}"),
                ..Default::default()
            })
            .collect();

        let incoming = |ts: &str| Message {
            ts: Ts::from(ts),
            user: Some(UserId::from("U0PEER")),
            text: format!("incoming {ts}"),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.window_active = true;
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.mark_read = 1;
                    s.no_bg_mark_read = false;
                    s.desktop_notifications = false;
                    prefs.load_settings(s, window, cx);
                });
                a.select(ch.clone(), cx);
                a.messages
                    .update(cx, |list, cx| list.set_history(ch.clone(), history, cx));
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);

            app.update(cx, |a, cx| {
                assert!(
                    a.messages.read(cx).is_at_live_bottom(cx),
                    "fresh transcript at tail must be at live bottom"
                );
                // 1. At live bottom -> Arrival::Seen (stays read).
                a.ws.counts.remove(&ch);
                a.message_posted(&ch, &incoming("1700002000.000100"), window, cx);
                assert!(
                    !a.ws.counts.get(&ch).is_some_and(|c| c.has_unreads),
                    "message at live bottom must fold as Seen"
                );

                // 2. Scrolled up -> Arrival::Unread.
                a.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);

            app.update(cx, |a, cx| {
                assert!(
                    !a.messages.read(cx).is_at_live_bottom(cx),
                    "scrolled-up transcript must not report live bottom"
                );
                a.ws.counts.remove(&ch);
                a.message_posted(&ch, &incoming("1700002001.000100"), window, cx);
                assert!(
                    a.ws.counts.get(&ch).is_some_and(|c| c.has_unreads),
                    "message while scrolled up must fold as Unread"
                );

                // 3. Detached far-back window -> Arrival::Unread.
                a.messages.update(cx, |list, cx| {
                    list.show_latest(cx);
                    list.set_detached_history(
                        ch.clone(),
                        vec![incoming("1600000000.000100")],
                        crate::messages::DetachedSource::Local,
                        cx,
                    );
                });
                assert!(
                    !a.messages.read(cx).is_at_live_bottom(cx),
                    "detached transcript must not report live bottom"
                );
                a.ws.counts.remove(&ch);
                a.message_posted(&ch, &incoming("1700002002.000100"), window, cx);
                assert!(
                    a.ws.counts.get(&ch).is_some_and(|c| c.has_unreads),
                    "message while detached must fold as Unread"
                );

                // 4. Reattached at live bottom, but explicitly marked unread -> Arrival::Unread.
                a.messages.update(cx, |list, cx| list.show_latest(cx));
            });
            let _ = window.draw(cx);

            app.update(cx, |a, cx| {
                assert!(a.messages.read(cx).is_at_live_bottom(cx));
                a.ws.counts.remove(&ch);
                a.ws.explicit_unread.insert(ch.clone());
                a.message_posted(&ch, &incoming("1700002003.000100"), window, cx);
                assert!(
                    a.ws.counts.get(&ch).is_some_and(|c| c.has_unreads),
                    "message while channel is in explicit_unread must fold as Unread"
                );
            });
        });
    }

    #[::gpui::test]
    fn post_notification_for_workspace_gates_toast_and_reply_broadcast_and_ws_scoped_dedup(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::types::MessageSubtype;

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

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.os = Rc::new(recorder);
                app.recent_notified_tags.clear();
                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = false;
                    s.schedule_enabled = false;
                    s.mute_sounds = true;
                    s.notify_level = 0;
                    s.thread_replies = false;
                    prefs.load_settings(s, window, cx);
                });

                // 1. `post_notification_for_workspace` suppresses in-app toast when desktop
                //    notifications are off, under Focus mode, or under DND.
                let base_toasts = window.notifications(cx).len();
                app.post_notification_for_workspace(
                    0,
                    "later:0:C0ENG:1.0",
                    "Reminder",
                    "desktop off",
                    window,
                    cx,
                );
                assert_eq!(window.notifications(cx).len(), base_toasts);

                app.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    prefs.load_settings(s, window, cx);
                });
                app.ws.self_state.start_focus_with_status(
                    FOCUS_UNTIL_OFF,
                    false,
                    crate::messages::now_secs(),
                );
                app.post_notification_for_workspace(
                    0,
                    "later:0:C0ENG:2.0",
                    "Reminder",
                    "focus suppressed",
                    window,
                    cx,
                );
                assert_eq!(window.notifications(cx).len(), base_toasts);
                app.ws.self_state.end_focus();

                app.post_notification_for_workspace(
                    0,
                    "later:0:C0ENG:3.0",
                    "Reminder",
                    "allowed",
                    window,
                    cx,
                );
                assert_eq!(window.notifications(cx).len(), base_toasts + 1);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    1
                );

                // 2. ReplyBroadcast follows channel visibility & notification policy even with
                //    `thread_replies = false`.
                let eng = ChannelId::from("C0ENG");
                let peer = app
                    .fixtures
                    .people()
                    .find(|u| u.id != app.fixtures.self_user && !u.is_bot)
                    .expect("peer")
                    .id
                    .clone();
                let reply_broadcast = Message {
                    ts: Ts::from("1760000400.000100"),
                    thread_ts: Some(Ts::from("1760000300.000100")),
                    parent_user_id: Some(peer.clone()),
                    subtype: Some(MessageSubtype::ReplyBroadcast),
                    user: Some(peer.clone()),
                    text: "legacy reply broadcast".into(),
                    ..Default::default()
                };
                app.select(eng.clone(), cx);
                assert!(
                    !app.should_notify_with_window_active(&eng, &reply_broadcast, true, cx),
                    "visible active channel must suppress ReplyBroadcast"
                );
                assert!(
                    app.should_notify_with_window_active(&eng, &reply_broadcast, false, cx),
                    "inactive window must notify ReplyBroadcast under channel Everything policy"
                );

                // 3. Foreground message notification uses workspace-scoped tag (`ws:0:msg:...`)
                //    so the same channel+ts on workspace 1 does NOT collide, while a duplicate
                //    for workspace 0 DOES deduplicate.
                app.select(ChannelId::from("C0DESIGN"), cx);
                app.window_active = false;
                let shared_msg = Message {
                    ts: Ts::from("1760000500.000100"),
                    user: Some(peer),
                    text: "shared connect message".into(),
                    ..Default::default()
                };
                app.message_posted(&eng, &shared_msg, window, cx);
                let expected_tag = format!("ws:0:msg:{eng}:{}", shared_msg.ts);
                assert!(
                    app.recent_notified_tags
                        .iter()
                        .any(|(t, _)| *t == expected_tag),
                    "foreground notification must record workspace-scoped tag {expected_tag}, got {:?}",
                    app.recent_notified_tags
                );
                let before_ws1 = notified
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len();
                // Same channel + ts in workspace 1 has a distinct tag (`ws:1:msg:...`) -> allowed!
                let ws1_tag =
                    helpers::message_notification_tag(1, &eng, &shared_msg.ts, None);
                assert!(
                    app.system_notification_with_sound(
                        1, &ws1_tag, "WS1", "Body", false, false, None, cx
                    ),
                    "cross-workspace Slack Connect channel must not collide with ws 0 dedup tag"
                );
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    before_ws1 + 1
                );
                // Replaying ws 0's tag (e.g. after switching workspaces) must deduplicate.
                assert!(
                    !app.system_notification_with_sound(
                        0, &expected_tag, "WS0", "Body", false, false, None, cx
                    ),
                    "same workspace+channel+ts must deduplicate across foreground/background"
                );
            });
        });
    }
}
