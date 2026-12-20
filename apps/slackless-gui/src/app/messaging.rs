//! Outgoing messages, drafts, scheduling, slash commands, emoji/GIFs, uploads, and read state.

use super::*;

impl App {
    /// Delete the most recent message you sent in the open conversation (`Cmd+Shift+Backspace`,
    /// `F-CORE-093`), respecting `Settings.confirm_unsend`.
    pub(super) fn unsend_last_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ts) = self.messages.read(cx).latest_own_ts(cx) else {
            return;
        };
        let confirm = self.preferences.read(cx).settings().confirm_unsend;
        if confirm {
            self.messages.update(cx, |list, cx| {
                list.run_action(&ts, MessageAction::Delete, window, cx);
            });
        } else {
            // `list.delete` emits `MessageListEvent::Changed(MessageChange::Delete)`, which
            // routes through `post_change` to send `MessagingCommand::DeleteMessage` once.
            self.messages.update(cx, |list, cx| {
                list.delete(&ts, cx);
            });
            actions::notify("Message unsent", "Deleted your last message.", window, cx);
        }
    }

    /// The composer prompts with the open conversation's name, as Slack does.
    pub(super) fn sync_composer_placeholder(&mut self, cx: &mut Context<Self>) {
        // Slack's note-to-self DM prompts "Jot something down" instead of "Message <you>";
        // a private channel's prompt carries a lock instead of "#".
        let placeholder = match self.fixtures.conversation(&self.channel) {
            Some(c)
                if c.kind() == ConversationKind::Im
                    && c.user.as_ref() == Some(&self.fixtures.self_user) =>
            {
                Placeholder::Text("Jot something down".into())
            }
            Some(c) if c.kind() == ConversationKind::PrivateChannel => {
                Placeholder::Private(c.name.as_deref().unwrap_or(c.id.as_str()).to_owned().into())
            }
            _ => Placeholder::Text(
                format!(
                    "Message {}",
                    self.label(&self.channel).replacen("# ", "#", 1)
                )
                .into(),
            ),
        };
        self.composer
            .update(cx, |composer, cx| composer.set_placeholder(placeholder, cx));
    }

    /// Hand the current status / presence / pause / focus mode to the views that show it.
    pub(super) fn push_self_state(&mut self, cx: &mut Context<Self>) {
        let state = self.ws.self_state.clone();
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_self_state(state.clone(), cx));
        let schedule = self.preferences.read(cx).settings().schedule_summary();
        self.user_menu
            .update(cx, |menu, cx| menu.set_state(state.clone(), schedule, cx));
        self.profile
            .update(cx, |profile, cx| profile.set_self_state(state, cx));
        cx.notify();
    }

    /// A one-key shortcut on the focused message, routed through the transcript's shared
    /// [`MessageAction`] handler. Inert while an overlay owns the screen (a picker, the
    /// reminder menu) or while the focus has left the root (a field, a dialog, an open
    /// menu) — on top of GPUI already withholding character keys from focused fields.
    pub(super) fn focus_message(
        &mut self,
        action: MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.image_viewer.is_some()
            || self.picker.is_some()
            || self.remind_menu.is_some()
            || !window
                .focused(cx)
                .is_none_or(|focused| focused == self.focus)
        {
            return;
        }
        self.messages
            .update(cx, |list, cx| list.focus_action(action, window, cx));
    }

    /// Post a reaction, edit or deletion a view already shows to Slack, routing inline edits
    /// through the outgoing send pipeline (secret detection + outgoing transforms) so canceling
    /// a secret warning rolls back the optimistic edit.
    pub(super) fn post_change_in(
        &mut self,
        channel: &ChannelId,
        change: &MessageChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let MessageChange::Edit { ts, content } = change {
            let previous = self
                .thread
                .update(cx, |panel, _| panel.take_pre_edit(channel, ts))
                .or_else(|| {
                    self.threads
                        .update(cx, |view, _| view.take_pre_edit(channel, ts))
                })
                .or_else(|| {
                    self.messages
                        .read(cx)
                        .message_by_ts(channel, ts, cx)
                        .filter(|m| m.text != content.text)
                })
                .or_else(|| {
                    self.fixtures
                        .sample
                        .then(|| {
                            self.fixtures
                                .messages
                                .get(channel)
                                .and_then(|history| history.iter().find(|m| m.ts == *ts))
                                .cloned()
                                .or_else(|| {
                                    self.fixtures.threads.iter().find_map(|((ch, _), replies)| {
                                        (ch == channel)
                                            .then(|| replies.iter().find(|m| m.ts == *ts).cloned())
                                            .flatten()
                                    })
                                })
                        })
                        .flatten()
                });
            let msg = OutgoingMessage {
                workspace: self.workspace,
                channel: channel.clone(),
                thread_ts: None,
                broadcast: false,
                content: content.clone(),
                files: None,
                origin: OutgoingOrigin::Edit {
                    ts: ts.clone(),
                    previous: previous.map(Box::new),
                },
            };
            self.submit(msg, window, cx);
            return;
        }
        self.post_change(channel, change);
    }

    /// Post a reaction, edit or deletion a view already shows to Slack.
    pub(super) fn post_change(&self, channel: &ChannelId, change: &MessageChange) {
        let channel = channel.clone();
        let cmd: Command = match change {
            MessageChange::React { ts, name, add } => {
                let (ts, name) = (ts.clone(), name.clone());
                if *add {
                    MessagingCommand::AddReaction { channel, ts, name }.into()
                } else {
                    MessagingCommand::RemoveReaction { channel, ts, name }.into()
                }
            }
            MessageChange::Edit { ts, content } => MessagingCommand::EditMessage {
                channel,
                ts: ts.clone(),
                content: content.clone(),
            }
            .into(),
            MessageChange::Delete { ts } => MessagingCommand::DeleteMessage {
                channel,
                ts: ts.clone(),
            }
            .into(),
            MessageChange::Pin { ts, pinned } => MessagingCommand::SetPinned {
                channel,
                ts: ts.clone(),
                pinned: *pinned,
            }
            .into(),
            MessageChange::MarkUnread { ts } => MessagingCommand::MarkUnread {
                channel,
                ts: ts.clone(),
            }
            .into(),
            MessageChange::BlockAction(dispatch) => CollabCommand::BlockAction {
                bot: dispatch.bot.clone(),
                app_id: dispatch.app_id.clone(),
                team: dispatch.team.clone(),
                action: dispatch.action.clone(),
                container: dispatch.container.clone(),
            }
            .into(),
            MessageChange::AttachmentAction(dispatch) => CollabCommand::AttachmentAction {
                service_id: dispatch.service_id.clone(),
                payload: dispatch.payload.clone(),
            }
            .into(),
        };
        self.bridge.send(cmd);
    }

    /// Route a pick: composers get the emoji, messages a reaction.
    pub(super) fn pick_emoji(
        &mut self,
        choice: &EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, _)) = self.picker.take() else {
            return;
        };
        match target {
            PickerTarget::Composer => {
                self.composer
                    .update(cx, |composer, cx| composer.insert_emoji(choice, window, cx));
            }
            PickerTarget::ThreadComposer => {
                self.thread
                    .update(cx, |thread, cx| thread.insert_emoji(choice, window, cx));
            }
            PickerTarget::ThreadsComposer => {
                self.threads
                    .update(cx, |view, cx| view.insert_emoji(choice, window, cx));
            }
            PickerTarget::ComposeView => {
                self.compose
                    .update(cx, |view, cx| view.insert_emoji(choice, window, cx));
            }
            PickerTarget::MessageEdit => {
                self.messages
                    .update(cx, |list, cx| list.insert_edit_emoji(choice, window, cx));
            }
            PickerTarget::ThreadEdit => {
                self.thread.update(cx, |thread, cx| {
                    thread.insert_edit_emoji(choice, window, cx)
                });
            }
            PickerTarget::Message { channel, ts } => {
                if self.page == MainPage::Threads {
                    if self
                        .threads
                        .update(cx, |t, cx| t.add_reaction(&channel, &ts, &choice.name, cx))
                    {
                        self.post_change(
                            &channel,
                            &MessageChange::React {
                                ts: ts.clone(),
                                name: choice.name.clone(),
                                add: true,
                            },
                        );
                    }
                } else if self.page == MainPage::Unreads {
                    let added = self.unreads.update(cx, |u, cx| {
                        u.toggle_reaction(&channel, &ts, &choice.name, cx)
                    });
                    if let Some(add) = added {
                        self.post_change(
                            &channel,
                            &MessageChange::React {
                                ts: ts.clone(),
                                name: choice.name.clone(),
                                add,
                            },
                        );
                    }
                } else {
                    let in_list = self.messages.read(cx).has_message(&channel, &ts);
                    if in_list {
                        self.messages.update(cx, |list, cx| {
                            list.add_reaction(&channel, &ts, &choice.name, cx)
                        });
                    }
                    let added_pin = self.add_pin_reaction(&channel, &ts, &choice.name, cx);
                    let added_search = self
                        .results
                        .update(cx, |s, cx| s.add_reaction(&channel, &ts, &choice.name, cx));
                    if !in_list
                        && (added_pin == Some(true)
                            || added_search == Some(true)
                            || (added_pin.is_none() && added_search.is_none()))
                    {
                        self.post_change(
                            &channel,
                            &MessageChange::React {
                                ts: ts.clone(),
                                name: choice.name.clone(),
                                add: true,
                            },
                        );
                    }
                }
                self.focus.focus(window, cx);
            }
            PickerTarget::ThreadMessage(ts) => {
                self.thread
                    .update(cx, |thread, cx| thread.add_reaction(&ts, &choice.name, cx));
                self.focus.focus(window, cx);
            }
        }
        let frequent = self.emoji_picker.read(cx).frequent().to_vec();
        if let Some(write) = self.bridge.remember(&FREQUENT_EMOJI, frequent.as_slice()) {
            cx.background_executor().spawn(write).detach();
        }
        if !self.fixtures.sample && !frequent.is_empty() {
            let mut map = crate::blockkit::serde_json::Map::new();
            let total = frequent.len();
            for (ix, name) in frequent.iter().take(24).enumerate() {
                map.insert(
                    name.clone(),
                    crate::blockkit::serde_json::json!((total - ix) as u64),
                );
            }
            if let Ok(encoded) = crate::blockkit::serde_json::to_string(&map) {
                self.bridge.send(WorkspaceCommand::SetUserPref {
                    name: "emoji_use".to_owned(),
                    value: encoded,
                });
            }
        }
        cx.notify();
    }

    /// Route a GIF chosen from the GIFs tab: stage it inside the active composer (matching
    /// official Slack, where clicking a GIF attaches it to the draft rather than sending).
    pub(super) fn pick_gif(
        &mut self,
        gif: &slackless_core::api::GifItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, _)) = self.picker.take() else {
            return;
        };
        self.emoji_picker
            .update(cx, |picker, cx| picker.release_gifs(window, cx));
        match target {
            PickerTarget::Composer => {
                self.composer.update(cx, |composer, cx| {
                    composer.stage_gif(gif.clone(), window, cx)
                });
            }
            PickerTarget::ThreadComposer => {
                self.thread
                    .update(cx, |thread, cx| thread.stage_gif(gif.clone(), window, cx));
            }
            PickerTarget::ThreadsComposer => {
                self.threads
                    .update(cx, |view, cx| view.stage_gif(gif.clone(), window, cx));
            }
            PickerTarget::ComposeView => {
                self.compose
                    .update(cx, |view, cx| view.stage_gif(gif.clone(), window, cx));
            }
            _ => {}
        }
        cx.notify();
    }

    /// Route a Giphy query from the GIFs tab through Slack's `/giphy` command.
    pub(super) fn run_giphy(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((target, _)) = self.picker.take() else {
            return;
        };
        self.emoji_picker
            .update(cx, |picker, cx| picker.release_gifs(window, cx));
        let trimmed = query.trim();
        if trimmed.is_empty() {
            cx.notify();
            return;
        }
        let Some(invocation) = crate::slash::parse(&format!("/giphy {trimmed}")) else {
            cx.notify();
            return;
        };
        let thread = match target {
            PickerTarget::ThreadComposer => self.thread.read(cx).open_thread(),
            PickerTarget::ThreadsComposer => self.threads.read(cx).active_thread(),
            _ => None,
        };
        self.run_slash(&invocation, thread, window, cx);
        cx.notify();
    }

    /// Like Slack, viewing a conversation with unreads marks it read up to its newest message:
    /// Slack is told (`conversations.mark`), the sidebar un-bolds it at once, and `self.fixtures`
    /// advances `last_read` so re-opening the conversation (or opening All Unreads) does not keep
    /// showing it as new/unread.
    pub(super) fn mark_read(&mut self, channel: &ChannelId, newest: Ts, cx: &mut Context<Self>) {
        let mut target_ts = newest;
        if !self.fixtures.sample {
            if let Some(counts) = self.ws.counts.get_mut(channel) {
                // If local SQLite history lags behind `client.counts.latest`, mark up to `latest`
                // so a cached pre-fetch read never sends a stale cursor and leaves the DM unread.
                if let Some(latest) = counts.latest.as_ref()
                    && *latest > target_ts
                {
                    target_ts = latest.clone();
                }
                let advances_cursor = counts
                    .last_read
                    .as_ref()
                    .is_none_or(|read| target_ts > *read);
                if !counts.is_unread() && !advances_cursor {
                    return;
                }
                counts.clear_unreads();
                counts.last_read = Some(target_ts.clone());
                if counts.latest.as_ref().is_none_or(|l| target_ts > *l) {
                    counts.latest = Some(target_ts.clone());
                }
            } else {
                self.ws.counts.insert(
                    channel.clone(),
                    ConversationCounts {
                        id: channel.clone(),
                        last_read: Some(target_ts.clone()),
                        latest: Some(target_ts.clone()),
                        ..Default::default()
                    },
                );
            }
            let record = self
                .ws
                .marked_read
                .get(channel)
                .is_none_or(|prev| target_ts > *prev);
            if record {
                self.ws
                    .marked_read
                    .insert(channel.clone(), target_ts.clone());
            }
        }
        self.ws.explicit_unread.remove(channel);
        self.bridge.send(MessagingCommand::MarkRead {
            channel: channel.clone(),
            ts: target_ts,
        });
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.mark_read(channel.clone(), cx));
        self.sync_counts_to_views(cx);
    }

    /// Mark the open conversation read if the transcript is visible, at the live bottom (not
    /// scrolled up or viewing a detached jump window), not explicitly pinned unread, and the
    /// user's preferences allow auto-marking read (`mark_read != 2`, and window focused when
    /// `no_bg_mark_read` is on).
    pub(super) fn maybe_mark_open_read(&mut self, cx: &mut Context<Self>) {
        if !self.transcript_visible(cx)
            || self.ws.explicit_unread.contains(&self.channel)
            || !self.messages.read(cx).is_at_live_bottom(cx)
        {
            return;
        }
        let (mark_read, no_bg_mark_read) = {
            let settings = self.preferences.read(cx).settings();
            (settings.mark_read, settings.no_bg_mark_read)
        };
        let allow_mark = mark_read != 2 && (!no_bg_mark_read || self.window_active);
        if !allow_mark {
            return;
        }
        let channel = self.channel.clone();
        let Some(shown_newest) = self.messages.read(cx).newest_ts() else {
            return;
        };
        let newest = self
            .ws
            .counts
            .get(&channel)
            .and_then(|c| c.latest.clone())
            .map_or(shown_newest.clone(), |latest| shown_newest.max(latest));
        self.mark_read(&channel, newest, cx);
    }

    /// Mirror a user-initiated "Mark as Unread" (`conversations.mark` backward to `ts`) into local
    /// counts, `fixtures`, and sidebar state so the conversation immediately shows unread again.
    pub(super) fn apply_local_mark_unread(
        &mut self,
        channel: &ChannelId,
        ts: Ts,
        cx: &mut Context<Self>,
    ) {
        self.ws.marked_read.remove(channel);
        self.ws.explicit_unread.insert(channel.clone());
        if !self.fixtures.sample {
            let entry =
                self.ws
                    .counts
                    .entry(channel.clone())
                    .or_insert_with(|| ConversationCounts {
                        id: channel.clone(),
                        ..Default::default()
                    });
            entry.last_read = Some(ts);
            entry.has_unreads = true;
            if self
                .fixtures
                .conversation(channel)
                .is_some_and(|c| matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim))
                && entry.effective_mentions() == 0
            {
                entry.mention_count = 1;
            }
        }
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.mark_unread(channel, cx));
        self.sync_counts_to_views(cx);
    }

    /// Advance a single thread's read cursor to `ts` (`subscriptions.thread.mark`), clear its
    /// unread badge in `ThreadsView`, and clear the sidebar's Threads indicator when caught up.
    pub(super) fn mark_thread_read(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        ts: Ts,
        clear_divider: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        self.ws.explicit_unread_threads.remove(&key);
        let already_marked = self
            .ws
            .marked_threads
            .get(&key)
            .is_some_and(|prev| *prev >= ts);
        if !already_marked {
            self.ws.marked_threads.insert(key, ts.clone());
            self.bridge.send(MessagingCommand::MarkThreadRead {
                channel: channel.clone(),
                thread_ts: thread_ts.clone(),
                ts: ts.clone(),
            });
        }
        self.threads.update(cx, |threads, cx| {
            threads.mark_thread_read(&channel, &thread_ts, Some(&ts), clear_divider, cx);
        });
        self.sync_thread_sidebar_counts(cx);
    }

    /// Move a thread's read cursor backward to `cursor` (marking messages after it unread).
    pub(super) fn mark_thread_unread(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        cursor: Ts,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        self.ws.explicit_unread_threads.insert(key.clone());
        self.ws.marked_threads.insert(key, cursor.clone());
        self.bridge.send(MessagingCommand::MarkThreadRead {
            channel: channel.clone(),
            thread_ts: thread_ts.clone(),
            ts: cursor.clone(),
        });
        self.threads.update(cx, |threads, cx| {
            threads.mark_thread_read(&channel, &thread_ts, Some(&cursor), false, cx);
        });
        let mentions = self.sidebar.read(cx).thread_mentions();
        self.sidebar
            .update(cx, |s, cx| s.set_thread_counts(true, mentions, cx));
        self.sync_badge(cx);
    }

    /// Auto-mark every currently unread card in `ThreadsView` read on Slack when the view opens,
    /// keeping the in-card `"New"` divider for the current visit while clearing badges immediately.
    pub(super) fn auto_mark_threads_view_read(&mut self, cx: &mut Context<Self>) {
        let targets = self
            .threads
            .update(cx, |threads, cx| threads.clear_all_unreads(false, cx));
        for (channel, thread_ts, ts) in targets {
            let key = (channel.clone(), thread_ts.clone());
            self.ws.explicit_unread_threads.remove(&key);
            if !self
                .ws
                .marked_threads
                .get(&key)
                .is_some_and(|prev| *prev >= ts)
            {
                self.ws.marked_threads.insert(key, ts.clone());
                self.bridge.send(MessagingCommand::MarkThreadRead {
                    channel,
                    thread_ts,
                    ts,
                });
            }
        }
        self.sidebar
            .update(cx, |s, cx| s.set_thread_counts(false, 0, cx));
        self.sync_badge(cx);
    }

    /// Explicitly mark all unread threads read (`Esc` in Threads view or "Mark all read" button).
    pub(super) fn mark_all_threads_read(&mut self, cx: &mut Context<Self>) {
        self.ws.explicit_unread_threads.clear();
        let targets = self
            .threads
            .update(cx, |threads, cx| threads.clear_all_unreads(true, cx));
        for (channel, thread_ts, ts) in targets {
            let key = (channel.clone(), thread_ts.clone());
            if !self
                .ws
                .marked_threads
                .get(&key)
                .is_some_and(|prev| *prev >= ts)
            {
                self.ws.marked_threads.insert(key, ts.clone());
                self.bridge.send(MessagingCommand::MarkThreadRead {
                    channel,
                    thread_ts,
                    ts,
                });
            }
        }
        self.sidebar
            .update(cx, |s, cx| s.set_thread_counts(false, 0, cx));
        self.sync_badge(cx);
    }

    /// Clear the sidebar's Threads unread indicator when `ThreadsView` has the remote list and
    /// no unread cards remain.
    pub(super) fn sync_thread_sidebar_counts(&mut self, cx: &mut Context<Self>) {
        let threads = self.threads.read(cx);
        if threads.is_remote() && !threads.has_unreads() {
            self.sidebar
                .update(cx, |s, cx| s.set_thread_counts(false, 0, cx));
            self.sync_badge(cx);
        }
    }

    /// Esc: mark the open conversation read up to its newest message - or, while All Unreads or
    /// Threads is open, mark its unreads read. A page that shows no conversation (Activity,
    /// Files, ...) marks nothing: the conversation behind it is not what the reader is looking at.
    /// Any open overlay blocks marking read so Escape never leaks through an overlay.
    pub(super) fn mark_open_read(&mut self, cx: &mut Context<Self>) {
        if self.picker.is_some()
            || self.remind_menu.is_some()
            || self.image_viewer.is_some()
            || self.user_menu_open
            || self.search_menu_open
        {
            return;
        }
        if self.page == MainPage::Unreads {
            if self.right_pane != RightPane::None {
                return;
            }
            self.unreads.update(cx, |view, cx| {
                view.handle_key("escape", cx);
            });
            return;
        }
        if self.page == MainPage::Threads {
            self.mark_all_threads_read(cx);
            return;
        }
        if !self.showing_transcript() {
            return;
        }
        let channel = self.channel.clone();
        let newest = self
            .messages
            .read(cx)
            .newest_ts()
            .into_iter()
            .chain(self.ws.counts.get(&channel).and_then(|c| c.latest.clone()))
            .max();
        if let Some(newest) = newest {
            self.mark_read(&channel, newest.clone(), cx);
            self.messages
                .update(cx, |list, cx| list.set_last_read(Some(newest), cx));
        }
    }

    /// Shift+Esc: Slack marks every conversation and thread read (`users.markAllRead`); the
    /// sidebar un-bolds at once and the core's fresh counts follow.
    pub(super) fn mark_all_read(&mut self, cx: &mut Context<Self>) {
        self.ws.explicit_unread_threads.clear();
        self.bridge.send(MessagingCommand::MarkAllRead);
        for (id, counts) in &mut self.ws.counts {
            counts.clear_unreads();
            if let Some(latest) = counts.latest.clone() {
                counts.last_read = Some(latest.clone());
                self.ws.marked_read.insert(id.clone(), latest);
            }
        }
        let unread = self.sidebar.read(cx).unread_ids();
        self.sidebar.update(cx, |sidebar, cx| {
            for channel in unread {
                sidebar.mark_read(channel, cx);
            }
            sidebar.set_thread_counts(false, 0, cx);
        });
        self.threads.update(cx, |threads, cx| {
            threads.clear_all_unreads(true, cx);
        });
        self.sync_counts_to_views(cx);
        if self.page == MainPage::Unreads {
            self.refresh_unreads(cx);
        }
    }

    /// Header label of a conversation in the shown workspace.
    pub(super) fn label(&self, channel: &ChannelId) -> String {
        self.fixtures
            .conversation(channel)
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| channel.to_string())
    }

    /// Header label of a conversation in `workspace` (active or parked).
    fn label_in(&self, workspace: usize, channel: &ChannelId) -> String {
        self.workspace_fixtures(workspace)
            .and_then(|fx| fx.conversation(channel).map(|c| fx.conversation_label(c)))
            .unwrap_or_else(|| channel.to_string())
    }

    /// Sync a thread reply draft to Slack (`drafts.create` / `drafts.update` / `drafts.delete`
    /// scoped to `thread_ts`) when running in live mode.
    pub(super) fn sync_thread_draft(&self, channel: ChannelId, thread_ts: Ts, text: String) {
        if !self.fixtures.sample && !thread_ts.as_str().is_empty() {
            self.bridge.send(MessagingCommand::SyncThreadDraft {
                channel,
                thread_ts,
                text,
            });
        }
    }

    /// Store the composer's text as the open conversation's draft (blank removes it).
    pub(super) fn save_draft(&mut self, cx: &mut Context<Self>) {
        if let Some((channel, thread_ts, text)) =
            self.thread.update(cx, |panel, cx| panel.save_draft(cx))
        {
            self.sync_thread_draft(channel, thread_ts, text);
        }
        let text = self.composer.read(cx).text();
        let saved = self
            .drafts
            .read(cx)
            .draft(self.workspace, &self.channel)
            .unwrap_or_default();
        if text == saved {
            return;
        }
        let text_for_cloud = text.clone();
        let entry = Entry {
            id: None,
            workspace: self.workspace,
            channel: self.channel.clone(),
            thread_ts: None,
            label: self.label(&self.channel),
            text,
            at: now_secs(),
        };
        self.drafts
            .update(cx, |drafts, cx| drafts.set_draft(entry, cx));
        let count = self.drafts.read(cx).draft_count_for(self.workspace);
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
        self.persist_drafts(cx);
        if !self.fixtures.sample {
            self.bridge.send(MessagingCommand::SyncDraft {
                channel: self.channel.clone(),
                text: text_for_cloud,
            });
        }
    }

    /// Persist the active workspace's unsent drafts into the local store off the UI thread.
    pub(super) fn persist_drafts(&self, cx: &Context<Self>) {
        self.persist_drafts_for(self.workspace, cx);
    }

    /// Persist `workspace`'s unsent drafts into that workspace's local store off the UI thread.
    pub(super) fn persist_drafts_for(&self, workspace: usize, cx: &Context<Self>) {
        let saved: Vec<SavedDraft> = self
            .drafts
            .read(cx)
            .drafts_for(workspace)
            .into_iter()
            .map(|entry| SavedDraft {
                channel: entry.channel,
                label: entry.label,
                text: entry.text,
                at: entry.at,
            })
            .collect();
        if let Some(bridge) = self.workspace_bridge(workspace)
            && let Some(write) = bridge.remember(&DRAFTS, saved.as_slice())
        {
            cx.background_executor().spawn(write).detach();
        }
    }

    /// Put the open conversation's saved draft (or nothing) in the composer.
    pub(super) fn load_draft(&mut self, cx: &mut Context<Self>) {
        let drafts = self.drafts.read(cx);
        let text = drafts
            .draft(self.workspace, &self.channel)
            .unwrap_or_default();
        let count = drafts.draft_count_for(self.workspace);
        self.composer
            .update(cx, |composer, cx| composer.load_draft(&text, cx));
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
    }
}

pub(in crate::app) struct ScheduleSpec {
    pub channel: ChannelId,
    pub thread_ts: Option<Ts>,
    pub text: String,
    pub post_at: u64,
    pub when_label: String,
}

pub(super) struct PendingSchedule {
    workspace: usize,
    spec: ScheduleSpec,
    content: MessageContent,
    entry_text: String,
}

struct ScheduledReplacement {
    original: Entry,
    content: MessageContent,
    entry_text: String,
    post_at: u64,
    toast_title: &'static str,
    toast_body: String,
}

/// Kind of an in-flight `chat.scheduleMessage` request tracked in [`App::in_flight_schedules`].
pub(super) enum InFlightScheduleKind {
    /// Regular `schedule_at` optimistic entry; `canceled` becomes `true` if the user cancels or
    /// sends it now before `Event::MessageScheduled` confirms it.
    New { canceled: bool },
    /// Schedule-first replacement for an existing confirmed scheduled message.
    Replace {
        original: Entry,
        toast_title: &'static str,
        toast_body: String,
    },
}

/// One in-flight `chat.scheduleMessage` request, kept in strict per-workspace FIFO send order.
pub(super) struct InFlightSchedule {
    pub(super) workspace: usize,
    pub(super) channel: ChannelId,
    pub(super) post_at: u64,
    pub(super) entry: Entry,
    pub(super) kind: InFlightScheduleKind,
}

/// Build outgoing [`MessageContent`] and the matching local `DraftsView` display text with
/// consistent emoticon conversion and tracking-parameter stripping so local entries match what
/// Slack stores and `set_remote_scheduled` deduplication never drifts.
fn prepare_scheduled_payload(
    raw_text: &str,
    fixtures: &Fixtures,
    cx: &gpui::App,
) -> (MessageContent, String) {
    let mut content = composer::content_of(raw_text, fixtures);
    composer::apply_outgoing_transforms(&mut content, fixtures, cx);
    let mut entry_text = raw_text.to_owned();
    if crate::preferences::display_prefs(cx).convert_emoticons {
        entry_text = composer::convert_emoticons(&entry_text);
    }
    if composer::outgoing_guard_prefs(cx).strip_tracking_params {
        entry_text = slackless_core::strip_tracking_params_in_text(&entry_text);
    }
    (content, entry_text)
}

impl App {
    /// Queue a message (in a channel or inside `thread_ts`) for delivery at unix timestamp
    /// `post_at`, recording it in Drafts & sent and posting `chat.scheduleMessage` live.
    pub(super) fn schedule_at(
        &mut self,
        spec: ScheduleSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin_workspace = self.workspace;
        let (content, entry_text) = prepare_scheduled_payload(&spec.text, &self.fixtures, cx);
        let pending_schedule = PendingSchedule {
            workspace: origin_workspace,
            spec,
            content,
            entry_text,
        };
        if composer::outgoing_guard_prefs(cx).warn_before_sending_secrets {
            let matches = slackless_core::detect_secrets(&pending_schedule.content.text);
            if !matches.is_empty() {
                self.restore_pending_schedule_guard(cx);
                let pending = Rc::new(RefCell::new(Some(pending_schedule)));
                self.ws.pending_schedule_guard = Some(Rc::clone(&pending));
                let (this_send, this_cancel) = (cx.weak_entity(), cx.weak_entity());
                composer::confirm_secret_send_dialog(
                    matches,
                    window,
                    cx,
                    {
                        let pending = Rc::clone(&pending);
                        move |window, cx| {
                            let scheduled = pending.borrow_mut().take();
                            if let Some(scheduled) = scheduled {
                                let _ = this_send.update(cx, |app, cx| {
                                    app.clear_schedule_guard_if(&pending);
                                    app.finish_schedule_at(scheduled, window, cx);
                                });
                            }
                        }
                    },
                    move |_, cx| {
                        let scheduled = pending.borrow_mut().take();
                        if let Some(scheduled) = scheduled {
                            let _ = this_cancel.update(cx, |app, cx| {
                                app.clear_schedule_guard_if(&pending);
                                app.restore_canceled_schedule(
                                    scheduled.workspace,
                                    scheduled.spec,
                                    cx,
                                );
                            });
                        }
                    },
                );
                return;
            }
        }
        self.finish_schedule_at(pending_schedule, window, cx);
    }

    fn finish_schedule_at(
        &mut self,
        pending: PendingSchedule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PendingSchedule {
            workspace: origin_workspace,
            spec:
                ScheduleSpec {
                    channel,
                    thread_ts,
                    text: _,
                    post_at,
                    when_label,
                },
            content,
            entry_text,
        } = pending;
        if origin_workspace != self.workspace && !self.rail.contains(&origin_workspace) {
            return;
        }
        let label = self.label_in(origin_workspace, &channel);
        let entry = Entry {
            id: None,
            workspace: origin_workspace,
            channel: channel.clone(),
            thread_ts: thread_ts.clone(),
            label,
            text: entry_text,
            at: post_at,
        };
        let is_sample = self
            .workspace_fixtures(origin_workspace)
            .map_or(self.fixtures.sample, |fx| fx.sample);
        if !is_sample && let Some(bridge) = self.workspace_bridge(origin_workspace) {
            bridge.send(MessagingCommand::ScheduleMessage {
                channel: channel.clone(),
                post_at,
                content,
                thread_ts,
            });
            self.in_flight_schedules.push(InFlightSchedule {
                workspace: origin_workspace,
                channel,
                post_at,
                entry: entry.clone(),
                kind: InFlightScheduleKind::New { canceled: false },
            });
        }
        self.drafts
            .update(cx, |drafts, cx| drafts.schedule(entry, cx));
        if self.workspace == origin_workspace {
            self.save_draft(cx);
        }
        cx.notify();
        // In live mode, wait for Slack's `Event::MessageScheduled` confirmation (or surface
        // `Event::Error` on rejection) instead of showing a misleading success toast up front.
        if is_sample {
            notify(
                "Message scheduled",
                format!("Sends {when_label}. See Drafts & sent."),
                window,
                cx,
            );
        }
    }

    fn restore_canceled_schedule(
        &mut self,
        origin_workspace: usize,
        spec: ScheduleSpec,
        cx: &mut Context<Self>,
    ) {
        if origin_workspace == self.workspace {
            if let Some(thread_ts) = &spec.thread_ts {
                self.thread.update(cx, |panel, cx| {
                    panel.restore_reply_draft(&spec.channel, thread_ts, &spec.text, cx);
                });
            } else {
                self.restore_composer(&spec.channel, &spec.text, None, cx);
                self.save_draft(cx);
            }
            return;
        }
        if !self.rail.contains(&origin_workspace) {
            return;
        }
        if let Some(thread_ts) = &spec.thread_ts {
            if let Some(thread) = self
                .slots
                .get(origin_workspace)
                .and_then(|slot| slot.parked.as_ref())
                .map(|parked| parked.views.thread.clone())
            {
                thread.update(cx, |panel, cx| {
                    panel.restore_reply_draft(&spec.channel, thread_ts, &spec.text, cx);
                });
            }
            let is_sample = self
                .workspace_fixtures(origin_workspace)
                .map_or(self.fixtures.sample, |fx| fx.sample);
            if !is_sample
                && !thread_ts.as_str().is_empty()
                && let Some(bridge) = self.workspace_bridge(origin_workspace)
            {
                bridge.send(MessagingCommand::SyncThreadDraft {
                    channel: spec.channel,
                    thread_ts: thread_ts.clone(),
                    text: spec.text,
                });
            }
            return;
        }
        let is_sample = self
            .workspace_fixtures(origin_workspace)
            .map_or(self.fixtures.sample, |fx| fx.sample);
        let entry = Entry {
            id: None,
            workspace: origin_workspace,
            channel: spec.channel.clone(),
            thread_ts: None,
            label: self.label_in(origin_workspace, &spec.channel),
            text: spec.text.clone(),
            at: now_secs(),
        };
        self.drafts
            .update(cx, |drafts, cx| drafts.set_draft(entry, cx));
        if let Some(sidebar) = self
            .slots
            .get(origin_workspace)
            .and_then(|slot| slot.parked.as_ref())
            .map(|parked| parked.views.sidebar.clone())
        {
            let count = self.drafts.read(cx).draft_count_for(origin_workspace);
            sidebar.update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
        }
        self.persist_drafts_for(origin_workspace, cx);
        if !is_sample && let Some(bridge) = self.workspace_bridge(origin_workspace) {
            bridge.send(MessagingCommand::SyncDraft {
                channel: spec.channel,
                text: spec.text,
            });
        }
    }

    /// Handle `DraftsEvent::CancelScheduled`: delete a confirmed scheduled message on Slack, or
    /// mark the matching in-flight optimistic `New` schedule as canceled so its late
    /// `Event::MessageScheduled` confirmation deletes it in strict FIFO order.
    pub(super) fn cancel_scheduled(&mut self, entry: &Entry) {
        if let Some(id) = entry.id.clone() {
            if let Some(bridge) = self.workspace_bridge(entry.workspace) {
                bridge.send(MessagingCommand::DeleteScheduledMessage {
                    channel: entry.channel.clone(),
                    scheduled_message_id: id,
                });
            }
        } else {
            self.mark_in_flight_schedule_canceled(entry);
        }
    }

    fn mark_in_flight_schedule_canceled(&mut self, entry: &Entry) {
        let pos = self
            .in_flight_schedules
            .iter()
            .position(|p| {
                matches!(p.kind, InFlightScheduleKind::New { canceled: false })
                    && p.workspace == entry.workspace
                    && p.channel == entry.channel
                    && p.post_at == entry.at
                    && p.entry.thread_ts == entry.thread_ts
                    && p.entry.text == entry.text
            })
            .or_else(|| {
                self.in_flight_schedules.iter().position(|p| {
                    matches!(p.kind, InFlightScheduleKind::New { canceled: false })
                        && p.workspace == entry.workspace
                        && p.channel == entry.channel
                        && p.post_at == entry.at
                })
            });
        if let Some(pos) = pos
            && let InFlightScheduleKind::New { canceled } = &mut self.in_flight_schedules[pos].kind
        {
            *canceled = true;
        }
    }

    fn has_pending_replacement_for(&self, entry: &Entry) -> bool {
        self.in_flight_schedules.iter().any(|p| {
            let InFlightScheduleKind::Replace { original, .. } = &p.kind else {
                return false;
            };
            p.workspace == entry.workspace
                && p.channel == entry.channel
                && ((entry.id.is_some() && original.id == entry.id)
                    || (original.at == entry.at
                        && original.thread_ts == entry.thread_ts
                        && original.text == entry.text))
        })
    }

    fn is_scheduled_entry_in_flight(&self, entry: &Entry) -> bool {
        let is_sample = self
            .workspace_fixtures(entry.workspace)
            .map_or(self.fixtures.sample, |fx| fx.sample);
        if is_sample {
            return false;
        }
        entry.id.is_none() || self.has_pending_replacement_for(entry)
    }

    /// Open a focused dialog to edit a pending scheduled message's text, running secret
    /// detection and outgoing transforms on save before scheduling the updated text at the same
    /// `entry.at` on `entry.workspace` and deleting the old message once Slack confirms it.
    pub(super) fn edit_scheduled_message(
        &mut self,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_scheduled_entry_in_flight(&entry) {
            notify(
                "Still scheduling",
                "Still scheduling \u{2014} try again in a moment",
                window,
                cx,
            );
            return;
        }
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Edit scheduled message")
                .auto_grow(3, 8)
        });
        input.update(cx, |state, cx| {
            state.set_value(entry.text.clone(), window, cx);
            let end = state.text().len();
            state.set_selected_range(end..end, cx);
        });
        let initial_focus = input.read(cx).focus_handle(cx);
        let subtitle = format!(
            "{} \u{b7} sends {}",
            entry.label,
            crate::drafts::when_label(entry.at, now_secs())
        );
        let this = cx.weak_entity();
        crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, cx| {
            let theme = cx.theme();
            let (muted, bg) = (theme.muted_foreground, theme.background);
            let input_save = input.clone();
            let entry_save = entry.clone();
            let this_save = this.clone();
            dialog.title("Edit scheduled message").w(px(460.)).child(
                v_flex()
                    .gap_3()
                    .p_4()
                    .child(div().text_xs().text_color(muted).child(subtitle.clone()))
                    .child(crate::ui::forms::text_input_box(&input, true, cx).bg(bg))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                preferences::form_button(
                                    Button::new("sched-edit-cancel").outline().label("Cancel"),
                                    cx,
                                )
                                .debug_selector(|| "sched-edit-cancel".to_owned())
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                preferences::form_button(
                                    Button::new("sched-edit-save").primary().label("Save"),
                                    cx,
                                )
                                .debug_selector(|| "sched-edit-save".to_owned())
                                .on_click(move |_, window, cx| {
                                    let text = input_save.read(cx).value().trim().to_owned();
                                    if text.is_empty() {
                                        return;
                                    }
                                    window.close_dialog(cx);
                                    let _ = this_save.update(cx, |app, cx| {
                                        app.commit_edit_scheduled_message(
                                            entry_save.clone(),
                                            text,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                            ),
                    ),
            )
        });
    }

    fn commit_edit_scheduled_message(
        &mut self,
        entry: Entry,
        new_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin_workspace = entry.workspace;
        if origin_workspace != self.workspace && !self.rail.contains(&origin_workspace) {
            return;
        }
        if !self.drafts.read(cx).has_matching_scheduled(&entry) {
            notify(
                "Scheduled message unavailable",
                "That scheduled message is no longer pending.",
                window,
                cx,
            );
            return;
        }
        if entry.at <= now_secs() {
            notify(
                "Scheduled time has passed",
                "Scheduled time has passed \u{2014} reschedule this message instead.",
                window,
                cx,
            );
            return;
        }
        let fixtures = self
            .workspace_fixtures(origin_workspace)
            .unwrap_or_else(|| self.fixtures.clone());
        let (content, entry_text) = prepare_scheduled_payload(&new_text, &fixtures, cx);
        let post_at = entry.at;
        let replacement = ScheduledReplacement {
            original: entry,
            content,
            entry_text,
            post_at,
            toast_title: "Scheduled message updated",
            toast_body: format!(
                "Sends {}. See Drafts & sent.",
                crate::drafts::when_label(post_at, now_secs())
            ),
        };
        if composer::outgoing_guard_prefs(cx).warn_before_sending_secrets {
            let matches = slackless_core::detect_secrets(&replacement.content.text);
            if !matches.is_empty() {
                let pending = Rc::new(RefCell::new(Some(replacement)));
                let this_send = cx.weak_entity();
                composer::confirm_secret_send_dialog(
                    matches,
                    window,
                    cx,
                    {
                        let pending = Rc::clone(&pending);
                        move |window, cx| {
                            if let Some(rep) = pending.borrow_mut().take() {
                                let _ = this_send.update(cx, |app, cx| {
                                    app.finish_replace_scheduled(rep, window, cx);
                                });
                            }
                        }
                    },
                    move |_, _| {
                        // Canceled secret confirmation: drop pending edit and leave the original
                        // scheduled entry intact in DraftsView and on Slack.
                        let _ = pending.borrow_mut().take();
                    },
                );
                return;
            }
        }
        self.finish_replace_scheduled(replacement, window, cx);
    }

    /// Open the custom schedule datetime picker to move a pending scheduled message to a new
    /// future delivery time, scheduling the replacement first and deleting the old scheduled
    /// message on `entry.workspace` once Slack confirms it.
    pub(super) fn reschedule_scheduled_message(
        &mut self,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_scheduled_entry_in_flight(&entry) {
            notify(
                "Still scheduling",
                "Still scheduling \u{2014} try again in a moment",
                window,
                cx,
            );
            return;
        }
        let this = cx.weak_entity();
        crate::later::open_custom_datetime_dialog(
            "Reschedule message",
            "Choose a local date (YYYY-MM-DD) and 24-hour time (HH:MM) in the future.",
            "Reschedule",
            window,
            cx,
            move |new_post_at, ds, ts, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    app.commit_reschedule_scheduled_message(
                        entry.clone(),
                        new_post_at,
                        format!("on {ds} at {ts}"),
                        window,
                        cx,
                    );
                });
            },
        );
    }

    fn commit_reschedule_scheduled_message(
        &mut self,
        entry: Entry,
        new_post_at: u64,
        when_label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin_workspace = entry.workspace;
        if origin_workspace != self.workspace && !self.rail.contains(&origin_workspace) {
            return;
        }
        if !self.drafts.read(cx).has_matching_scheduled(&entry) {
            notify(
                "Scheduled message unavailable",
                "That scheduled message is no longer pending.",
                window,
                cx,
            );
            return;
        }
        let fixtures = self
            .workspace_fixtures(origin_workspace)
            .unwrap_or_else(|| self.fixtures.clone());
        let (content, entry_text) = prepare_scheduled_payload(&entry.text, &fixtures, cx);
        self.finish_replace_scheduled(
            ScheduledReplacement {
                original: entry,
                content,
                entry_text,
                post_at: new_post_at,
                toast_title: "Message rescheduled",
                toast_body: format!("Sends {when_label}. See Drafts & sent."),
            },
            window,
            cx,
        );
    }

    fn finish_replace_scheduled(
        &mut self,
        rep: ScheduledReplacement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ScheduledReplacement {
            original,
            content,
            entry_text,
            post_at,
            toast_title,
            toast_body,
        } = rep;
        let origin_workspace = original.workspace;
        if origin_workspace != self.workspace && !self.rail.contains(&origin_workspace) {
            return;
        }
        if !self.drafts.read(cx).has_matching_scheduled(&original) {
            notify(
                "Scheduled message unavailable",
                "That scheduled message is no longer pending.",
                window,
                cx,
            );
            return;
        }
        if post_at <= now_secs() {
            notify(
                "Scheduled time has passed",
                "Scheduled time has passed \u{2014} reschedule this message instead.",
                window,
                cx,
            );
            return;
        }
        let label = if original.label.is_empty() {
            self.label_in(origin_workspace, &original.channel)
        } else {
            original.label.clone()
        };
        let replacement = Entry {
            id: None,
            workspace: origin_workspace,
            channel: original.channel.clone(),
            thread_ts: original.thread_ts.clone(),
            label,
            text: entry_text,
            at: post_at,
        };
        let is_sample = self
            .workspace_fixtures(origin_workspace)
            .map_or(self.fixtures.sample, |fx| fx.sample);
        if is_sample {
            let removed = self.drafts.update(cx, |drafts, cx| {
                drafts.replace_scheduled_entry(&original, replacement, cx)
            });
            if removed.is_none() {
                notify(
                    "Scheduled message unavailable",
                    "That scheduled message is no longer pending.",
                    window,
                    cx,
                );
                return;
            }
            cx.notify();
            notify(toast_title, toast_body, window, cx);
            return;
        }
        if original.id.is_none() || self.has_pending_replacement_for(&original) {
            notify(
                "Still scheduling",
                "Still scheduling \u{2014} try again in a moment",
                window,
                cx,
            );
            return;
        }
        let Some(bridge) = self.workspace_bridge(origin_workspace) else {
            return;
        };
        // Schedule-first, delete-on-confirm: keep `original` intact in `DraftsView` and on Slack
        // until `Event::MessageScheduled` confirms the replacement, so a failed `chat.scheduleMessage`
        // can never lose the user's original scheduled message.
        let channel = original.channel.clone();
        bridge.send(MessagingCommand::ScheduleMessage {
            channel: channel.clone(),
            post_at,
            content,
            thread_ts: original.thread_ts.clone(),
        });
        self.in_flight_schedules.push(InFlightSchedule {
            workspace: origin_workspace,
            channel,
            post_at,
            entry: replacement,
            kind: InFlightScheduleKind::Replace {
                original,
                toast_title,
                toast_body,
            },
        });
        cx.notify();
    }

    /// Handle `Event::MessageScheduled` for either the active or a background workspace in strict
    /// per-workspace FIFO order across regular schedules, canceled optimistic schedules, and
    /// schedule-first Edit/Reschedule replacements.
    pub(in crate::app) fn on_message_scheduled(
        &mut self,
        ws_index: usize,
        channel: &ChannelId,
        scheduled_message_id: &str,
        post_at: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_active = ws_index == self.workspace;
        if let Some(pos) = self
            .in_flight_schedules
            .iter()
            .position(|p| p.workspace == ws_index && p.channel == *channel && p.post_at == post_at)
        {
            let pending = self.in_flight_schedules.remove(pos);
            match pending.kind {
                InFlightScheduleKind::New { canceled: true } => {
                    self.drafts.update(cx, |drafts, _| {
                        drafts.discard_canceled_optimistic(ws_index, channel, post_at);
                    });
                    if let Some(bridge) = self.workspace_bridge(ws_index) {
                        bridge.send(MessagingCommand::DeleteScheduledMessage {
                            channel: channel.clone(),
                            scheduled_message_id: scheduled_message_id.to_owned(),
                        });
                    }
                    cx.notify();
                    return;
                }
                InFlightScheduleKind::New { canceled: false } => {
                    let confirmed = self.drafts.update(cx, |drafts, cx| {
                        drafts.confirm_optimistic_entry(
                            &pending.entry,
                            scheduled_message_id.to_owned(),
                            cx,
                        )
                    });
                    if !confirmed
                        && let Some(guard) = self.ws.pending_send_guard.as_ref()
                        && let Ok(mut slot) = guard.try_borrow_mut()
                        && let Some(msg) = slot.as_mut()
                        && let OutgoingOrigin::Scheduled(entry) = &mut msg.origin
                        && entry.id.is_none()
                        && entry.workspace == ws_index
                        && entry.channel == *channel
                        && entry.at == post_at
                    {
                        entry.id = Some(scheduled_message_id.to_owned());
                        self.drafts.update(cx, |drafts, _| {
                            drafts.discard_canceled_optimistic(ws_index, channel, post_at);
                        });
                    }
                    if confirmed && is_active {
                        notify(
                            "Message scheduled",
                            format!("Sends {}.", crate::drafts::when_label(post_at, now_secs())),
                            window,
                            cx,
                        );
                    }
                    cx.notify();
                    return;
                }
                InFlightScheduleKind::Replace {
                    original,
                    toast_title,
                    toast_body,
                } => {
                    let mut confirmed = pending.entry;
                    confirmed.id = Some(scheduled_message_id.to_owned());
                    let removed = self.drafts.update(cx, |drafts, cx| {
                        let removed = drafts.take_matching_scheduled(
                            original.workspace,
                            &original.channel,
                            original.at,
                            original.id.as_deref(),
                            original.thread_ts.as_ref(),
                            &original.text,
                            cx,
                        );
                        if removed.is_some() {
                            drafts.schedule(confirmed, cx);
                        }
                        removed
                    });
                    if let Some(removed) = removed {
                        if let Some(old_id) = removed.id.or(original.id)
                            && let Some(bridge) = self.workspace_bridge(ws_index)
                        {
                            bridge.send(MessagingCommand::DeleteScheduledMessage {
                                channel: original.channel,
                                scheduled_message_id: old_id,
                            });
                        }
                        notify(toast_title, toast_body, window, cx);
                    } else if let Some(bridge) = self.workspace_bridge(ws_index) {
                        // Original was canceled or sent-now while the replacement was in flight:
                        // do not resurrect it in `DraftsView`, and delete the orphaned replacement
                        // on Slack immediately.
                        bridge.send(MessagingCommand::DeleteScheduledMessage {
                            channel: channel.clone(),
                            scheduled_message_id: scheduled_message_id.to_owned(),
                        });
                    }
                    cx.notify();
                    return;
                }
            }
        }
        // Fallback for callers that scheduled directly into `DraftsView` without going through
        // `App::schedule_at` / `finish_replace_scheduled`.
        let consumed_canceled = self.drafts.update(cx, |drafts, cx| {
            drafts.consume_canceled_optimistic(ws_index, channel, post_at, scheduled_message_id, cx)
        });
        if consumed_canceled {
            cx.notify();
            return;
        }
        self.drafts.update(cx, |drafts, cx| {
            drafts.confirm_scheduled(
                ws_index,
                channel,
                post_at,
                scheduled_message_id.to_owned(),
                cx,
            );
        });
        if is_active {
            notify(
                "Message scheduled",
                format!("Sends {}.", crate::drafts::when_label(post_at, now_secs())),
                window,
                cx,
            );
        }
        cx.notify();
    }

    /// Handle a `chat.scheduleMessage:` error for `ws_index`: pop ONLY the oldest in-flight
    /// schedule request (FIFO) for `ws_index`, dropping only that failed optimistic entry (or
    /// leaving `original` intact if it was a replacement) without clobbering concurrently
    /// in-flight schedules or replacements. Returns `true` if the failed request was a
    /// schedule-first replacement.
    pub(in crate::app) fn on_schedule_message_error(
        &mut self,
        ws_index: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(pos) = self
            .in_flight_schedules
            .iter()
            .position(|p| p.workspace == ws_index)
        {
            let pending = self.in_flight_schedules.remove(pos);
            match pending.kind {
                InFlightScheduleKind::New { canceled: false } => {
                    self.drafts.update(cx, |drafts, cx| {
                        drafts.drop_one_pending_scheduled(&pending.entry, cx);
                    });
                    false
                }
                InFlightScheduleKind::New { canceled: true } => {
                    self.drafts.update(cx, |drafts, _| {
                        drafts.discard_canceled_optimistic(
                            ws_index,
                            &pending.channel,
                            pending.post_at,
                        );
                    });
                    false
                }
                InFlightScheduleKind::Replace { .. } => true,
            }
        } else {
            self.drafts
                .update(cx, |drafts, cx| drafts.drop_pending_scheduled(ws_index, cx));
            false
        }
    }

    /// Deliver a scheduled message now, through the send pipeline in its own workspace.
    /// Deleting the scheduled copy on Slack is deferred until `dispatch` so canceling a secret
    /// or `@channel` guard keeps the scheduled message intact.
    pub(super) fn deliver(&mut self, entry: Entry, window: &mut Window, cx: &mut Context<Self>) {
        if entry.workspace != self.workspace {
            self.switch_workspace(entry.workspace, window, cx);
        }
        let label = entry.label.clone();
        // A scheduled message is kept as its draft text; it posts as the draft would have.
        let msg = OutgoingMessage {
            workspace: entry.workspace,
            channel: entry.channel.clone(),
            thread_ts: entry.thread_ts.clone(),
            broadcast: false,
            content: composer::content_of(&entry.text, &self.fixtures),
            files: None,
            origin: OutgoingOrigin::Scheduled(Box::new(entry)),
        };
        if self.submit(msg, window, cx) {
            notify("Message sent", format!("Delivered to {label}"), window, cx);
        }
    }
}

/// Where an [`OutgoingMessage`] originated, so cancelling a send guard restores the right
/// composer (and rolls back any optimistic thread echo) without clobbering unrelated state.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum OutgoingOrigin {
    #[default]
    MainComposer,
    ThreadPanel,
    ThreadsView,
    Edit {
        ts: Ts,
        previous: Option<Box<Message>>,
    },
    Scheduled(Box<Entry>),
    UnreadsReply,
    External,
}

/// A message on its way out, with the target captured when it was submitted: a channel or
/// workspace switch while a confirmation dialog is open cannot redirect it.
#[derive(Clone)]
pub(super) struct OutgoingMessage {
    pub workspace: usize,
    pub channel: ChannelId,
    /// `Some` for a thread reply, which `broadcast` then also posts to the channel.
    pub thread_ts: Option<Ts>,
    pub broadcast: bool,
    pub content: MessageContent,
    /// Staged files the message uploads with (`None` for a plain message), shared so a held
    /// confirmation does not copy them.
    pub files: Option<Rc<Vec<composer::PendingAttachment>>>,
    pub origin: OutgoingOrigin,
}

/// The surface a message-level action was triggered from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageSurface {
    Unreads,
    Threads,
    Pins,
    Search,
}

/// The message a list-surface action names: its surface, conversation, and the card a Threads
/// row belongs to.
pub(crate) struct MessageTarget {
    pub surface: MessageSurface,
    pub channel: ChannelId,
    pub thread_ts: Option<Ts>,
}

/// A New-message send waiting for [`ChannelCommand::OpenDm`] to open the DM with `users`.
pub(super) struct PendingDm {
    pub(super) users: Vec<UserId>,
    pub(super) content: Option<MessageContent>,
    pub(super) files: Vec<crate::composer::PendingAttachment>,
}

/// One candidate target when disambiguating a duplicate slash command (`F-COLLAB-686`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlashCandidate {
    pub app_id: Option<String>,
    pub provider_label: String,
    pub usage: String,
    pub description: String,
    pub is_builtin: bool,
}

/// Collect all distinct command targets (built-in + workspace apps) matching `invocation.name`
/// for duplicate slash-command disambiguation (`F-COLLAB-686`).
pub(crate) fn matching_slash_candidates(
    invocation: &Invocation,
    app_commands: &[slackless_core::api::AppCommand],
) -> Vec<SlashCandidate> {
    let mut out = Vec::new();
    if let Some(builtin) = invocation.command {
        out.push(SlashCandidate {
            app_id: None,
            provider_label: "Slackless Built-in".to_owned(),
            usage: builtin.usage.to_owned(),
            description: builtin.description.to_owned(),
            is_builtin: true,
        });
    }
    let mut seen = std::collections::HashSet::new();
    for cmd in app_commands {
        if !cmd.name.eq_ignore_ascii_case(&invocation.name) {
            continue;
        }
        let key = (
            cmd.app_id.clone().unwrap_or_default(),
            cmd.app_name
                .clone()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        );
        if !seen.insert(key) {
            continue;
        }
        let provider_label = cmd
            .app_name
            .clone()
            .or_else(|| cmd.app_id.as_ref().map(|id| format!("App ({id})")))
            .unwrap_or_else(|| "Workspace app".to_owned());
        out.push(SlashCandidate {
            app_id: cmd.app_id.clone(),
            provider_label,
            usage: cmd.usage.clone(),
            description: cmd.description.clone(),
            is_builtin: false,
        });
    }
    out
}

/// Minimum member count that triggers Slack's `@channel`/`@here`/`@everyone` confirmation dialog.
pub(crate) const BROADCAST_WARN_THRESHOLD: usize = 6;
/// Enterprise Grid large-channel broadcast limit threshold (`F-COLLAB-1248`).
pub(crate) const ENTERPRISE_BROADCAST_LIMIT: usize = 10_000;

/// Permission & large-channel evaluation for a `@channel` / `@here` / `@everyone` mention
/// (`F-COLLAB-1248`, `F-COLLAB-1249`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BroadcastGuard {
    pub title: String,
    pub body: String,
    pub member_count: usize,
    pub is_large_enterprise: bool,
    /// Whether this broadcast is restricted for the signed-in user (non-admins in restricted or
    /// large enterprise channels).
    pub is_restricted: bool,
    pub restriction_note: Option<String>,
}

/// Inspect channel properties (and optional `conversations.listPrefs`) for restricted
/// `@channel`/`@here`/`@everyone` permissions (`F-COLLAB-1249`).
pub(crate) fn is_broadcast_restricted_with_prefs(
    conversation: &Conversation,
    prefs: Option<&slackless_core::types::ChannelPrefs>,
) -> bool {
    if let Some(enabled) = prefs.and_then(|p| p.enable_at_channel) {
        return !enabled;
    }
    let prop = |key: &str| -> Option<&serde_json::Value> {
        conversation
            .properties
            .as_ref()
            .and_then(|p| p.extra.get(key))
            .or_else(|| {
                conversation
                    .extra
                    .get("properties")
                    .and_then(|p| p.get(key))
            })
    };
    let at_channel_restricted = prop("at_channel_restricted")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let can_broadcast_false =
        prop("can_broadcast").and_then(serde_json::Value::as_bool) == Some(false);
    let broadcast_restricted_to = prop("broadcast_restricted_to").is_some_and(|v| !v.is_null());
    let posting_restricted_to = prop("posting_restricted_to").is_some_and(|v| !v.is_null());
    at_channel_restricted
        || can_broadcast_false
        || broadcast_restricted_to
        || posting_restricted_to
        || conversation.is_org_mandatory
}

/// Inspect channel properties for restricted `@channel`/`@here`/`@everyone` permissions
/// (`F-COLLAB-1249`).
pub(crate) fn is_broadcast_restricted(conversation: &Conversation) -> bool {
    is_broadcast_restricted_with_prefs(conversation, None)
}

/// Human-readable `@channel / @here` permission line for Channel Details -> About -> Permissions
/// (`F-COLLAB-1248`, `F-COLLAB-1249`).
pub(crate) fn mention_permission_summary(
    conversation: &Conversation,
    member_count: usize,
) -> String {
    if conversation.is_archived {
        return "@channel / @here mentions are disabled in archived channels.".to_owned();
    }
    if is_broadcast_restricted(conversation) {
        return "Broadcast mentions (@channel / @here / @everyone) are restricted to Channel Managers & Workspace Admins.".to_owned();
    }
    if member_count >= ENTERPRISE_BROADCAST_LIMIT {
        return format!(
            "Large channel ({member_count} members) \u{b7} @channel / @here mentions require confirmation and may be restricted by Enterprise policy."
        );
    }
    if conversation.is_general {
        return "Default channel \u{b7} @everyone and @channel notify all workspace members (confirmation shown).".to_owned();
    }
    "Everyone in this channel can use @channel and @here mentions.".to_owned()
}

/// Short badge shown on `@channel`/`@here`/`@everyone` rows in the composer's `@` autocomplete
/// (`F-COLLAB-1248`, `F-COLLAB-1249`).
pub(crate) fn broadcast_autocomplete_hint(
    conversation: &Conversation,
    member_count: usize,
) -> Option<String> {
    if is_broadcast_restricted(conversation) {
        return Some("Restricted".to_owned());
    }
    if member_count >= ENTERPRISE_BROADCAST_LIMIT {
        return Some(format!("{member_count} members \u{b7} Limit"));
    }
    if member_count >= BROADCAST_WARN_THRESHOLD {
        return Some(format!("{member_count} members"));
    }
    None
}

/// The `@channel` confirmation `content` needs in `channel` (`F-CORE-083`), if any, for the main
/// window and popped-out composers alike. `fresh_members`: a member count newer than the
/// snapshot's (`conversations.info`); `is_channel_manager`: whether the signed-in user manages
/// `channel` (`Event::ChannelManagers`); `prefs`: optional `conversations.listPrefs` response.
pub(crate) fn broadcast_guard(
    content: &MessageContent,
    fixtures: &Fixtures,
    channel: &ChannelId,
    fresh_members: Option<u32>,
    is_channel_manager: bool,
    prefs: Option<&slackless_core::types::ChannelPrefs>,
) -> Option<BroadcastGuard> {
    let range = broadcast_kind(content)?;
    let conv = fixtures.conversation(channel)?;
    let members = (fresh_members.or(conv.num_members)).map_or(conv.members.len(), |n| {
        usize::try_from(n).unwrap_or(usize::MAX)
    });
    evaluate_broadcast_guard(
        &range,
        conv,
        members,
        fixtures.user(&fixtures.self_user),
        is_channel_manager,
        prefs,
    )
}

/// Ask before `guard`'s broadcast goes out: "Send" runs `on_send`, "Cancel" `on_cancel`.
pub(crate) fn confirm_broadcast(
    guard: BroadcastGuard,
    on_send: impl Fn(&mut Window, &mut gpui::App) + 'static,
    on_cancel: impl Fn(&mut Window, &mut gpui::App) + 'static,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    let (on_send, on_cancel) = (Rc::new(on_send), Rc::new(on_cancel));
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let (muted, warning, border, card_bg) = (
            theme.muted_foreground,
            theme.warning,
            theme.border,
            theme.secondary.opacity(0.4),
        );
        let (on_send, on_cancel, on_cancel_close) =
            (on_send.clone(), on_cancel.clone(), on_cancel.clone());
        let count_badge = if guard.is_large_enterprise {
            format!(
                "{} members \u{b7} Large Enterprise channel",
                guard.member_count
            )
        } else if guard.member_count > 0 {
            format!(
                "{} {}",
                guard.member_count,
                if guard.member_count == 1 {
                    "member"
                } else {
                    "members"
                }
            )
        } else {
            "Channel broadcast".to_owned()
        };
        dialog
            .title(guard.title.clone())
            .w(px(480.))
            .on_close(move |_, window, cx| on_cancel_close(window, cx))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(border)
                                    .bg(card_bg)
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(
                                        Icon::new(IconName::Users).size(px(12.)).text_color(muted),
                                    )
                                    .child(count_badge),
                            )
                            .when(guard.is_restricted, |row| {
                                row.child(
                                    h_flex()
                                        .items_center()
                                        .gap_1()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(warning.opacity(0.45))
                                        .bg(warning.opacity(0.14))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(warning)
                                        .child(
                                            Icon::new(IconName::TriangleAlert)
                                                .size(px(12.))
                                                .text_color(warning),
                                        )
                                        .child("Restricted mention"),
                                )
                            }),
                    )
                    .child(div().text_sm().text_color(muted).child(guard.body.clone()))
                    .when_some(guard.restriction_note.clone(), |col, note| {
                        col.child(
                            h_flex()
                                .items_start()
                                .gap_2()
                                .p_2p5()
                                .rounded_md()
                                .border_1()
                                .border_color(warning.opacity(0.4))
                                .bg(warning.opacity(0.1))
                                .text_xs()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(14.))
                                        .text_color(warning),
                                )
                                .child(div().flex_1().min_w_0().child(note)),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .pt_1()
                            .child(
                                preferences::form_button(
                                    Button::new("broadcast-cancel").outline().label("Cancel"),
                                    cx,
                                )
                                .debug_selector(|| "broadcast-cancel".into())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    on_cancel(window, cx);
                                }),
                            )
                            .child(
                                preferences::form_button(
                                    if guard.is_restricted {
                                        Button::new("broadcast-send").danger().label("Send anyway")
                                    } else {
                                        Button::new("broadcast-send").primary().label("Send")
                                    },
                                    cx,
                                )
                                .debug_selector(|| "broadcast-send".into())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    on_send(window, cx);
                                }),
                            ),
                    ),
            )
    });
}

/// Evaluate whether sending `range` in `conversation` requires a confirmation / restricted-mention
/// warning dialog (`F-COLLAB-1248`, `F-COLLAB-1249`). Returns `None` when no guard is needed.
pub(crate) fn evaluate_broadcast_guard(
    range: &BroadcastRange,
    conversation: &Conversation,
    member_count: usize,
    current_user: Option<&slackless_core::types::User>,
    is_channel_manager: bool,
    prefs: Option<&slackless_core::types::ChannelPrefs>,
) -> Option<BroadcastGuard> {
    let is_channel = matches!(
        conversation.kind(),
        ConversationKind::PublicChannel | ConversationKind::PrivateChannel
    );
    if !is_channel {
        return None;
    }
    let restricted_channel = is_broadcast_restricted_with_prefs(conversation, prefs);
    let is_large_enterprise = member_count >= ENTERPRISE_BROADCAST_LIMIT;
    let is_admin_or_owner = current_user.is_some_and(|u| u.is_admin || u.is_owner);
    let is_privileged = is_admin_or_owner || is_channel_manager;
    let restricted_for_user = (restricted_channel || is_large_enterprise) && !is_privileged;

    if member_count < BROADCAST_WARN_THRESHOLD && !restricted_channel {
        return None;
    }
    let channel_name = conversation
        .name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(conversation.id.as_str());
    let title = match range {
        BroadcastRange::Here => format!("Notify active members in #{channel_name}?"),
        _ => format!("Notify everyone in #{channel_name}?"),
    };
    let count_phrase = if member_count > 0 {
        format!(
            "{member_count} {}",
            if member_count == 1 {
                "person"
            } else {
                "people"
            }
        )
    } else {
        "everyone".to_owned()
    };
    let body = format!(
        "By using @{range}, you\u{2019}re about to notify {count_phrase} in #{channel_name}. Are you sure you want to continue?"
    );
    let restriction_note = if is_large_enterprise {
        Some(if is_privileged {
            format!(
                "Large Enterprise channel ({member_count} members): broadcast mentions reach the entire channel."
            )
        } else {
            format!(
                "Enterprise large-channel mention limit ({member_count} members): @{range} is restricted to Workspace Admins and Channel Managers. Slack may block or suppress this notification."
            )
        })
    } else if restricted_channel {
        Some(if is_admin_or_owner {
            "Restricted mention permissions are active in this channel; you can notify as a Workspace Admin.".to_owned()
        } else if is_channel_manager {
            "Restricted mention permissions are active in this channel; you can notify as a Channel Manager.".to_owned()
        } else {
            format!(
                "Restricted mentions: only Workspace Admins or Channel Managers can notify @{range} in #{channel_name}. Slack may block or suppress this notification."
            )
        })
    } else {
        None
    };

    Some(BroadcastGuard {
        title,
        body,
        member_count,
        is_large_enterprise,
        is_restricted: restricted_for_user,
        restriction_note,
    })
}

impl App {
    /// Dispatch a slash command typed in the main composer, or in the reply composer of
    /// `thread`. Live mode hands `/giphy` and commands slackless does not know to Slack
    /// (`chat.command`; the result arrives on the websocket). When multiple apps (or a built-in
    /// and an app) register the same `/command` and the user did not already pick one in
    /// autocomplete, opens the disambiguation picker dialog (`F-COLLAB-686`).
    pub(super) fn run_slash(
        &mut self,
        invocation: &Invocation,
        thread: Option<(ChannelId, Ts)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if invocation.app_id.is_none() && invocation.app_name.is_none() && !invocation.force_builtin
        {
            let candidates = matching_slash_candidates(invocation, &self.fixtures.app_commands);
            if candidates.len() > 1 {
                self.open_slash_disambiguation_dialog(
                    invocation.clone(),
                    candidates,
                    thread,
                    window,
                    cx,
                );
                return;
            }
        }
        let is_local_builtin = invocation.command.is_some_and(|command| {
            matches!(
                command.kind,
                SlashKind::Shrug | SlashKind::Away | SlashKind::Status | SlashKind::Dnd
            )
        });
        let remote = (!invocation.force_builtin
            && (invocation.app_id.is_some() || invocation.app_name.is_some()))
            || !is_local_builtin;
        if remote && !self.fixtures.sample {
            let (channel, thread_ts) = match thread {
                Some((channel, thread_ts)) => (channel, Some(thread_ts)),
                None => (self.channel.clone(), None),
            };
            self.bridge.send(MessagingCommand::RunCommand {
                channel,
                command: format!("/{}", invocation.name),
                args: invocation.args.clone(),
                thread_ts,
                app_id: if invocation.force_builtin {
                    None
                } else {
                    invocation.app_id.clone()
                },
            });
            return;
        }
        // In fixture mode, if an explicit workspace app command matches, surface a clean preview.
        if remote && self.fixtures.sample {
            let matched_app = self
                .fixtures
                .app_commands
                .iter()
                .find(|c| {
                    c.name.eq_ignore_ascii_case(&invocation.name)
                        && (invocation.app_id.is_none() || c.app_id == invocation.app_id)
                })
                .cloned();
            if let Some(app_cmd) = matched_app {
                let via = invocation
                    .app_name
                    .as_deref()
                    .or(app_cmd.app_name.as_deref())
                    .unwrap_or("App");
                let summary = if invocation.args.is_empty() {
                    format!("Ran /{} via {via}.", invocation.name)
                } else {
                    format!("Ran /{} {} via {via}.", invocation.name, invocation.args)
                };
                let (channel, thread_ts) = match thread {
                    Some((channel, thread_ts)) => (channel, Some(thread_ts)),
                    None => (self.channel.clone(), None),
                };
                let mut eph = self
                    .fixtures
                    .local_message(&channel, summary.clone(), thread_ts);
                eph.user = None;
                eph.username = Some(via.to_owned());
                eph.is_ephemeral = true;
                self.messages
                    .update(cx, |list, cx| list.append(channel, eph, cx));
                notify(
                    &format!("/{} ({via})", invocation.name),
                    summary,
                    window,
                    cx,
                );
                return;
            }
        }
        let Some(command) = invocation.command else {
            let (title, detail) =
                crate::slash::format_command_error(&invocation.name, "unknown_command");
            notify(&title, detail, window, cx);
            return;
        };
        match command.kind {
            SlashKind::Shrug => {
                let text = crate::composer::format_shrug(&invocation.args);
                let content = composer::content_of(&text, &self.fixtures);
                self.send(content, window, cx);
            }
            SlashKind::Away => {
                self.ws.self_state.away = !self.ws.self_state.away;
                if !self.fixtures.sample {
                    self.bridge.send(WorkspaceCommand::SetPresence {
                        away: self.ws.self_state.away,
                    });
                }
                self.push_self_state(cx);
                let state = if self.ws.self_state.away {
                    "away"
                } else {
                    "active"
                };
                notify("/away", format!("You are now {state}."), window, cx);
            }
            SlashKind::Status if invocation.args.eq_ignore_ascii_case("clear") => {
                self.set_own_status(None, cx);
                notify("/status", "Your status was cleared.", window, cx);
            }
            SlashKind::Status => self.open_status_picker(window, cx),
            SlashKind::Dnd => match parse_dnd_minutes(&invocation.args) {
                Some(None) => {
                    self.set_manual_dnd(None, cx);
                    notify("/dnd", "Notifications resumed.", window, cx);
                }
                Some(Some(minutes)) => {
                    let until = crate::messages::now_secs() + i64::from(minutes) * 60;
                    self.set_manual_dnd(Some(until), cx);
                    notify(
                        "/dnd",
                        format!("Notifications paused for {minutes} minutes."),
                        window,
                        cx,
                    );
                }
                None => {
                    notify("/dnd", "Usage: /dnd [30m | 2h | 1h30m | off]", window, cx);
                }
            },
            kind => {
                tracing::info!(
                    kind = ?kind,
                    command = %command.name,
                    args = ?invocation.args,
                    channel = %self.channel,
                    "slash command not executed in fixture mode"
                );
                notify(
                    &format!("/{}", command.name),
                    "Logged. This command runs against a live workspace.",
                    window,
                    cx,
                );
            }
        }
    }

    /// The composer's submission for the open conversation.
    pub(super) fn send(
        &mut self,
        content: MessageContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit(
            OutgoingMessage {
                workspace: self.workspace,
                channel: self.channel.clone(),
                thread_ts: None,
                broadcast: false,
                content,
                files: None,
                origin: OutgoingOrigin::MainComposer,
            },
            window,
            cx,
        );
    }

    /// The one send pipeline, whatever surface a message leaves from (composer, thread panel,
    /// Unreads quick reply, Drafts "Send now", "Send to channel", a DM opened for a New
    /// message): secret check, `@channel` guard, then the outgoing transforms and the core.
    /// The confirmation dialogs carry `msg`, so the target is the one captured here, not
    /// whatever conversation is open when the user confirms. Returns `false` while a dialog
    /// holds the message, so callers keep their "sent" feedback for an immediate hand-off.
    pub(super) fn submit(
        &mut self,
        msg: OutgoingMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if composer::outgoing_guard_prefs(cx).warn_before_sending_secrets {
            let matches = slackless_core::detect_secrets(&msg.content.text);
            if !matches.is_empty() {
                self.confirm_secret_send(matches, msg, window, cx);
                return false;
            }
        }
        self.guard_broadcast(msg, window, cx)
    }

    /// [`App::submit`] once the text holds no secret: Slack's `@channel` confirmation
    /// (`F-CORE-083`) for a channel big or restricted enough to warn about, else straight on.
    fn guard_broadcast(
        &mut self,
        msg: OutgoingMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let origin_ws = msg.workspace;
        if origin_ws != self.workspace && !self.rail.contains(&origin_ws) {
            return false;
        }
        if matches!(msg.origin, OutgoingOrigin::Edit { .. }) {
            self.dispatch(msg, cx);
            return true;
        }
        let Some(ws_state) = (if origin_ws == self.workspace {
            Some(&self.ws)
        } else {
            self.slots.get(origin_ws).map(|slot| &slot.state)
        }) else {
            return false;
        };
        let fixtures = self
            .workspace_fixtures(origin_ws)
            .unwrap_or_else(|| self.fixtures.clone());
        let fresh_members = ws_state.member_counts.get(&msg.channel).copied();
        let is_channel_manager = ws_state
            .channel_managers
            .get(&msg.channel)
            .is_some_and(|users| users.contains(&fixtures.self_user));
        let prefs = ws_state.channel_prefs.get(&msg.channel);
        let Some(guard) = broadcast_guard(
            &msg.content,
            &fixtures,
            &msg.channel,
            fresh_members,
            is_channel_manager,
            prefs,
        ) else {
            self.dispatch(msg, cx);
            return true;
        };
        self.restore_pending_send_guard(cx);
        let (this_send, this_cancel) = (cx.weak_entity(), cx.weak_entity());
        // Taken once on Send, Cancel, or workspace switch so staged files are neither copied nor dropped.
        let pending = Rc::new(RefCell::new(Some(msg)));
        self.ws.pending_send_guard = Some(Rc::clone(&pending));
        confirm_broadcast(
            guard,
            {
                let pending = Rc::clone(&pending);
                move |_, cx| {
                    let msg = pending.borrow_mut().take();
                    if let Some(msg) = msg {
                        let _ = this_send.update(cx, |app, cx| {
                            app.clear_send_guard_if(&pending);
                            app.dispatch(msg, cx);
                        });
                    }
                }
            },
            move |_, cx| {
                let msg = pending.borrow_mut().take();
                if let Some(msg) = msg {
                    let _ = this_cancel.update(cx, |app, cx| {
                        app.clear_send_guard_if(&pending);
                        app.restore_canceled_send(msg, cx);
                    });
                }
            },
            window,
            cx,
        );
        false
    }

    /// Show a confirmation dialog when outgoing text matches known API keys, tokens, or private
    /// keys. `msg` waits in it: "Send anyway" continues through [`Self::guard_broadcast`]; Cancel
    /// puts its text and staged files back into the main composer when it came from there.
    pub(super) fn confirm_secret_send(
        &mut self,
        matches: Vec<slackless_core::SecretMatch>,
        msg: OutgoingMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_pending_send_guard(cx);
        let pending = Rc::new(RefCell::new(Some(msg)));
        self.ws.pending_send_guard = Some(Rc::clone(&pending));
        let summary_lines: Vec<String> = matches
            .iter()
            .map(|m| format!("\u{2022} {}: {}", m.kind, m.preview))
            .collect();
        let (this_send, this_cancel) = (cx.weak_entity(), cx.weak_entity());
        crate::ui::ConfirmDialog::new(
            "Possible secret detected",
            "This message looks like it contains credentials or a private key. Are you sure you want to send it?",
            "Send anyway",
        )
        .danger()
        .width(px(480.))
        .extra(move |cx| {
            let theme = cx.theme();
            v_flex()
                .gap_1()
                .p_2p5()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .children(summary_lines.iter().map(|line| {
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .text_color(theme.danger)
                        .child(line.clone())
                }))
                .into_any_element()
        })
        .on_cancel({
            let pending = Rc::clone(&pending);
            move |_, cx| {
                let msg = pending.borrow_mut().take();
                if let Some(msg) = msg {
                    let _ = this_cancel.update(cx, |app, cx| {
                        app.clear_send_guard_if(&pending);
                        app.restore_canceled_send(msg, cx);
                    });
                }
            }
        })
        .open(window, cx, move |window, cx| {
            let msg = pending.borrow_mut().take();
            if let Some(msg) = msg {
                let _ = this_send.update(cx, |app, cx| {
                    app.clear_send_guard_if(&pending);
                    app.guard_broadcast(msg, window, cx);
                });
            }
        });
    }

    /// Restore any unsent message or scheduled entry currently held by an open secret or
    /// `@channel` confirmation dialog before closing dialogs / switching workspaces.
    pub(super) fn restore_pending_send_guards(&mut self, cx: &mut Context<Self>) {
        self.restore_pending_send_guard(cx);
        self.restore_pending_schedule_guard(cx);
    }

    fn restore_pending_send_guard(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.ws.pending_send_guard.take() {
            let msg = pending.borrow_mut().take();
            if let Some(msg) = msg {
                self.restore_canceled_send(msg, cx);
            }
        }
    }

    fn restore_pending_schedule_guard(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.ws.pending_schedule_guard.take() {
            let scheduled = pending.borrow_mut().take();
            if let Some(scheduled) = scheduled {
                self.restore_canceled_schedule(scheduled.workspace, scheduled.spec, cx);
            }
        }
    }

    fn clear_send_guard_if(&mut self, handle: &Rc<RefCell<Option<OutgoingMessage>>>) {
        if self
            .ws
            .pending_send_guard
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, handle))
        {
            self.ws.pending_send_guard = None;
        }
    }

    fn clear_schedule_guard_if(&mut self, handle: &Rc<RefCell<Option<PendingSchedule>>>) {
        if self
            .ws
            .pending_schedule_guard
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, handle))
        {
            self.ws.pending_schedule_guard = None;
        }
    }

    /// Open the duplicate slash-command disambiguation picker dialog (`F-COLLAB-686`) when
    /// multiple apps (or a built-in + an app) share `/<name>`.
    pub(super) fn open_slash_disambiguation_dialog(
        &self,
        invocation: Invocation,
        candidates: Vec<SlashCandidate>,
        thread: Option<(ChannelId, Ts)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cmd_name = invocation.name.clone();
        let args_preview = invocation.args.clone();
        let this = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme();
            let (muted, border, hover) = (theme.muted_foreground, theme.border, theme.accent);
            let subtitle = if args_preview.is_empty() {
                format!("Multiple apps provide /{cmd_name}. Choose which one should run it:")
            } else {
                format!(
                    "Multiple apps provide /{cmd_name} ({args_preview}). Choose which one should run it:"
                )
            };
            let rows: Vec<_> = candidates
                .iter()
                .enumerate()
                .map(|(ix, cand)| {
                    let chosen = if cand.is_builtin {
                        invocation.clone().with_builtin()
                    } else {
                        invocation
                            .clone()
                            .with_app(cand.app_id.clone(), Some(cand.provider_label.clone()))
                    };
                    let this_row = this.clone();
                    let chosen_row = chosen.clone();
                    let thread_row = thread.clone();
                    let this_btn = this.clone();
                    let thread_btn = thread.clone();
                    h_flex()
                        .id(("slash-disambig-row", ix))
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .p_2p5()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .cursor_pointer()
                        .hover(move |el| el.bg(hover))
                        .on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            let _ = this_row.update(cx, |app, cx| {
                                app.run_slash(&chosen_row, thread_row.clone(), window, cx);
                            });
                        })
                        .child(
                            v_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(cand.provider_label.clone()),
                                        )
                                        .when(!cand.usage.is_empty(), |row| {
                                            row.child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .child(cand.usage.clone()),
                                            )
                                        }),
                                )
                                .when(!cand.description.is_empty(), |col| {
                                    col.child(
                                        div()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(cand.description.clone()),
                                    )
                                }),
                        )
                        .child(
                            div().flex_none().child(
                                preferences::form_button(
                                    Button::new(("slash-disambig-run", ix))
                                        .primary()
                                        .label("Run"),
                                    cx,
                                )
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    window.close_dialog(cx);
                                    let _ = this_btn.update(cx, |app, cx| {
                                        app.run_slash(&chosen, thread_btn.clone(), window, cx);
                                    });
                                }),
                            ),
                        )
                })
                .collect();
            dialog
                .title(format!("Choose app for /{cmd_name}"))
                .w(px(480.))
                .child(
                    v_flex()
                        .gap_3()
                        .child(div().text_sm().text_color(muted).child(subtitle))
                        .child(
                            v_flex()
                                .id("slash-disambig-list")
                                .max_h(px(320.))
                                .overflow_y_scroll()
                                .on_scroll(|_, _, cx| cx.stop_propagation())
                                .gap_2()
                                .children(rows),
                        )
                        .child(
                            h_flex().justify_end().pt_1().child(
                                preferences::form_button(
                                    Button::new("slash-disambig-cancel")
                                        .outline()
                                        .label("Cancel"),
                                    cx,
                                )
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                            ),
                        ),
                )
        });
    }

    /// Returns `true` when the live workspace RTM connection is currently disconnected or
    /// reconnecting (so outgoing messages will land directly in the durable V13 outbox).
    pub(super) fn is_connection_offline(&self) -> bool {
        self.is_workspace_offline(self.workspace)
    }

    fn is_workspace_offline(&self, workspace: usize) -> bool {
        let connection = if workspace == self.workspace {
            &self.ws.connection
        } else if let Some(slot) = self.slots.get(workspace) {
            &slot.state.connection
        } else {
            return false;
        };
        matches!(
            connection,
            Some(
                slackless_core::rtm::ConnectionState::Reconnecting { .. }
                    | slackless_core::rtm::ConnectionState::Disconnected { .. }
            )
        )
    }

    /// Hand `msg` to the core after the outgoing transforms (tracking-param strip, emoticon
    /// conversion). Staged files upload with it; a thread reply goes straight out; a top-level
    /// message also echoes into the transcript, joins the sent list and drops the composer's
    /// saved draft for its channel. Always targets `msg.workspace`.
    fn dispatch(&mut self, mut msg: OutgoingMessage, cx: &mut Context<Self>) {
        let origin_ws = msg.workspace;
        if origin_ws != self.workspace && !self.rail.contains(&origin_ws) {
            return;
        }
        let fixtures = self
            .workspace_fixtures(origin_ws)
            .unwrap_or_else(|| self.fixtures.clone());
        composer::apply_outgoing_transforms(&mut msg.content, &fixtures, cx);
        if let OutgoingOrigin::Edit { ts, .. } = msg.origin {
            if let Some(bridge) = self.workspace_bridge(origin_ws) {
                bridge.send(MessagingCommand::EditMessage {
                    channel: msg.channel,
                    ts,
                    content: msg.content,
                });
            }
            return;
        }
        if let Some(files) = msg.files.take() {
            self.upload(msg, files, cx);
            return;
        }
        let OutgoingMessage {
            workspace: origin_ws,
            channel,
            thread_ts,
            broadcast,
            content,
            files: _,
            origin,
        } = msg;
        let from_unreads = matches!(origin, OutgoingOrigin::UnreadsReply);
        if let OutgoingOrigin::Scheduled(entry) = origin {
            if let Some(id) = entry.id {
                if let Some(bridge) = self.workspace_bridge(entry.workspace) {
                    bridge.send(MessagingCommand::DeleteScheduledMessage {
                        channel: entry.channel,
                        scheduled_message_id: id,
                    });
                }
            } else {
                self.mark_in_flight_schedule_canceled(&entry);
            }
        }
        let Some(thread_ts) = thread_ts else {
            let unreads_ch = (from_unreads && origin_ws == self.workspace).then(|| channel.clone());
            self.send_to_conversation_in(origin_ws, channel, content, cx);
            if let Some(ch) = unreads_ch {
                self.unreads.update(cx, |view, cx| view.mark_read(&ch, cx));
            }
            return;
        };
        let sent_text = if content.text.is_empty() {
            content
                .attachments
                .first()
                .and_then(|a| a.fallback.clone())
                .unwrap_or_default()
        } else {
            content.text.clone()
        };
        if origin_ws == self.workspace {
            self.ws
                .explicit_unread_threads
                .remove(&(channel.clone(), thread_ts.clone()));
        } else if let Some(slot) = self.slots.get_mut(origin_ws) {
            slot.state
                .explicit_unread_threads
                .remove(&(channel.clone(), thread_ts.clone()));
        }
        let entry = Entry {
            id: None,
            workspace: origin_ws,
            channel: channel.clone(),
            thread_ts: Some(thread_ts.clone()),
            label: self.label_in(origin_ws, &channel),
            text: sent_text,
            at: now_secs(),
        };
        self.drafts
            .update(cx, |drafts, cx| drafts.record_sent(entry, cx));
        if let Some(bridge) = self.workspace_bridge(origin_ws) {
            bridge.send(MessagingCommand::ReplyThread {
                channel,
                thread_ts,
                content,
                broadcast,
            });
        }
        if origin_ws == self.workspace {
            self.sync_thread_sidebar_counts(cx);
        }
    }

    /// Restore the originating composer (and roll back any optimistic thread echo) when the user
    /// cancels a secret warning or `@channel` broadcast confirmation dialog, or switches
    /// workspaces while one is open. Always targets `msg.workspace`.
    fn restore_canceled_send(&mut self, msg: OutgoingMessage, cx: &mut Context<Self>) {
        let origin_ws = msg.workspace;
        if origin_ws != self.workspace && !self.rail.contains(&origin_ws) {
            return;
        }
        match msg.origin {
            OutgoingOrigin::MainComposer => {
                if origin_ws == self.workspace {
                    self.restore_composer(&msg.channel, &msg.content.text, msg.files, cx);
                    self.save_draft(cx);
                } else {
                    let is_sample = self
                        .workspace_fixtures(origin_ws)
                        .map_or(self.fixtures.sample, |fx| fx.sample);
                    let entry = Entry {
                        id: None,
                        workspace: origin_ws,
                        channel: msg.channel.clone(),
                        thread_ts: None,
                        label: self.label_in(origin_ws, &msg.channel),
                        text: msg.content.text.clone(),
                        at: now_secs(),
                    };
                    self.drafts
                        .update(cx, |drafts, cx| drafts.set_draft(entry, cx));
                    if let Some(sidebar) = self
                        .slots
                        .get(origin_ws)
                        .and_then(|slot| slot.parked.as_ref())
                        .map(|parked| parked.views.sidebar.clone())
                    {
                        let count = self.drafts.read(cx).draft_count_for(origin_ws);
                        sidebar.update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
                    }
                    self.persist_drafts_for(origin_ws, cx);
                    if !is_sample && let Some(bridge) = self.workspace_bridge(origin_ws) {
                        bridge.send(MessagingCommand::SyncDraft {
                            channel: msg.channel,
                            text: msg.content.text,
                        });
                    }
                }
            }
            OutgoingOrigin::ThreadPanel => {
                if let Some(thread_ts) = &msg.thread_ts {
                    let files = msg.files.map_or_else(Vec::new, |files| {
                        Rc::try_unwrap(files).unwrap_or_else(|shared| (*shared).clone())
                    });
                    let target_thread = if origin_ws == self.workspace {
                        Some(self.thread.clone())
                    } else {
                        self.slots
                            .get(origin_ws)
                            .and_then(|slot| slot.parked.as_ref())
                            .map(|parked| parked.views.thread.clone())
                    };
                    if let Some(thread) = target_thread {
                        thread.update(cx, |panel, cx| {
                            panel.rollback_pending_reply(
                                &msg.channel,
                                thread_ts,
                                &msg.content.text,
                                cx,
                            );
                            if !files.is_empty() {
                                panel.restore_reply_attachments(&msg.channel, thread_ts, files, cx);
                            }
                        });
                    }
                    if origin_ws != self.workspace {
                        let is_sample = self
                            .workspace_fixtures(origin_ws)
                            .map_or(self.fixtures.sample, |fx| fx.sample);
                        if !is_sample
                            && !thread_ts.as_str().is_empty()
                            && let Some(bridge) = self.workspace_bridge(origin_ws)
                        {
                            bridge.send(MessagingCommand::SyncThreadDraft {
                                channel: msg.channel,
                                thread_ts: thread_ts.clone(),
                                text: msg.content.text,
                            });
                        }
                    }
                }
            }
            OutgoingOrigin::ThreadsView => {
                let files = msg.files.map_or_else(Vec::new, |files| {
                    Rc::try_unwrap(files).unwrap_or_else(|shared| (*shared).clone())
                });
                if origin_ws == self.workspace
                    && let Some(thread_ts) = &msg.thread_ts
                {
                    self.threads.update(cx, |view, cx| {
                        view.rollback_pending_reply(&msg.channel, thread_ts, &msg.content.text, cx);
                        if !files.is_empty() {
                            view.restore_reply_attachments(&msg.channel, thread_ts, files, cx);
                        }
                    });
                } else if let Some(thread_ts) = &msg.thread_ts {
                    if let Some(thread) = self
                        .slots
                        .get(origin_ws)
                        .and_then(|slot| slot.parked.as_ref())
                        .map(|parked| parked.views.thread.clone())
                    {
                        thread.update(cx, |panel, cx| {
                            panel.restore_reply_draft(
                                &msg.channel,
                                thread_ts,
                                &msg.content.text,
                                cx,
                            );
                            if !files.is_empty() {
                                panel.restore_reply_attachments(&msg.channel, thread_ts, files, cx);
                            }
                        });
                    }
                    let is_sample = self
                        .workspace_fixtures(origin_ws)
                        .map_or(self.fixtures.sample, |fx| fx.sample);
                    if !is_sample
                        && !thread_ts.as_str().is_empty()
                        && let Some(bridge) = self.workspace_bridge(origin_ws)
                    {
                        bridge.send(MessagingCommand::SyncThreadDraft {
                            channel: msg.channel,
                            thread_ts: thread_ts.clone(),
                            text: msg.content.text,
                        });
                    }
                }
            }
            OutgoingOrigin::Edit { ts, previous } => {
                self.restore_canceled_edit(origin_ws, &msg.channel, &ts, previous.map(|m| *m), cx);
            }
            OutgoingOrigin::Scheduled(entry) => {
                self.drafts
                    .update(cx, |drafts, cx| drafts.restore_scheduled(*entry, cx));
            }
            OutgoingOrigin::UnreadsReply | OutgoingOrigin::External => {}
        }
    }

    /// Roll back an optimistic inline edit when a secret confirmation dialog is canceled (or when
    /// switching workspaces while one is open), targeting `origin_ws` in both live and sample
    /// modes (including parked views when `origin_ws != self.workspace`).
    fn restore_canceled_edit(
        &mut self,
        origin_ws: usize,
        channel: &ChannelId,
        ts: &Ts,
        previous: Option<Message>,
        cx: &mut Context<Self>,
    ) {
        if origin_ws == self.workspace {
            if let Some(prev) = previous.as_ref() {
                self.thread.update(cx, |panel, cx| {
                    panel.restore_message(channel, prev.clone(), cx);
                });
                self.threads.update(cx, |view, cx| {
                    view.restore_message(channel, prev.clone(), cx);
                });
            }
            if self.fixtures.sample {
                let fixtures = self.fixtures.clone();
                Self::restore_sample_message_list(
                    &self.messages,
                    &fixtures,
                    channel,
                    ts,
                    previous.as_ref(),
                    cx,
                );
            } else {
                self.reload_visible_messages_from_store(cx);
                if *channel != self.channel
                    && let Some(read) = self.bridge.history_with_floor(channel.clone(), None)
                {
                    let ch = channel.clone();
                    let list = self.messages.clone();
                    cx.spawn(async move |this, cx| {
                        let (history, floor_state) = cx.background_executor().spawn(read).await;
                        let floor = floor_state.map(|s| s.floor);
                        let _ = this.update(cx, |_, cx| {
                            if !history.is_empty() {
                                list.update(cx, |list, cx| {
                                    list.set_history_with_floor(ch, history, floor.as_ref(), cx);
                                });
                            }
                        });
                    })
                    .detach();
                }
            }
            return;
        }

        // The user switched workspaces before canceling: restore `origin_ws`'s parked views.
        let Some(slot) = self.slots.get(origin_ws) else {
            return;
        };
        let Some(parked) = slot.parked.as_ref() else {
            return;
        };
        let parked_messages = parked.views.messages.clone();
        let parked_thread = parked.views.thread.clone();
        let parked_fixtures = parked.fixtures.clone();
        let is_sample = parked_fixtures.sample;

        if let Some(prev) = previous.as_ref() {
            parked_thread.update(cx, |panel, cx| {
                panel.restore_message(channel, prev.clone(), cx);
            });
        }
        if is_sample {
            Self::restore_sample_message_list(
                &parked_messages,
                &parked_fixtures,
                channel,
                ts,
                previous.as_ref(),
                cx,
            );
        } else if let Some(bridge) = slot.bridge.as_ref() {
            if let Some(read) = bridge.history_with_floor(channel.clone(), None) {
                let ch = channel.clone();
                let list = parked_messages.clone();
                cx.spawn(async move |this, cx| {
                    let (history, floor_state) = cx.background_executor().spawn(read).await;
                    let floor = floor_state.map(|s| s.floor);
                    let _ = this.update(cx, |_, cx| {
                        if !history.is_empty() {
                            list.update(cx, |list, cx| {
                                list.set_history_with_floor(ch, history, floor.as_ref(), cx);
                            });
                        }
                    });
                })
                .detach();
            }
            if let Some((thread_ch, thread_ts)) = parked_thread.read(cx).open_thread()
                && thread_ch == *channel
                && let Some(read) = bridge.thread(thread_ch.clone(), thread_ts.clone())
            {
                let thread = parked_thread.clone();
                cx.spawn(async move |this, cx| {
                    let msgs = cx.background_executor().spawn(read).await;
                    let _ = this.update(cx, |_, cx| {
                        thread.update(cx, |panel, cx| {
                            panel.set_thread(thread_ch, thread_ts, msgs, cx);
                        });
                    });
                })
                .detach();
            }
        }
    }

    fn restore_sample_message_list(
        messages: &Entity<MessageList>,
        fixtures: &Fixtures,
        channel: &ChannelId,
        ts: &Ts,
        previous: Option<&Message>,
        cx: &mut Context<Self>,
    ) {
        if !messages.read(cx).has_message(channel, ts) {
            return;
        }
        let mut history: Vec<Message> = if let Some(fh) = fixtures.messages.get(channel) {
            fh.iter()
                .map(|m| {
                    if m.ts == *ts {
                        previous.cloned().unwrap_or_else(|| m.clone())
                    } else {
                        messages
                            .read(cx)
                            .message_by_ts(channel, &m.ts, cx)
                            .unwrap_or_else(|| m.clone())
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        if !history.iter().any(|m| m.ts == *ts)
            && let Some(prev) = previous
        {
            history.push(prev.clone());
            history.sort_by(|a, b| a.ts.cmp(&b.ts));
        }
        if let Some(newest) = messages.read(cx).newest_ts()
            && history.last().is_none_or(|last| newest > last.ts)
            && newest != *ts
            && let Some(tail) = messages.read(cx).message_by_ts(channel, &newest, cx)
        {
            history.push(tail);
        }
        if !history.is_empty() {
            messages.update(cx, |list, cx| {
                list.set_history(channel.clone(), history, cx);
            });
        }
    }

    /// Put a canceled send back into the main composer of `channel`: its `text` and staged
    /// `files`, showing `channel` again when the user has moved on meanwhile.
    fn restore_composer(
        &mut self,
        channel: &ChannelId,
        text: &str,
        files: Option<Rc<Vec<composer::PendingAttachment>>>,
        cx: &mut Context<Self>,
    ) {
        if self.channel != *channel {
            self.select(channel.clone(), cx);
        }
        let files = files.map_or_else(Vec::new, |files| {
            Rc::try_unwrap(files).unwrap_or_else(|shared| (*shared).clone())
        });
        self.composer.update(cx, |composer, cx| {
            composer.load_draft(text, cx);
            composer.restore_attachments(files, cx);
        });
    }

    fn send_to_conversation_in(
        &mut self,
        origin_ws: usize,
        channel: ChannelId,
        content: MessageContent,
        cx: &mut Context<Self>,
    ) {
        let is_active = origin_ws == self.workspace;
        let fixtures = self
            .workspace_fixtures(origin_ws)
            .unwrap_or_else(|| self.fixtures.clone());
        // When offline in live mode, skip the synthetic optimistic echo so the durable V13
        // inline outbox card ("Queued — will send when online") renders cleanly without
        // duplicating the message.
        if fixtures.sample || !self.is_workspace_offline(origin_ws) {
            let mut message = fixtures.local_message(&channel, content.text.clone(), None);
            message.blocks = content.blocks.clone();
            message.attachments = content.attachments.clone();
            let target_messages = if is_active {
                Some(self.messages.clone())
            } else {
                self.slots
                    .get(origin_ws)
                    .and_then(|slot| slot.parked.as_ref())
                    .map(|parked| parked.views.messages.clone())
            };
            if let Some(messages) = target_messages {
                messages.update(cx, |list, cx| list.append(channel.clone(), message, cx));
            }
        }
        if is_active && channel == self.channel {
            // Like Slack, sending brings the conversation back to its newest message.
            self.messages.update(cx, |list, cx| list.show_latest(cx));
        }
        let sent_text = if content.text.is_empty() {
            content
                .attachments
                .first()
                .and_then(|a| a.fallback.clone())
                .unwrap_or_default()
        } else {
            content.text.clone()
        };
        if is_active {
            self.ws.explicit_unread.remove(&channel);
        } else if let Some(slot) = self.slots.get_mut(origin_ws) {
            slot.state.explicit_unread.remove(&channel);
        }
        let entry = Entry {
            id: None,
            workspace: origin_ws,
            channel: channel.clone(),
            thread_ts: None,
            label: self.label_in(origin_ws, &channel),
            text: sent_text,
            at: now_secs(),
        };
        self.drafts
            .update(cx, |drafts, cx| drafts.record_sent(entry, cx));
        if let Some(bridge) = self.workspace_bridge(origin_ws) {
            bridge.send(MessagingCommand::SendMessage {
                channel: channel.clone(),
                content,
                thread_ts: None,
                broadcast: false,
            });
        }
        // The composer is empty now: drop any saved draft for this conversation.
        if is_active {
            self.save_draft(cx);
        } else if self.drafts.read(cx).draft(origin_ws, &channel).is_some() {
            let clear = Entry {
                id: None,
                workspace: origin_ws,
                channel: channel.clone(),
                thread_ts: None,
                label: self.label_in(origin_ws, &channel),
                text: String::new(),
                at: now_secs(),
            };
            self.drafts
                .update(cx, |drafts, cx| drafts.set_draft(clear, cx));
            if let Some(sidebar) = self
                .slots
                .get(origin_ws)
                .and_then(|slot| slot.parked.as_ref())
                .map(|parked| parked.views.sidebar.clone())
            {
                let count = self.drafts.read(cx).draft_count_for(origin_ws);
                sidebar.update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
            }
            self.persist_drafts_for(origin_ws, cx);
            if !fixtures.sample
                && let Some(bridge) = self.workspace_bridge(origin_ws)
            {
                bridge.send(MessagingCommand::SyncDraft {
                    channel,
                    text: String::new(),
                });
            }
        }
    }

    /// Upload staged files (with optional message text) into `channel` (or `thread_ts`).
    pub(super) fn upload_files(
        &mut self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        content: Option<MessageContent>,
        files: Vec<composer::PendingAttachment>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin = if thread_ts.is_none() {
            OutgoingOrigin::MainComposer
        } else {
            OutgoingOrigin::ThreadPanel
        };
        self.upload_files_from(
            channel, thread_ts, false, content, files, origin, window, cx,
        );
    }

    /// Upload staged files (with optional message text and thread `broadcast` flag) from an
    /// explicit [`OutgoingOrigin`], so canceling a secret or `@channel` guard restores both text
    /// and staged files back to the originating composer or thread draft.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn upload_files_from(
        &mut self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        broadcast: bool,
        content: Option<MessageContent>,
        files: Vec<composer::PendingAttachment>,
        origin: OutgoingOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if files.is_empty() {
            return;
        }
        let (valid_files, oversized): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|f| (f.bytes.len() as u64) <= composer::MAX_UPLOAD_BYTES);
        if !oversized.is_empty() {
            let names: Vec<_> = oversized.iter().map(|f| f.filename.as_str()).collect();
            notify(
                "File too large",
                format!(
                    "Skipped {} (exceeds Slack's 1 GB upload limit).",
                    names.join(", ")
                ),
                window,
                cx,
            );
        }
        if valid_files.is_empty() {
            return;
        }
        let count = valid_files.len();
        let from_main = origin == OutgoingOrigin::MainComposer;
        // The message rides the one send pipeline (secret check, `@channel` guard) with its files.
        let msg = OutgoingMessage {
            workspace: self.workspace,
            channel,
            thread_ts,
            broadcast,
            content: content.unwrap_or_default(),
            files: Some(Rc::new(valid_files)),
            origin,
        };
        if self.submit(msg, window, cx) && self.bridge.store().is_some() {
            let label = if count == 1 { "file" } else { "files" };
            notify(
                "Uploading",
                format!("Uploading {count} {label}\u{2026}"),
                window,
                cx,
            );
        }
        if from_main {
            self.save_draft(cx);
        }
    }

    /// Upload `files` with `msg`'s text (if any) to its channel or thread in `msg.workspace`, or
    /// echo them in sample mode.
    fn upload(
        &mut self,
        msg: OutgoingMessage,
        files: Rc<Vec<composer::PendingAttachment>>,
        cx: &mut Context<Self>,
    ) {
        let files = Rc::try_unwrap(files).unwrap_or_else(|shared| (*shared).clone());
        let OutgoingMessage {
            workspace: origin_ws,
            channel,
            thread_ts,
            broadcast,
            content,
            ..
        } = msg;
        if origin_ws != self.workspace && !self.rail.contains(&origin_ws) {
            return;
        }
        let content = (content != MessageContent::default()).then_some(content);
        if let Some(root_ts) = &thread_ts {
            if origin_ws == self.workspace {
                self.ws
                    .explicit_unread_threads
                    .remove(&(channel.clone(), root_ts.clone()));
            } else if let Some(slot) = self.slots.get_mut(origin_ws) {
                slot.state
                    .explicit_unread_threads
                    .remove(&(channel.clone(), root_ts.clone()));
            }
        }
        let is_active = origin_ws == self.workspace;
        let shown = is_active && thread_ts.is_none() && channel == self.channel;
        let is_live = self
            .workspace_bridge(origin_ws)
            .is_some_and(|bridge| bridge.store().is_some());
        if is_live {
            if let Some(bridge) = self.workspace_bridge(origin_ws) {
                let uploads = files
                    .into_iter()
                    .map(|f| slackless_core::api::UploadFile {
                        filename: f.filename,
                        bytes: f.bytes.into(),
                    })
                    .collect();
                bridge.send(CollabCommand::UploadFiles {
                    channel,
                    thread_ts,
                    broadcast,
                    content,
                    files: uploads,
                });
            }
        } else {
            // Fixture mode: echo the message locally with stub file entries.
            let fixtures = self
                .workspace_fixtures(origin_ws)
                .unwrap_or_else(|| self.fixtures.clone());
            let text = content.as_ref().map(|c| c.text.clone()).unwrap_or_default();
            let mut message = fixtures.local_message(&channel, text, thread_ts);
            if let Some(content) = content {
                message.blocks = content.blocks;
                message.attachments = content.attachments;
            }
            message.files = files
                .into_iter()
                .enumerate()
                .map(|(i, f)| File {
                    id: slackless_core::types::FileId::from(format!("FLOCAL{i}")),
                    name: Some(f.filename.clone()),
                    title: Some(f.filename),
                    size: Some(f.bytes.len() as i64),
                    ..Default::default()
                })
                .collect();
            let target_messages = if is_active {
                Some(self.messages.clone())
            } else {
                self.slots
                    .get(origin_ws)
                    .and_then(|slot| slot.parked.as_ref())
                    .map(|parked| parked.views.messages.clone())
            };
            if let Some(messages) = target_messages {
                messages.update(cx, |list, cx| list.append(channel, message, cx));
            }
        }
        if shown {
            self.messages.update(cx, |list, cx| list.show_latest(cx));
        }
    }

    /// Dispatch a message-level action from a row's hover toolbar, reaction chips, image click,
    /// Block Kit action or context menu on one of the two list surfaces (`UnreadsEvent::MessageAction`,
    /// `ThreadsEvent::MessageAction`). `thread_ts` is the card a Threads row belongs to.
    pub(super) fn handle_message_action(
        &mut self,
        target: MessageTarget,
        message: Message,
        action: crate::actions::MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::actions::MessageAction;
        let MessageTarget {
            surface,
            channel,
            thread_ts,
        } = target;
        let ts = message.ts.clone();
        match action {
            MessageAction::React(name) => {
                let add = match surface {
                    MessageSurface::Unreads => self
                        .unreads
                        .update(cx, |u, cx| u.toggle_reaction(&channel, &ts, &name, cx)),
                    MessageSurface::Threads => self
                        .threads
                        .update(cx, |t, cx| t.add_reaction(&channel, &ts, &name, cx))
                        .then_some(true),
                    MessageSurface::Pins | MessageSurface::Search => {
                        Some(self.toggle_aux_reaction(surface, &channel, &ts, &message, &name, cx))
                    }
                };
                if let Some(add) = add {
                    self.post_change(
                        &channel,
                        &MessageChange::React {
                            ts: ts.clone(),
                            name,
                            add,
                        },
                    );
                }
            }
            MessageAction::ToggleReaction(name) => {
                let add = match surface {
                    MessageSurface::Unreads => self
                        .unreads
                        .update(cx, |u, cx| u.toggle_reaction(&channel, &ts, &name, cx)),
                    MessageSurface::Threads => self
                        .threads
                        .update(cx, |t, cx| t.toggle_reaction(&channel, &ts, &name, cx)),
                    MessageSurface::Pins | MessageSurface::Search => {
                        Some(self.toggle_aux_reaction(surface, &channel, &ts, &message, &name, cx))
                    }
                };
                if let Some(add) = add {
                    self.post_change(
                        &channel,
                        &MessageChange::React {
                            ts: ts.clone(),
                            name,
                            add,
                        },
                    );
                }
            }
            MessageAction::PickReaction(position) => {
                self.open_picker(PickerTarget::Message { channel, ts }, position, window, cx);
            }
            MessageAction::ReplyInThread => match surface {
                MessageSurface::Unreads | MessageSurface::Pins | MessageSurface::Search => {
                    let thread_ts = message.thread_ts.clone().unwrap_or(ts);
                    self.open_thread(channel, thread_ts, cx);
                }
                MessageSurface::Threads => self.threads.update(cx, |t, cx| {
                    t.activate_thread(&channel, &thread_ts.clone().unwrap_or_default(), window, cx)
                }),
            },
            MessageAction::CopyLink => {
                if let Some(root_ts) = thread_ts.as_ref().or(message.thread_ts.as_ref()) {
                    let team = self.fixtures.own_team().unwrap_or_else(|| self.team());
                    let link = actions::thread_permalink(team, &channel, root_ts, &ts);
                    actions::copy_url(&link, window, cx);
                } else {
                    actions::copy_link(&self.fixtures, &channel, &ts, window, cx);
                }
            }
            MessageAction::CopyText => {
                actions::copy_message_text(&self.fixtures, &message, window, cx);
            }
            MessageAction::Forward => {
                let link = if let Some(root_ts) = thread_ts.as_ref().or(message.thread_ts.as_ref())
                {
                    let team = self.fixtures.own_team().unwrap_or_else(|| self.team());
                    actions::thread_permalink(team, &channel, root_ts, &ts)
                } else {
                    actions::permalink(&self.fixtures, &channel, &ts)
                };
                self.open_compose(&link, window, cx);
            }
            MessageAction::SaveForLater => {
                let saved = !self
                    .later
                    .read(cx)
                    .saved_in(self.workspace)
                    .iter()
                    .any(|(_, s_ts)| *s_ts == ts);
                let reply_root = thread_ts
                    .clone()
                    .or_else(|| message.thread_ts.clone())
                    .filter(|r| !r.as_str().is_empty() && *r != message.ts);
                let request =
                    actions::build_save_request(&self.fixtures, channel, &message, saved, None);
                let ws = self.workspace;
                self.later.update(cx, |later, _| {
                    later.set_thread_root(
                        ws,
                        request.channel.clone(),
                        request.ts.clone(),
                        saved.then_some(reply_root).flatten(),
                    );
                });
                self.save_for_later(&request, cx);
                self.sync_saved(cx);
                actions::notify_saved_toggled(saved, String::new(), window, cx);
            }
            MessageAction::RemindMe(remind) => {
                let due = Some(remind.at(crate::drafts::now_secs()));
                let reply_root = thread_ts
                    .clone()
                    .or_else(|| message.thread_ts.clone())
                    .filter(|r| !r.as_str().is_empty() && *r != message.ts);
                let request =
                    actions::build_save_request(&self.fixtures, channel, &message, true, due);
                let ws = self.workspace;
                self.later.update(cx, |later, _| {
                    later.set_thread_root(
                        ws,
                        request.channel.clone(),
                        request.ts.clone(),
                        reply_root,
                    );
                });
                self.save_for_later(&request, cx);
                self.sync_saved(cx);
                notify("Reminder set", remind.label().to_lowercase(), window, cx);
            }
            MessageAction::RemindCustom => {
                let this = cx.entity().downgrade();
                let fixtures = self.fixtures.clone();
                let reply_root = thread_ts
                    .clone()
                    .or_else(|| message.thread_ts.clone())
                    .filter(|r| !r.as_str().is_empty() && *r != message.ts);
                actions::open_custom_remind_for_message(
                    &fixtures,
                    channel,
                    &message,
                    window,
                    cx,
                    move |request, when, window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            let ws = app.workspace;
                            app.later.update(cx, |later, _| {
                                later.set_thread_root(
                                    ws,
                                    request.channel.clone(),
                                    request.ts.clone(),
                                    reply_root.clone(),
                                );
                            });
                            app.save_for_later(&request, cx);
                            app.sync_saved(cx);
                            notify("Reminder set", when, window, cx);
                        });
                    },
                );
            }
            MessageAction::TogglePin => {
                let pinned = match surface {
                    MessageSurface::Unreads => self
                        .unreads
                        .update(cx, |u, cx| u.toggle_pin(&channel, &ts, cx)),
                    MessageSurface::Threads => self
                        .threads
                        .update(cx, |t, cx| t.toggle_pin(&channel, &ts, cx)),
                    MessageSurface::Pins => Some(false),
                    MessageSurface::Search => self
                        .results
                        .update(cx, |s, cx| s.toggle_pin(&channel, &ts, cx))
                        .or_else(|| Some(!message.pinned_to.contains(&channel))),
                };
                if let Some(pinned) = pinned {
                    self.post_change(&channel, &MessageChange::Pin { ts, pinned });
                    actions::notify_pin_toggled(pinned, String::new(), window, cx);
                }
            }
            MessageAction::MarkUnread => match surface {
                MessageSurface::Unreads => {
                    let cursor = self.unreads.read(cx).cursor_before(&channel, &ts);
                    self.post_change(&channel, &MessageChange::MarkUnread { ts: cursor.clone() });
                    self.apply_local_mark_unread(&channel, cursor, cx);
                }
                MessageSurface::Threads => {
                    let cursor = self.threads.read(cx).cursor_before(
                        &channel,
                        &thread_ts.clone().unwrap_or_default(),
                        &ts,
                    );
                    self.mark_thread_unread(channel, thread_ts.unwrap_or_default(), cursor, cx);
                }
                MessageSurface::Pins | MessageSurface::Search => {
                    let cursor = crate::threads_cards::ts_just_before(&ts);
                    self.post_change(&channel, &MessageChange::MarkUnread { ts: cursor.clone() });
                    self.apply_local_mark_unread(&channel, cursor, cx);
                }
            },
            MessageAction::Edit => match surface {
                MessageSurface::Unreads | MessageSurface::Pins | MessageSurface::Search => {
                    self.select(channel, cx);
                    self.messages.update(cx, |list, cx| list.reveal(&ts, cx));
                }
                MessageSurface::Threads => self.threads.update(cx, |t, cx| {
                    t.start_edit(channel, &message, window, cx);
                }),
            },
            MessageAction::Delete => {
                let this = cx.entity().downgrade();
                let fixtures = self.fixtures.clone();
                actions::confirm_delete(message, fixtures, window, cx, move |cx| {
                    let _ = this.update(cx, |app, cx| {
                        match surface {
                            MessageSurface::Unreads => {
                                app.unreads
                                    .update(cx, |u, cx| u.remove_message(&channel, &ts, cx));
                            }
                            MessageSurface::Threads => {
                                app.threads
                                    .update(cx, |t, cx| t.remove_message(&channel, &ts, cx));
                            }
                            MessageSurface::Pins | MessageSurface::Search => {}
                        }
                        app.post_change(&channel, &MessageChange::Delete { ts: ts.clone() });
                    });
                });
            }
            MessageAction::OpenProfile(user) => self.open_profile(user, cx),
            MessageAction::OpenImage(origin) => {
                let images_and_ix = match surface {
                    MessageSurface::Unreads | MessageSurface::Pins | MessageSurface::Search => {
                        crate::image_viewer::collect_viewer_images(
                            &self.fixtures,
                            std::iter::once(&message),
                            &message.ts,
                            &origin,
                        )
                    }
                    MessageSurface::Threads => self.threads.read(cx).card_images(
                        &channel,
                        &thread_ts.clone().unwrap_or_default(),
                        &ts,
                        &origin,
                    ),
                };
                if let Some((images, index)) = images_and_ix {
                    self.open_image_viewer(channel, images, index, window, cx);
                }
            }
            MessageAction::ViewHistory => {
                self.open_revision_history(channel, ts, window, cx);
            }
            MessageAction::AddToList => {
                self.open_add_to_list_dialog(channel, ts, window, cx);
            }
            MessageAction::SendToChannel => {
                // Only a thread card can broadcast its reply to the channel.
                if let (MessageSurface::Threads, Some(thread_ts)) = (surface, thread_ts) {
                    let msg = OutgoingMessage {
                        workspace: self.workspace,
                        channel: channel.clone(),
                        thread_ts: Some(thread_ts),
                        broadcast: true,
                        content: crate::threads::broadcast_content_of(&message, &self.fixtures),
                        files: None,
                        origin: OutgoingOrigin::External,
                    };
                    if self.submit(msg, window, cx) {
                        window.push_notification("Sent reply to channel", cx);
                    }
                }
            }
            MessageAction::JoinHuddle => {
                if self.channel != channel {
                    self.select(channel, cx);
                }
                self.start_huddle(window, cx);
            }
            MessageAction::BlockAction { action, attachment } => {
                if let Some(change) = actions::dispatch_block_action(
                    !self.fixtures.sample,
                    &message,
                    &channel,
                    action,
                    attachment,
                    window,
                    cx,
                ) {
                    self.post_change(&channel, &change);
                }
            }
            MessageAction::AttachmentAction(click) => {
                if let Some(change) = actions::dispatch_attachment_action(
                    !self.fixtures.sample,
                    &message,
                    &channel,
                    click,
                    window,
                    cx,
                ) {
                    self.post_change(&channel, &change);
                }
            }
            MessageAction::DismissEphemeral => match surface {
                MessageSurface::Unreads => {
                    self.unreads
                        .update(cx, |u, cx| u.remove_message(&channel, &ts, cx));
                }
                MessageSurface::Threads => {
                    self.threads
                        .update(cx, |t, cx| t.remove_message(&channel, &ts, cx));
                }
                MessageSurface::Pins | MessageSurface::Search => {}
            },
        }
    }

    /// Add `name` reaction to a cached pinned message row in `self.ws.pins` when present.
    /// Returns `Some(true)` if newly added, `Some(false)` if already reacted, or `None` if absent.
    fn add_pin_reaction(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let me = self.fixtures.self_user.clone();
        let pins = self.ws.pins.get_mut(channel)?.as_mut().ok()?;
        let pin_msg = pins.iter_mut().find(|m| m.ts == *ts)?;
        let added = actions::add_reaction(pin_msg, &me, name);
        if added {
            cx.notify();
        }
        Some(added)
    }

    /// Toggle `name` on `(channel, ts)` when triggered from Pins or Search, checking the clicked
    /// surface's freshest local state first (so a stale hit in the other surface cannot invert the
    /// direction) and syncing that exact `add` direction to both `SearchView` and cached Pins rows.
    fn toggle_aux_reaction(
        &mut self,
        surface: MessageSurface,
        channel: &ChannelId,
        ts: &Ts,
        fallback: &Message,
        name: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let me = self.fixtures.self_user.clone();
        let fallback_add = |app: &Self| {
            let current_msg = app
                .ws
                .pins
                .get(channel)
                .and_then(|res| res.as_ref().ok())
                .and_then(|list| list.iter().find(|m| m.ts == *ts))
                .or_else(|| {
                    app.fixtures
                        .messages
                        .get(channel)
                        .and_then(|list| list.iter().find(|m| m.ts == *ts))
                })
                .unwrap_or(fallback);
            !current_msg
                .reactions
                .iter()
                .any(|r| r.name == name && r.users.contains(&me))
        };
        let add = match surface {
            MessageSurface::Pins => {
                if let Some(pin_add) = self
                    .ws
                    .pins
                    .get(channel)
                    .and_then(|res| res.as_ref().ok())
                    .and_then(|list| list.iter().find(|m| m.ts == *ts))
                    .map(|m| {
                        !m.reactions
                            .iter()
                            .any(|r| r.name == name && r.users.contains(&me))
                    })
                {
                    let _ = self
                        .results
                        .update(cx, |s, cx| s.set_reaction(channel, ts, name, pin_add, cx));
                    pin_add
                } else if let Some(search_add) = self
                    .results
                    .update(cx, |s, cx| s.toggle_reaction(channel, ts, name, cx))
                {
                    search_add
                } else {
                    fallback_add(self)
                }
            }
            MessageSurface::Search | MessageSurface::Unreads | MessageSurface::Threads => {
                if let Some(search_add) = self
                    .results
                    .update(cx, |s, cx| s.toggle_reaction(channel, ts, name, cx))
                {
                    search_add
                } else {
                    fallback_add(self)
                }
            }
        };
        if let Some(Ok(pins)) = self.ws.pins.get_mut(channel)
            && let Some(pin_msg) = pins.iter_mut().find(|m| m.ts == *ts)
        {
            if add {
                if let Some(r) = pin_msg.reactions.iter_mut().find(|r| r.name == name) {
                    if !r.users.contains(&me) {
                        r.users.push(me.clone());
                        r.count = r.count.saturating_add(1);
                    }
                } else {
                    pin_msg.reactions.push(slackless_core::types::Reaction {
                        name: name.to_owned(),
                        count: 1,
                        users: vec![me],
                    });
                }
            } else if let Some(pos) = pin_msg.reactions.iter().position(|r| r.name == name) {
                let r = &mut pin_msg.reactions[pos];
                if r.users.contains(&me) {
                    r.users.retain(|u| u != &me);
                    r.count = r.count.saturating_sub(1);
                    if r.count == 0 {
                        pin_msg.reactions.remove(pos);
                    }
                }
            }
            cx.notify();
        }
        add
    }

    /// Open a dialog to add `(channel, ts)` as an item in a Slack List (`lists.addToList`, `F-COLLAB-231`).
    pub(super) fn open_add_to_list_dialog(
        &mut self,
        channel: ChannelId,
        ts: Ts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut lists: Vec<(String, String)> = self
            .ws
            .lists
            .iter()
            .filter_map(|(id, res)| res.as_ref().ok().map(|d| (id.clone(), d.title.clone())))
            .collect();
        for (id, title) in self.files_page.read(cx).known_lists() {
            if !lists.iter().any(|(existing, _)| existing == &id) {
                lists.push((id, title));
            }
        }
        let default_id = self
            .ws
            .active_list
            .clone()
            .or_else(|| lists.first().map(|(id, _)| id.clone()))
            .unwrap_or_default();
        let id_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("List file ID (e.g. F0123456789)")
                .default_value(default_id)
                .auto_grow(1, 1)
        });
        let this = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme();
            let (border, bg, hover, muted) = (
                theme.border,
                theme.background,
                theme.accent,
                theme.muted_foreground,
            );
            let input_c = id_input.clone();
            let this_ok = this.clone();
            let ch_ok = channel.clone();
            let ts_ok = ts.clone();
            let picks = lists.clone();
            let this_pick = this.clone();
            let ch_pick = channel.clone();
            let ts_pick = ts.clone();
            dialog.title("Add message to list").w(px(400.)).child(
                v_flex()
                    .gap_3()
                    .p_4()
                    .when(!picks.is_empty(), |col| {
                        col.child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().text_color(muted).child("Workspace lists"))
                                .children(picks.into_iter().enumerate().map(
                                    |(ix, (lid, title))| {
                                        let this_row = this_pick.clone();
                                        let ch_row = ch_pick.clone();
                                        let ts_row = ts_pick.clone();
                                        let lid_click = lid.clone();
                                        h_flex()
                                            .id(("add-to-list-pick", ix))
                                            .items_center()
                                            .justify_between()
                                            .px_2p5()
                                            .py_1p5()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(border)
                                            .cursor_pointer()
                                            .hover(move |el| el.bg(hover))
                                            .on_click(move |_, window, cx| {
                                                window.close_dialog(cx);
                                                let _ = this_row.update(cx, |app, _| {
                                                    app.bridge.send(
                                                        CollabCommand::AddMessageToList {
                                                            list_id: lid_click.clone(),
                                                            channel: ch_row.clone(),
                                                            ts: ts_row.clone(),
                                                        },
                                                    );
                                                });
                                            })
                                            .child(div().text_sm().child(title))
                                            .child(div().text_xs().text_color(muted).child(lid))
                                    },
                                )),
                        )
                    })
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("Or enter a list ID"),
                            )
                            .child(preferences::text_input_mono(&id_input, false, cx).bg(bg)),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                preferences::form_button(
                                    Button::new("add-to-list-cancel").outline().label("Cancel"),
                                    cx,
                                )
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                preferences::form_button(
                                    Button::new("add-to-list-submit")
                                        .debug_selector(|| "add-to-list-submit".to_owned())
                                        .primary()
                                        .label("Add to list"),
                                    cx,
                                )
                                .on_click(move |_, window, cx| {
                                    let list_id = input_c.read(cx).value().trim().to_owned();
                                    if list_id.is_empty() {
                                        return;
                                    }
                                    window.close_dialog(cx);
                                    let _ = this_ok.update(cx, |app, _| {
                                        app.bridge.send(CollabCommand::AddMessageToList {
                                            list_id,
                                            channel: ch_ok.clone(),
                                            ts: ts_ok.clone(),
                                        });
                                    });
                                }),
                            ),
                    ),
            )
        });
    }
}

/// Parse `/dnd` slash-command arguments into `Some(None)` (end DND), `Some(Some(minutes))`,
/// or `None` for invalid input (`F-SHELL-032`).
pub(crate) fn parse_dnd_minutes(args: &str) -> Option<Option<u32>> {
    let trimmed = args.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Some(Some(60));
    }
    if matches!(
        trimmed.as_str(),
        "off" | "end" | "resume" | "cancel" | "stop" | "0"
    ) {
        return Some(None);
    }
    if let Ok(mins) = trimmed.parse::<u32>() {
        return (mins > 0).then(|| Some(mins.clamp(1, 1440)));
    }
    let mut total: u32 = 0;
    let mut num: u32 = 0;
    let mut saw_digit = false;
    let mut saw_unit = false;
    for ch in trimmed.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num.saturating_mul(10).saturating_add(d);
            saw_digit = true;
        } else if ch == 'h' && saw_digit {
            total = total.saturating_add(num.saturating_mul(60));
            num = 0;
            saw_digit = false;
            saw_unit = true;
        } else if ch == 'm' && saw_digit {
            total = total.saturating_add(num);
            num = 0;
            saw_digit = false;
            saw_unit = true;
        } else if ch.is_whitespace() {
            continue;
        } else {
            return None;
        }
    }
    if saw_digit && saw_unit {
        total = total.saturating_add(num);
    }
    (saw_unit && total > 0).then(|| Some(total.clamp(1, 1440)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use slackless_core::api::AppCommand;
    use slackless_core::types::{ChannelId, Conversation, ConversationProperties, User, UserId};

    use super::{
        BROADCAST_WARN_THRESHOLD, BroadcastRange, ENTERPRISE_BROADCAST_LIMIT, Invocation,
        broadcast_guard, evaluate_broadcast_guard, is_broadcast_restricted,
        matching_slash_candidates, parse_dnd_minutes,
    };

    #[test]
    fn parses_dnd_slash_command_durations() {
        let cases: &[(&str, Option<Option<u32>>)] = &[
            ("", Some(Some(60))),
            ("   ", Some(Some(60))),
            ("off", Some(None)),
            ("0", Some(None)),
            ("RESUME", Some(None)),
            ("30", Some(Some(30))),
            ("45m", Some(Some(45))),
            ("2h", Some(Some(120))),
            ("1h30m", Some(Some(90))),
            ("1h 30", Some(Some(90))),
            ("25h", Some(Some(1440))),
            ("9999", Some(Some(1440))),
            ("0m", None),
            ("0h", None),
            ("h", None),
            ("m", None),
            ("banana", None),
        ];
        for &(input, expected) in cases {
            assert_eq!(parse_dnd_minutes(input), expected, "input={input:?}");
        }
    }

    #[test]
    fn is_broadcast_restricted_covers_all_property_sources() {
        let base = Conversation {
            id: ChannelId::from("C1"),
            name: Some("ops".into()),
            is_channel: true,
            ..Default::default()
        };
        let with_extra = |props: serde_json::Value| {
            let mut c = base.clone();
            c.extra.insert("properties".into(), props);
            c
        };
        let mut via_struct = base.clone();
        via_struct.properties = Some(ConversationProperties {
            extra: [("at_channel_restricted".into(), json!(true))]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        let mut org_mandatory = base.clone();
        org_mandatory.is_org_mandatory = true;

        let cases = [
            ("plain channel", base.clone(), false),
            ("properties.at_channel_restricted", via_struct, true),
            (
                "extra.can_broadcast=false",
                with_extra(json!({ "can_broadcast": false })),
                true,
            ),
            (
                "extra.can_broadcast=true + null",
                with_extra(json!({ "can_broadcast": true, "broadcast_restricted_to": null })),
                false,
            ),
            (
                "extra.broadcast_restricted_to",
                with_extra(json!({ "broadcast_restricted_to": { "type": ["admin"] } })),
                true,
            ),
            (
                "extra.posting_restricted_to",
                with_extra(json!({ "posting_restricted_to": { "type": ["admin"] } })),
                true,
            ),
            ("is_org_mandatory", org_mandatory, true),
        ];
        for (label, conv, expected) in cases {
            assert_eq!(is_broadcast_restricted(&conv), expected, "{label}");
        }
    }

    #[test]
    fn evaluate_broadcast_guard_respects_admin_exemption_and_fresh_member_count() {
        let mut restricted = Conversation {
            id: ChannelId::from("C1"),
            name: Some("ops".into()),
            is_channel: true,
            ..Default::default()
        };
        restricted.extra.insert(
            "properties".into(),
            json!({ "at_channel_restricted": true }),
        );
        let plain = Conversation {
            id: ChannelId::from("C2"),
            name: Some("general".into()),
            is_channel: true,
            ..Default::default()
        };
        let dm = Conversation {
            id: ChannelId::from("D1"),
            is_im: true,
            ..Default::default()
        };
        let admin = User {
            id: UserId::from("U_ADMIN"),
            is_admin: true,
            ..Default::default()
        };
        let member = User {
            id: UserId::from("U_MEM"),
            ..Default::default()
        };

        type GuardCase<'a> = (
            &'a str,
            &'a Conversation,
            usize,
            Option<&'a User>,
            bool,
            Option<&'a slackless_core::types::ChannelPrefs>,
            Option<(bool, bool, bool)>,
        );
        let prefs_disabled = slackless_core::types::ChannelPrefs {
            enable_at_channel: Some(false),
            ..Default::default()
        };
        let prefs_enabled = slackless_core::types::ChannelPrefs {
            enable_at_channel: Some(true),
            ..Default::default()
        };
        // (label, conv, count, user, is_manager, prefs, expected: Option<(is_restricted, is_large_enterprise, has_note)>)
        let cases: &[GuardCase<'_>] = &[
            (
                "dm never guarded",
                &dm,
                50,
                Some(&member),
                false,
                None,
                None,
            ),
            (
                "below threshold unrestricted",
                &plain,
                BROADCAST_WARN_THRESHOLD - 1,
                Some(&member),
                false,
                None,
                None,
            ),
            (
                "admin in restricted channel is not restricted",
                &restricted,
                1,
                Some(&admin),
                false,
                None,
                Some((false, false, true)),
            ),
            (
                "channel manager in restricted channel is not restricted",
                &restricted,
                1,
                Some(&member),
                true,
                None,
                Some((false, false, true)),
            ),
            (
                "member in restricted channel is restricted",
                &restricted,
                0,
                Some(&member),
                false,
                None,
                Some((true, false, true)),
            ),
            (
                "admin at enterprise limit is not restricted",
                &plain,
                ENTERPRISE_BROADCAST_LIMIT,
                Some(&admin),
                false,
                None,
                Some((false, true, true)),
            ),
            (
                "channel manager at enterprise limit is not restricted",
                &plain,
                ENTERPRISE_BROADCAST_LIMIT,
                Some(&member),
                true,
                None,
                Some((false, true, true)),
            ),
            (
                "listPrefs enable_at_channel=false restricts plain channel for member",
                &plain,
                2,
                Some(&member),
                false,
                Some(&prefs_disabled),
                Some((true, false, true)),
            ),
            (
                "listPrefs enable_at_channel=true clears fallback restriction on small channel",
                &restricted,
                2,
                Some(&member),
                false,
                Some(&prefs_enabled),
                None,
            ),
        ];
        for &(label, conv, count, user, is_mgr, prefs, expected) in cases {
            let got = evaluate_broadcast_guard(
                &BroadcastRange::Channel,
                conv,
                count,
                user,
                is_mgr,
                prefs,
            )
            .map(|g| {
                (
                    g.is_restricted,
                    g.is_large_enterprise,
                    g.restriction_note.is_some(),
                )
            });
            assert_eq!(got, expected, "{label}");
        }

        // `broadcast_guard` prefers `fresh_members` over stale cached `num_members`.
        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        let mut small_cached = plain.clone();
        small_cached.num_members = Some(2);
        fx.channels.push(small_cached);
        let content = crate::composer::content_of("<!channel> heads up", &fx);
        assert!(broadcast_guard(&content, &fx, &plain.id, None, false, None).is_none());
        let with_fresh = broadcast_guard(&content, &fx, &plain.id, Some(12), false, None)
            .expect("fresh_members should trigger guard");
        assert_eq!(with_fresh.member_count, 12);
    }

    #[test]
    fn matching_slash_candidates_dedups_case_insensitively_with_provider_fallbacks() {
        let inv = Invocation {
            name: "deploy".into(),
            args: String::new(),
            command: None,
            app_id: None,
            app_name: None,
            force_builtin: false,
        };
        let cmds = vec![
            AppCommand {
                name: "DEPLOY".into(),
                description: "First".into(),
                usage: String::new(),
                app_id: Some("A1".into()),
                app_name: Some("ShipBot".into()),
            },
            AppCommand {
                name: "deploy".into(),
                description: "Duplicate".into(),
                usage: String::new(),
                app_id: Some("A1".into()),
                app_name: Some("shipbot".into()),
            },
            AppCommand {
                name: "deploy".into(),
                description: "Id only".into(),
                usage: String::new(),
                app_id: Some("A2".into()),
                app_name: None,
            },
            AppCommand {
                name: "deploy".into(),
                description: "Anonymous".into(),
                usage: String::new(),
                app_id: None,
                app_name: None,
            },
        ];
        let labels: Vec<String> = matching_slash_candidates(&inv, &cmds)
            .into_iter()
            .map(|c| c.provider_label)
            .collect();
        assert_eq!(labels, vec!["ShipBot", "App (A2)", "Workspace app"]);
    }

    #[gpui_kit::gpui::test]
    fn toggle_pin_from_pins_surface_unpins_unconditionally_even_without_pinned_to(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Message, Team, TeamId, Ts};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, MessageAction, MessageSurface, MessageTarget};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let ch = ChannelId::from("C0PINS");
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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle.drain_commands();

        let ts = Ts::from("1700000999.000100");
        let unhydrated_msg = Message {
            ts: ts.clone(),
            text: "Pinned without pinned_to".into(),
            pinned_to: Vec::new(),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Pins,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    unhydrated_msg,
                    MessageAction::TogglePin,
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();

        let cmds = handle.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::SetPinned {
                    channel,
                    ts: got_ts,
                    pinned: false,
                }) if channel == &ch && got_ts == &ts
            )),
            "TogglePin on MessageSurface::Pins must always emit SetPinned(pinned: false): {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::SetPinned { pinned: true, .. })
            )),
            "TogglePin on MessageSurface::Pins must never re-pin: {cmds:?}"
        );
    }

    #[gpui_kit::gpui::test]
    fn schedule_at_strips_tracking_params_guards_secrets_and_shrug_sends_rich_mention(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Block, RichTextContainer, RichTextElement, Team, TeamId};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, ScheduleSpec};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let ch = ChannelId::from("C0SCHED");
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
                        id: ch.clone(),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            store
                .upsert_user(
                    &team_id,
                    &User {
                        id: UserId::from("U01ALICE"),
                        name: "alice".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert alice");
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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle.drain_commands();

        // 1. `schedule_at` strips tracking params from both ScheduleMessage and the stored Entry.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: "Check https://example.com/post?utm_source=twitter and https://example.com/b?fbclid=abc"
                            .into(),
                        post_at: 1_900_000_000,
                        when_label: "later".into(),
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let cmds = handle.drain_commands();
        let sched_content = cmds
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel,
                    post_at: 1_900_000_000,
                    content,
                    ..
                }) if channel == &ch => Some(content.clone()),
                _ => None,
            })
            .expect("ScheduleMessage command emitted");
        assert!(
            !sched_content.text.contains("utm_source") && !sched_content.text.contains("fbclid"),
            "tracking params must be stripped from ScheduleMessage: {:?}",
            sched_content.text
        );
        assert_eq!(
            sched_content.text,
            "Check https://example.com/post and https://example.com/b"
        );
        let stored_entries =
            vcx.read(|cx| app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch));
        assert_eq!(stored_entries.len(), 1);
        assert_eq!(
            stored_entries[0].1.text,
            "Check https://example.com/post and https://example.com/b"
        );

        // 1b. `schedule_at` receiving mrkdwn-escaped multi-param URLs from `Doc::to_draft()`
        //     strips tracking params cleanly in both parameter orders without `amp%3B` corruption.
        let escaped_draft = crate::editor::Doc::from(
            "Check https://example.com/post?utm_source=twitter&id=42 and https://example.com/other?id=42&utm_source=twitter",
        )
        .to_draft();
        assert!(
            escaped_draft.contains("&amp;"),
            "Doc::to_draft() must emit mrkdwn-escaped &amp; in multi-param URLs: {escaped_draft:?}"
        );
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: escaped_draft,
                        post_at: 1_900_000_100,
                        when_label: "later".into(),
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let multi_cmds = handle.drain_commands();
        let multi_content = multi_cmds
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel,
                    post_at: 1_900_000_100,
                    content,
                    ..
                }) if channel == &ch => Some(content.clone()),
                _ => None,
            })
            .expect("multi-param ScheduleMessage emitted");
        assert!(
            !multi_content.text.contains("utm_source") && !multi_content.text.contains("amp%3B"),
            "multi-param URL must not retain utm_source or corrupt to amp%3B: {:?}",
            multi_content.text
        );
        assert_eq!(
            multi_content.text,
            "Check https://example.com/post?id=42 and https://example.com/other?id=42"
        );
        let multi_entries =
            vcx.read(|cx| app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch));
        let multi_entry = multi_entries
            .iter()
            .find(|(_, e)| e.at == 1_900_000_100)
            .expect("stored multi-param scheduled entry");
        assert!(
            !multi_entry.1.text.contains("utm_source") && !multi_entry.1.text.contains("amp%3B"),
            "stored scheduled entry must not retain utm_source or corrupt to amp%3B: {:?}",
            multi_entry.1.text
        );
        assert_eq!(
            multi_entry.1.text,
            "Check https://example.com/post?id=42 and https://example.com/other?id=42"
        );

        // 2. `schedule_at` with a secret opens confirmation dialog, blocks ScheduleMessage,
        //    restores the draft on cancel, and schedules only after confirmation.
        let secret_text = format!("deploy with AKIA{}", "IOSFODNN7EXAMPLE");
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: secret_text.clone(),
                        post_at: 1_900_000_600,
                        when_label: "tomorrow".into(),
                    },
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "schedule_at with secret must open confirmation dialog"
            );
        });
        assert!(
            !handle.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage { .. })
            )),
            "ScheduleMessage must be blocked before secret confirmation"
        );
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(
            !handle.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage { .. })
            )),
            "canceling secret dialog must not emit ScheduleMessage"
        );
        assert_eq!(
            vcx.read(|cx| app.read(cx).composer.read(cx).text()),
            secret_text,
            "canceling secret schedule dialog must restore draft cleanly"
        );

        // Confirming the dialog dispatches ScheduleMessage.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: secret_text.clone(),
                        post_at: 1_900_000_700,
                        when_label: "tomorrow".into(),
                    },
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(
            handle.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    post_at: 1_900_000_700,
                    ..
                })
            )),
            "confirming secret dialog must emit ScheduleMessage"
        );

        // 3. `/shrug <@U01ALICE>` emits rich_text with a real User mention element.
        let shrug_inv = crate::slash::parse("/shrug <@U01ALICE>").expect("valid /shrug");
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.run_slash(&shrug_inv, None, window, cx);
            });
        });
        vcx.run_until_parked();
        let sent_cmds = handle.drain_commands();
        let shrug_sent = sent_cmds
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::SendMessage { content, .. }) => {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("/shrug must emit SendMessage");
        assert!(shrug_sent.text.contains("<@U01ALICE>"));
        assert!(shrug_sent.text.contains(crate::slash::SHRUG));
        let has_user_el = shrug_sent.blocks.iter().any(|block| {
            let Block::RichText(rt) = block else {
                return false;
            };
            rt.elements.iter().any(|container| {
                let RichTextContainer::Section(sec) = container else {
                    return false;
                };
                sec.elements.iter().any(
                    |el| matches!(el, RichTextElement::User(u) if u.user_id.as_str() == "U01ALICE"),
                )
            })
        });
        assert!(
            has_user_el,
            "/shrug must emit rich_text User mention for U01ALICE: {:?}",
            shrug_sent.blocks
        );
    }

    #[gpui_kit::gpui::test]
    fn schedule_secret_cancel_preserves_thread_reply_and_routes_cross_workspace_cleanly(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::api::MessageContent;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Message, Team, TeamId, Ts};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, PendingSchedule, ScheduleSpec};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_bridge = |team: &str, name: &str, ch_id: &str, cx: &mut gpui::App| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from(team);
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: name.into(),
                        domain: name.to_ascii_lowercase(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from(ch_id),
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
                workspace_url: format!("https://{}.slack.com", name.to_ascii_lowercase()),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        };

        let ch_a = ChannelId::from("C0WS_A");
        let ch_b = ChannelId::from("C0WS_B");
        let (bridge_a, handle_a) = cx.update(|cx| make_bridge("T0WS_A", "Alpha", "C0WS_A", cx));
        let (bridge_b, handle_b) = cx.update(|cx| make_bridge("T0WS_B", "Beta", "C0WS_B", cx));

        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0WS_A"),
                name: "Alpha".into(),
                domain: "alpha".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0WS_B"),
                name: "Beta".into(),
                domain: "beta".into(),
                ..Default::default()
            },
        ]);
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx_a), vec![bridge_a, bridge_b], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        // 1. Canceling a scheduled thread reply restores the draft via `restore_reply_draft`
        //    without deleting an earlier sent reply in `pending_optimistic`.
        let root_ts = Ts::from("1700097000.000100");
        let secret_reply = format!("thread secret AKIA{}", "IOSFODNN7EXAMPLE");
        vcx.update(|window, cx| {
            let thread = app.read(cx).thread.clone();
            let root = Message {
                ts: root_ts.clone(),
                user: Some(UserId::from("U0ME")),
                text: "root".into(),
                ..Default::default()
            };
            thread.update(cx, |panel, cx| {
                panel.open(ch_a.clone(), root_ts.clone(), Some(root.clone()), cx);
                panel.set_thread(ch_a.clone(), root_ts.clone(), vec![root], cx);
                panel.reply_for_test(MessageContent::plain("prior normal reply"), cx);
                assert_eq!(panel.reply_count_for_test(), 1);
            });
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch_a.clone(),
                        thread_ts: Some(root_ts.clone()),
                        text: secret_reply.clone(),
                        post_at: 1_900_000_800,
                        when_label: "later".into(),
                    },
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let panel = app.read(cx).thread.read(cx);
            assert_eq!(
                panel.reply_count_for_test(),
                1,
                "canceling scheduled thread reply must NOT delete an earlier optimistic reply"
            );
            assert_eq!(
                panel.composer_text_for_test(cx),
                secret_reply,
                "canceling scheduled thread reply must restore its draft into the thread composer"
            );
        });

        // 2. Switching to workspace 1 before confirm / cancel routes ScheduleMessage, Entry,
        //    draft persistence, SyncDraft, and thread drafts to origin workspace 0 without
        //    touching workspace 1.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(1, window, cx);
                assert_eq!(a.workspace, 1);
                a.composer
                    .update(cx, |c, cx| c.load_draft("workspace B active draft", cx));
            });
        });
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.finish_schedule_at(
                    PendingSchedule {
                        workspace: 0,
                        spec: ScheduleSpec {
                            channel: ch_a.clone(),
                            thread_ts: None,
                            text: "ws A scheduled".into(),
                            post_at: 1_900_000_900,
                            when_label: "later".into(),
                        },
                        content: MessageContent::plain("ws A scheduled"),
                        entry_text: "ws A scheduled".into(),
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let cmds_a = handle_a.drain_commands();
        let cmds_b = handle_b.drain_commands();
        assert!(
            cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel,
                    post_at: 1_900_000_900,
                    ..
                }) if channel == &ch_a
            )),
            "confirming schedule for origin workspace 0 must dispatch to workspace 0 bridge: {cmds_a:?}"
        );
        assert!(
            !cmds_b.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage { .. })
            )),
            "confirming schedule for origin workspace 0 must NOT dispatch to workspace 1 bridge: {cmds_b:?}"
        );
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.drafts.read(cx).scheduled_for_channel(0, &ch_a).len(), 1);
            assert!(a.drafts.read(cx).scheduled_for_channel(1, &ch_a).is_empty());
            assert!(a.drafts.read(cx).scheduled_for_channel(1, &ch_b).is_empty());
            assert_eq!(a.composer.read(cx).text(), "workspace B active draft");
        });

        // Cancel channel schedule for parked workspace 0: must save draft under workspace 0 and
        // sync to workspace 0's bridge without touching workspace 1's composer or bridge.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.restore_canceled_schedule(
                    0,
                    ScheduleSpec {
                        channel: ch_a.clone(),
                        thread_ts: None,
                        text: "canceled ws A channel draft".into(),
                        post_at: 1_900_000_950,
                        when_label: "later".into(),
                    },
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let cancel_cmds_a = handle_a.drain_commands();
        let cancel_cmds_b = handle_b.drain_commands();
        assert!(
            cancel_cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::SyncDraft { channel, text })
                    if channel == &ch_a && text == "canceled ws A channel draft"
            )),
            "canceling parked workspace 0 schedule must SyncDraft on workspace 0 bridge: {cancel_cmds_a:?}"
        );
        assert!(
            !cancel_cmds_b
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::SyncDraft { .. }))),
            "canceling parked workspace 0 schedule must NOT SyncDraft on workspace 1 bridge: {cancel_cmds_b:?}"
        );
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(
                a.composer.read(cx).text(),
                "workspace B active draft",
                "workspace 1's active composer must not be overwritten"
            );
            assert_eq!(
                a.drafts.read(cx).draft(0, &ch_a).as_deref(),
                Some("canceled ws A channel draft")
            );
        });

        // Cancel thread schedule for parked workspace 0: must store in workspace 0's parked
        // ThreadPanel without touching workspace 1's ThreadPanel.
        let other_thread_ts = Ts::from("1700097500.000100");
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.restore_canceled_schedule(
                    0,
                    ScheduleSpec {
                        channel: ch_a.clone(),
                        thread_ts: Some(other_thread_ts.clone()),
                        text: "canceled ws A thread draft".into(),
                        post_at: 1_900_000_960,
                        when_label: "later".into(),
                    },
                    cx,
                );
            });
        });
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.thread.read(cx).composer_text_for_test(cx), "");
            let parked_thread = a.slots[0]
                .parked
                .as_ref()
                .expect("workspace 0 parked")
                .views
                .thread
                .read(cx);
            assert_eq!(
                parked_thread
                    .draft_for_test(&ch_a, &other_thread_ts)
                    .as_deref(),
                Some("canceled ws A thread draft")
            );
        });

        // Switching back to workspace 0 loads the restored channel draft into the composer.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(0, window, cx);
                assert_eq!(a.workspace, 0);
                assert_eq!(a.composer.read(cx).text(), "canceled ws A channel draft");
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn pick_reaction_mark_unread_search_pin_and_save_reply_work_off_lru_cache(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Message, Team, TeamId, Ts};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, EmojiChoice, MessageSurface, MessageTarget, PickerTarget};
        use crate::actions::MessageAction;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0AUX");
        let ch = ChannelId::from("C0AUX");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "Aux".into(),
                    domain: "aux".into(),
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
            workspace_url: "https://aux.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, handle) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle.drain_commands();

        // Older pin & search hit NOT in MessageList's in-memory cache.
        let old_pin_ts = Ts::from("1600000100.000100");
        let old_pin = Message {
            ts: old_pin_ts.clone(),
            user: Some(UserId::from("U0PEER")),
            text: "ancient pinned message".into(),
            ..Default::default()
        };
        let search_ts = Ts::from("1600000200.000100");
        let search_msg = Message {
            ts: search_ts.clone(),
            user: Some(UserId::from("U0PEER")),
            text: "ancient search hit".into(),
            ..Default::default()
        };
        let reply_root = Ts::from("1600000300.000100");
        let reply_ts = Ts::from("1600000301.000200");
        let reply_msg = Message {
            ts: reply_ts.clone(),
            thread_ts: Some(reply_root.clone()),
            user: Some(UserId::from("U0PEER")),
            text: "saved thread reply".into(),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.ws.pins.insert(ch.clone(), Ok(vec![old_pin.clone()]));
                a.results.update(cx, |s, _| {
                    s.push_remote_hit_for_test(ch.clone(), search_msg.clone());
                });
                assert!(!a.messages.read(cx).has_message(&ch, &old_pin_ts));
                assert!(!a.messages.read(cx).has_message(&ch, &search_ts));

                // 1. PickReaction on older pin mutates ws.pins AND dispatches AddReaction.
                a.open_picker(
                    PickerTarget::Message {
                        channel: ch.clone(),
                        ts: old_pin_ts.clone(),
                    },
                    gpui::point(gpui::px(40.), gpui::px(40.)),
                    window,
                    cx,
                );
                a.pick_emoji(
                    &EmojiChoice {
                        name: "fire".into(),
                        glyph: None,
                    },
                    window,
                    cx,
                );
                let pin_reactions = &a
                    .ws
                    .pins
                    .get(&ch)
                    .and_then(|r| r.as_ref().ok())
                    .expect("pins present")[0]
                    .reactions;
                assert!(
                    pin_reactions.iter().any(|r| r.name == "fire"),
                    "PickReaction must update ws.pins row"
                );

                // 2. PickReaction on search hit mutates SearchView AND dispatches AddReaction.
                a.open_picker(
                    PickerTarget::Message {
                        channel: ch.clone(),
                        ts: search_ts.clone(),
                    },
                    gpui::point(gpui::px(40.), gpui::px(40.)),
                    window,
                    cx,
                );
                a.pick_emoji(
                    &EmojiChoice {
                        name: "rocket".into(),
                        glyph: None,
                    },
                    window,
                    cx,
                );
                assert!(
                    a.results
                        .read(cx)
                        .remote_message_for_test(&ch, &search_ts)
                        .expect("search hit present")
                        .reactions
                        .iter()
                        .any(|r| r.name == "rocket"),
                    "PickReaction must update SearchView hit"
                );

                // 3. ToggleReaction + TogglePin on MessageSurface::Search updates SearchView.
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Search,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    search_msg.clone(),
                    MessageAction::ToggleReaction("rocket".into()),
                    window,
                    cx,
                );
                assert!(
                    a.results
                        .read(cx)
                        .remote_message_for_test(&ch, &search_ts)
                        .expect("search hit present")
                        .reactions
                        .is_empty(),
                    "ToggleReaction on Search must remove existing reaction from SearchView"
                );
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Search,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    search_msg.clone(),
                    MessageAction::TogglePin,
                    window,
                    cx,
                );
                assert!(
                    a.results
                        .read(cx)
                        .remote_message_for_test(&ch, &search_ts)
                        .expect("search hit present")
                        .pinned_to
                        .contains(&ch),
                    "TogglePin on Search must update pinned_to in SearchView"
                );

                // 4. MarkUnread on Pins and Search uses ts_just_before(&ts), never `ts` itself.
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Pins,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    old_pin.clone(),
                    MessageAction::MarkUnread,
                    window,
                    cx,
                );
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Search,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    search_msg.clone(),
                    MessageAction::MarkUnread,
                    window,
                    cx,
                );

                // 5. SaveForLater on a thread reply records thread_root in LaterView.
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Search,
                        channel: ch.clone(),
                        thread_ts: Some(reply_root.clone()),
                    },
                    reply_msg.clone(),
                    MessageAction::SaveForLater,
                    window,
                    cx,
                );
                assert_eq!(
                    a.later.read(cx).thread_root_for(0, &ch, &reply_ts),
                    Some(reply_root.clone()),
                    "SaveForLater on a thread reply must preserve thread_ts in LaterView"
                );
            });
        });
        vcx.run_until_parked();
        let cmds = handle.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::AddReaction { ts, name, .. })
                    if *ts == old_pin_ts && name == "fire"
            )),
            "PickReaction on older pin must dispatch AddReaction: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::AddReaction { ts, name, .. })
                    if *ts == search_ts && name == "rocket"
            )),
            "PickReaction on search hit must dispatch AddReaction: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::MarkUnread { ts, .. })
                    if *ts == crate::threads_cards::ts_just_before(&old_pin_ts)
            )),
            "MarkUnread on Pins must send ts_just_before(&ts): {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::MarkUnread { ts, .. })
                    if *ts == crate::threads_cards::ts_just_before(&search_ts)
            )),
            "MarkUnread on Search must send ts_just_before(&ts): {cmds:?}"
        );
    }

    #[gpui_kit::gpui::test]
    fn stale_search_hit_does_not_invert_pins_reaction_or_block_pick_emoji(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Message, Reaction, Team, TeamId, Ts};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, EmojiChoice, MessageSurface, MessageTarget, PickerTarget};
        use crate::actions::MessageAction;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0STALE");
        let ch = ChannelId::from("C0STALE");
        let me = UserId::from("U0ME");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "Stale".into(),
                    domain: "stale".into(),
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
            user_id: me.clone(),
            workspace_url: "https://stale.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, handle) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle.drain_commands();

        let ts = Ts::from("1600000900.000100");
        // Fresh Pins row has `"fire"` reacted by me, lacks `"sparkles"` and `"tada"`.
        let fresh_pin = Message {
            ts: ts.clone(),
            user: Some(UserId::from("U0PEER")),
            text: "pinned item".into(),
            reactions: vec![Reaction {
                name: "fire".into(),
                count: 1,
                users: vec![me.clone()],
            }],
            ..Default::default()
        };
        // Stale SearchView hit has the opposite: lacks `"fire"`, still has `"sparkles"` and `"tada"`.
        let stale_search = Message {
            ts: ts.clone(),
            user: Some(UserId::from("U0PEER")),
            text: "pinned item".into(),
            reactions: vec![
                Reaction {
                    name: "sparkles".into(),
                    count: 1,
                    users: vec![me.clone()],
                },
                Reaction {
                    name: "tada".into(),
                    count: 1,
                    users: vec![me],
                },
            ],
            ..Default::default()
        };

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.ws.pins.insert(ch.clone(), Ok(vec![fresh_pin.clone()]));
                a.results.update(cx, |s, _| {
                    s.push_remote_hit_for_test(ch.clone(), stale_search);
                });

                // 1. Clicking `"fire"` on Pins must REMOVE it despite stale SearchView lacking it.
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Pins,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    fresh_pin.clone(),
                    MessageAction::ToggleReaction("fire".into()),
                    window,
                    cx,
                );
                let pin_after = &a
                    .ws
                    .pins
                    .get(&ch)
                    .and_then(|r| r.as_ref().ok())
                    .expect("pins")[0];
                assert!(
                    !pin_after.reactions.iter().any(|r| r.name == "fire"),
                    "Pins toggle must remove existing fire reaction"
                );
                assert!(
                    !a.results
                        .read(cx)
                        .remote_message_for_test(&ch, &ts)
                        .expect("search hit")
                        .reactions
                        .iter()
                        .any(|r| r.name == "fire"),
                    "SearchView must match Pins direction (not invert stale hit to add fire)"
                );

                // 2. Clicking `"sparkles"` on Pins must ADD it despite stale SearchView having it.
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Pins,
                        channel: ch.clone(),
                        thread_ts: None,
                    },
                    fresh_pin,
                    MessageAction::ToggleReaction("sparkles".into()),
                    window,
                    cx,
                );
                let pin_after2 = &a
                    .ws
                    .pins
                    .get(&ch)
                    .and_then(|r| r.as_ref().ok())
                    .expect("pins")[0];
                assert!(
                    pin_after2.reactions.iter().any(|r| r.name == "sparkles"),
                    "Pins toggle must add missing sparkles reaction"
                );
                assert!(
                    a.results
                        .read(cx)
                        .remote_message_for_test(&ch, &ts)
                        .expect("search hit")
                        .reactions
                        .iter()
                        .any(|r| r.name == "sparkles"),
                    "SearchView must keep sparkles reaction when Pins adds it"
                );

                // 3. `pick_emoji("tada")` must still post AddReaction when Pins adds it even if
                //    stale SearchView already had `"tada"` (`added_pin == Some(true)`).
                a.open_picker(
                    PickerTarget::Message {
                        channel: ch.clone(),
                        ts: ts.clone(),
                    },
                    gpui::point(gpui::px(40.), gpui::px(40.)),
                    window,
                    cx,
                );
                a.pick_emoji(
                    &EmojiChoice {
                        name: "tada".into(),
                        glyph: None,
                    },
                    window,
                    cx,
                );
                let pin_after3 = &a
                    .ws
                    .pins
                    .get(&ch)
                    .and_then(|r| r.as_ref().ok())
                    .expect("pins")[0];
                assert!(
                    pin_after3.reactions.iter().any(|r| r.name == "tada"),
                    "pick_emoji must add tada to Pins"
                );
            });
        });
        vcx.run_until_parked();
        let cmds = handle.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::RemoveReaction { ts: got, name, .. })
                    if *got == ts && name == "fire"
            )),
            "Pins click on existing fire must emit RemoveReaction even when SearchView is stale: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::AddReaction { ts: got, name, .. })
                    if *got == ts && name == "sparkles"
            )),
            "Pins click on missing sparkles must emit AddReaction even when SearchView is stale: {cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::AddReaction { ts: got, name, .. })
                    if *got == ts && name == "tada"
            )),
            "pick_emoji must emit AddReaction when added to Pins despite stale SearchView hit: {cmds:?}"
        );
    }

    #[gpui_kit::gpui::test]
    fn switch_workspace_restores_pending_secret_send_guards_for_scheduled_and_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::api::MessageContent;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Team, TeamId};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, OutgoingMessage, OutgoingOrigin};
        use crate::drafts::{DraftsEvent, Entry};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_bridge = |team: &str, name: &str, ch_id: &str, cx: &mut gpui::App| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from(team);
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: name.into(),
                        domain: name.to_ascii_lowercase(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from(ch_id),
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
                workspace_url: format!("https://{}.slack.com", name.to_ascii_lowercase()),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        };

        let ch_a = ChannelId::from("C0GUARD_A");
        let ch_b = ChannelId::from("C0GUARD_B");
        let (bridge_a, handle_a) =
            cx.update(|cx| make_bridge("T0GUARD_A", "Alpha", "C0GUARD_A", cx));
        let (bridge_b, handle_b) =
            cx.update(|cx| make_bridge("T0GUARD_B", "Beta", "C0GUARD_B", cx));

        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0GUARD_A"),
                name: "Alpha".into(),
                domain: "alpha".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0GUARD_B"),
                name: "Beta".into(),
                domain: "beta".into(),
                ..Default::default()
            },
        ]);
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx_a), vec![bridge_a, bridge_b], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        let secret_scheduled = format!("scheduled AKIA{}", "IOSFODNN7EXAMPLE");
        let secret_composer = format!("composer AKIA{}", "IOSFODNN7EXAMPLE");

        // 1. Trigger `confirm_secret_send` from `DraftsEvent::SendNow` in Workspace 0, then
        //    switch to Workspace 1: Workspace 0's scheduled entry must be restored in DraftsView.
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| {
                d.schedule(
                    Entry {
                        id: Some("Q_SEC".into()),
                        workspace: 0,
                        channel: ch_a.clone(),
                        thread_ts: None,
                        label: "#general".into(),
                        text: secret_scheduled.clone(),
                        at: 1_900_001_000,
                    },
                    cx,
                );
            });
            let entry = drafts
                .update(cx, |d, cx| d.take_scheduled(0, cx))
                .expect("take scheduled entry");
            drafts.update(cx, |_, cx| cx.emit(DraftsEvent::SendNow(entry)));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "DraftsEvent::SendNow with secret must open confirm_secret_send dialog"
            );
            assert!(
                app.read(cx)
                    .drafts
                    .read(cx)
                    .scheduled_for_channel(0, &ch_a)
                    .is_empty(),
                "SendNow removes scheduled entry while confirmation dialog is open"
            );

            app.update(cx, |a, cx| a.switch_workspace(1, window, cx));
            let _ = window.draw(cx);
            assert!(!window.has_active_dialog(cx));
            assert_eq!(app.read(cx).workspace, 1);
            let restored = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(
                restored.len(),
                1,
                "switching workspace while SendNow secret guard is open must restore scheduled entry"
            );
            assert_eq!(restored[0].1.id.as_deref(), Some("Q_SEC"));
            assert_eq!(restored[0].1.text, secret_scheduled);
        });
        vcx.run_until_parked();
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::SendMessage { .. }
                        | MessagingCommand::DeleteScheduledMessage { .. }
                )
            )),
            "switching workspace must not dispatch or delete the guarded scheduled message"
        );
        handle_b.drain_commands();

        // 2. Switch back to Workspace 0, trigger `confirm_secret_send` from Composer, then switch
        //    to Workspace 1: Workspace 0's composer draft must be preserved without leaking into
        //    Workspace 1.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(0, window, cx);
                assert_eq!(a.workspace, 0);
                a.send(MessageContent::plain(secret_composer.clone()), window, cx);
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "Composer send with secret must open confirm_secret_send dialog"
            );

            app.update(cx, |a, cx| a.switch_workspace(1, window, cx));
            let _ = window.draw(cx);
            assert!(!window.has_active_dialog(cx));
            assert_eq!(app.read(cx).workspace, 1);
            assert_eq!(
                app.read(cx).composer.read(cx).text(),
                "",
                "Workspace 0's restored draft must not leak into Workspace 1's composer"
            );
            assert_eq!(
                app.read(cx).drafts.read(cx).draft(0, &ch_a).as_deref(),
                Some(secret_composer.as_str()),
                "Workspace 0's composer draft must be preserved in DraftsView across workspace switch"
            );
            // Scheduled entry from step 1 must still be intact too.
            assert_eq!(
                app.read(cx)
                    .drafts
                    .read(cx)
                    .scheduled_for_channel(0, &ch_a)
                    .len(),
                1
            );
        });
        vcx.run_until_parked();
        assert!(
            !handle_a
                .drain_commands()
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::SendMessage { .. }))),
            "switching workspace must not send the guarded composer message"
        );
        handle_b.drain_commands();

        // Returning to Workspace 0 reloads the preserved draft right into the active composer.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(0, window, cx);
                assert_eq!(a.composer.read(cx).text(), secret_composer);
                // Switch back to Workspace 1 to verify direct cross-workspace dispatch/restore
                // isolation on `OutgoingMessage.workspace`.
                a.switch_workspace(1, window, cx);
                a.composer
                    .update(cx, |c, cx| c.load_draft("ws B active composer", cx));
            });
        });
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        // 3. Direct `dispatch` and `restore_canceled_send` for parked workspace 0 while viewing
        //    workspace 1 must target workspace 0's bridge & drafts without touching workspace 1.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.dispatch(
                    OutgoingMessage {
                        workspace: 0,
                        channel: ch_a.clone(),
                        thread_ts: None,
                        broadcast: false,
                        content: MessageContent::plain("dispatched to ws A"),
                        files: None,
                        origin: OutgoingOrigin::External,
                    },
                    cx,
                );
                a.restore_canceled_send(
                    OutgoingMessage {
                        workspace: 0,
                        channel: ch_a.clone(),
                        thread_ts: None,
                        broadcast: false,
                        content: MessageContent::plain("restored to ws A draft"),
                        files: None,
                        origin: OutgoingOrigin::MainComposer,
                    },
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let cmds_a = handle_a.drain_commands();
        let cmds_b = handle_b.drain_commands();
        assert!(
            cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::SendMessage { channel, content, .. })
                    if channel == &ch_a && content.text == "dispatched to ws A"
            )),
            "dispatch with workspace: 0 must send via workspace 0 bridge: {cmds_a:?}"
        );
        assert!(
            cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::SyncDraft { channel, text })
                    if channel == &ch_a && text == "restored to ws A draft"
            )),
            "restore_canceled_send with workspace: 0 must SyncDraft via workspace 0 bridge: {cmds_a:?}"
        );
        assert!(
            !cmds_b.iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::SendMessage { .. } | MessagingCommand::SyncDraft { .. }
                )
            )),
            "workspace 0 dispatch/restore must never emit commands on workspace 1 bridge: {cmds_b:?}"
        );
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.composer.read(cx).text(), "ws B active composer");
            assert_eq!(
                a.drafts.read(cx).draft(0, &ch_a).as_deref(),
                Some("restored to ws A draft")
            );
            assert!(a.drafts.read(cx).draft(1, &ch_b).is_none());
        });
    }

    #[gpui_kit::gpui::test]
    fn edit_scheduled_message_updates_text_with_guards_and_preserves_on_cancel(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Team, TeamId};
        use slackless_core::{Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge};
        use crate::drafts::{DraftsEvent, Entry, now_secs};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_bridge = |team: &str, name: &str, ch_id: &str, cx: &mut gpui::App| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from(team);
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: name.into(),
                        domain: name.to_ascii_lowercase(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from(ch_id),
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
                workspace_url: format!("https://{}.slack.com", name.to_ascii_lowercase()),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        };

        let ch_a = ChannelId::from("C0EDIT_A");
        let (bridge_a, handle_a) = cx.update(|cx| make_bridge("T0EDIT_A", "Alpha", "C0EDIT_A", cx));
        let (bridge_b, handle_b) = cx.update(|cx| make_bridge("T0EDIT_B", "Beta", "C0EDIT_B", cx));

        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0EDIT_A"),
                name: "Alpha".into(),
                domain: "alpha".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0EDIT_B"),
                name: "Beta".into(),
                domain: "beta".into(),
                ..Default::default()
            },
        ]);
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx_a), vec![bridge_a, bridge_b], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        let post_at = now_secs() + 48 * 3_600;
        let entry = Entry {
            id: Some("Q_EDIT_1".into()),
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "initial note".into(),
            at: post_at,
        };
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(entry.clone(), cx));
        });

        // 1. Canceling the edit dialog leaves the original entry intact and emits no commands.
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |_, cx| {
                cx.emit(DraftsEvent::EditScheduled(entry.clone()))
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "DraftsEvent::EditScheduled must open edit dialog"
            );
        });
        let cancel_pt = vcx
            .debug_bounds("sched-edit-cancel")
            .expect("sched-edit-cancel button")
            .center();
        vcx.simulate_click(cancel_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_EDIT_1"));
            assert_eq!(rows[0].1.text, "initial note");
        });
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::DeleteScheduledMessage { .. }
                        | MessagingCommand::ScheduleMessage { .. }
                )
            )),
            "canceling edit dialog must not delete or reschedule"
        );

        // 2. Saving edited text with a secret opens confirmation; canceling the secret dialog
        //    must NEVER delete the original scheduled message or emit ScheduleMessage.
        let secret_suffix = format!(" AKIA{}", "IOSFODNN7EXAMPLE");
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |_, cx| {
                cx.emit(DraftsEvent::EditScheduled(entry.clone()))
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_input(&secret_suffix);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let save_pt = vcx
            .debug_bounds("sched-edit-save")
            .expect("sched-edit-save button")
            .center();
        vcx.simulate_click(save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "secret in edited scheduled message must open confirmation dialog"
            );
        });
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::DeleteScheduledMessage { .. }
                        | MessagingCommand::ScheduleMessage { .. }
                )
            )),
            "DeleteScheduledMessage and ScheduleMessage must wait for secret confirmation"
        );
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_EDIT_1"));
            assert_eq!(rows[0].1.text, "initial note");
        });
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::DeleteScheduledMessage { .. }
                        | MessagingCommand::ScheduleMessage { .. }
                )
            )),
            "canceling secret confirmation must leave original scheduled message intact"
        );

        // 3. Confirming the secret dialog (while viewing workspace 1) is schedule-first:
        //    only ScheduleMessage (with stripped tracking params) is sent to workspace 0, while
        //    Q_EDIT_1 stays intact until Event::MessageScheduled confirms the replacement on the
        //    background workspace and triggers DeleteScheduledMessage(Q_EDIT_1).
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(1, window, cx);
                a.edit_scheduled_message(entry.clone(), window, cx);
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        handle_a.drain_commands();
        handle_b.drain_commands();
        vcx.simulate_input(&format!(
            " https://example.com/doc?utm_source=tw&id=7{secret_suffix}"
        ));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let save_pt2 = vcx
            .debug_bounds("sched-edit-save")
            .expect("sched-edit-save button")
            .center();
        vcx.simulate_click(save_pt2, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        let cmds_a = handle_a.drain_commands();
        let cmds_b = handle_b.drain_commands();
        assert!(
            !cmds_b.iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::DeleteScheduledMessage { .. }
                        | MessagingCommand::ScheduleMessage { .. }
                )
            )),
            "editing workspace 0 scheduled entry must not dispatch to workspace 1: {cmds_b:?}"
        );
        assert!(
            !cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "schedule-first edit must NOT delete Q_EDIT_1 before Event::MessageScheduled confirms: {cmds_a:?}"
        );
        let edited_content = cmds_a
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel,
                    post_at: got_at,
                    content,
                    thread_ts: None,
                }) if channel == &ch_a && *got_at == post_at => Some(content.clone()),
                _ => None,
            })
            .expect("confirmed edit must schedule replacement at same post_at on workspace 0");
        assert!(
            edited_content.text.contains("initial note")
                && edited_content.text.contains("https://example.com/doc?id=7")
                && !edited_content.text.contains("utm_source"),
            "edited ScheduleMessage must strip tracking params: {:?}",
            edited_content.text
        );
        // Original entry remains intact in DraftsView until Slack confirms the replacement.
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_EDIT_1"));
            assert_eq!(rows[0].1.text, "initial note");
        });

        // Once Slack confirms the replacement on background workspace 0, DraftsView swaps in
        // Q_EDIT_2 and workspace 0's bridge dispatches DeleteScheduledMessage(Q_EDIT_1).
        vcx.update(|_, cx| {
            handle_a.emit(
                Event::MessageScheduled {
                    channel: ch_a.clone(),
                    scheduled_message_id: "Q_EDIT_2".into(),
                    post_at,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        let confirm_cmds_a = handle_a.drain_commands();
        let confirm_cmds_b = handle_b.drain_commands();
        assert!(
            confirm_cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch_a && scheduled_message_id == "Q_EDIT_1"
            )),
            "Event::MessageScheduled on background workspace 0 must delete old Q_EDIT_1: {confirm_cmds_a:?}"
        );
        assert!(
            !confirm_cmds_b.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "delete-on-confirm must target origin workspace 0, never workspace 1: {confirm_cmds_b:?}"
        );
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_EDIT_2"));
            assert_eq!(rows[0].1.at, post_at);
            assert!(
                rows[0].1.text.contains("https://example.com/doc?id=7")
                    && !rows[0].1.text.contains("utm_source"),
                "DraftsView entry must store stripped updated text: {:?}",
                rows[0].1.text
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn reschedule_scheduled_message_replaces_entry_and_targets_origin_workspace(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Team, TeamId, Ts};
        use slackless_core::{Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge};
        use crate::drafts::{DraftsEvent, Entry, now_secs};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_bridge = |team: &str, name: &str, ch_id: &str, cx: &mut gpui::App| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from(team);
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: name.into(),
                        domain: name.to_ascii_lowercase(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from(ch_id),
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
                workspace_url: format!("https://{}.slack.com", name.to_ascii_lowercase()),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        };

        let ch_a = ChannelId::from("C0RESCHED_A");
        let (bridge_a, handle_a) =
            cx.update(|cx| make_bridge("T0RESCHED_A", "Alpha", "C0RESCHED_A", cx));
        let (bridge_b, handle_b) =
            cx.update(|cx| make_bridge("T0RESCHED_B", "Beta", "C0RESCHED_B", cx));

        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0RESCHED_A"),
                name: "Alpha".into(),
                domain: "alpha".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0RESCHED_B"),
                name: "Beta".into(),
                domain: "beta".into(),
                ..Default::default()
            },
        ]);
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx_a), vec![bridge_a, bridge_b], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        let old_post_at = now_secs() + 48 * 3_600;
        let root_ts = Ts::from("1760000100.000100");
        let top_entry = Entry {
            id: Some("Q_RESCHED_TOP".into()),
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "top-level follow-up".into(),
            at: old_post_at,
        };
        let thread_entry = Entry {
            id: Some("Q_RESCHED_THREAD".into()),
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: Some(root_ts.clone()),
            label: "# general".into(),
            text: "thread follow-up".into(),
            at: old_post_at + 600,
        };
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| {
                d.schedule(top_entry.clone(), cx);
                d.schedule(thread_entry.clone(), cx);
            });
        });

        // 1. Canceling the reschedule picker leaves original entries intact and emits no commands.
        vcx.update(|_, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |_, cx| {
                cx.emit(DraftsEvent::RescheduleScheduled(top_entry.clone()));
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "DraftsEvent::RescheduleScheduled must open custom datetime picker"
            );
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_RESCHED_TOP"));
            assert_eq!(rows[0].1.at, old_post_at);
        });
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::DeleteScheduledMessage { .. }
                        | MessagingCommand::ScheduleMessage { .. }
                )
            )),
            "canceling reschedule dialog must not emit DeleteScheduledMessage or ScheduleMessage"
        );

        // 2. Confirming reschedule for a workspace-0 entry while viewing workspace 1 is
        //    schedule-first: ONLY ScheduleMessage is dispatched to ws 0, keeping Q_RESCHED_TOP
        //    intact until Event::MessageScheduled confirms on background ws 0 and triggers delete.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| a.switch_workspace(1, window, cx));
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |_, cx| {
                cx.emit(DraftsEvent::RescheduleScheduled(top_entry.clone()));
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        handle_a.drain_commands();
        handle_b.drain_commands();
        let save_pt = vcx
            .debug_bounds("custom-datetime-save")
            .expect("custom-datetime-save button")
            .center();
        vcx.simulate_click(save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();

        let cmds_a = handle_a.drain_commands();
        let cmds_b = handle_b.drain_commands();
        assert!(
            !cmds_b.iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::DeleteScheduledMessage { .. }
                        | MessagingCommand::ScheduleMessage { .. }
                )
            )),
            "rescheduling workspace 0 entry must not dispatch to workspace 1: {cmds_b:?}"
        );
        assert!(
            !cmds_a.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "schedule-first reschedule must NOT delete Q_RESCHED_TOP before confirmation: {cmds_a:?}"
        );
        let new_post_at = cmds_a
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel,
                    post_at,
                    content,
                    thread_ts: None,
                }) if channel == &ch_a && content.text == "top-level follow-up" => Some(*post_at),
                _ => None,
            })
            .expect("reschedule must emit ScheduleMessage with preserved text on workspace 0");
        assert!(
            new_post_at > now_secs() && new_post_at != old_post_at,
            "rescheduled post_at must be a new future timestamp: new={new_post_at}, old={old_post_at}"
        );
        vcx.read(|cx| {
            let drafts = app.read(cx).drafts.read(cx);
            assert_eq!(drafts.scheduled_count(), 2);
            let rows = drafts.scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_RESCHED_TOP"));
            assert_eq!(rows[0].1.at, old_post_at);
        });

        // Confirm on background workspace 0 -> swaps entry and dispatches DeleteScheduledMessage.
        vcx.update(|_, cx| {
            handle_a.emit(
                Event::MessageScheduled {
                    channel: ch_a.clone(),
                    scheduled_message_id: "Q_RESCHED_TOP_NEW".into(),
                    post_at: new_post_at,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let confirm_top_cmds = handle_a.drain_commands();
        assert!(
            confirm_top_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch_a && scheduled_message_id == "Q_RESCHED_TOP"
            )),
            "background Event::MessageScheduled must delete old Q_RESCHED_TOP: {confirm_top_cmds:?}"
        );
        vcx.read(|cx| {
            let drafts = app.read(cx).drafts.read(cx);
            assert_eq!(drafts.scheduled_count(), 2);
            let rows = drafts.scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_RESCHED_TOP_NEW"));
            assert_eq!(rows[0].1.text, "top-level follow-up");
            assert_eq!(rows[0].1.at, new_post_at);
        });

        // 3. Rescheduling a scheduled thread reply preserves `thread_ts` cleanly and deletes
        //    Q_RESCHED_THREAD only after Event::MessageScheduled confirms.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.reschedule_scheduled_message(thread_entry.clone(), window, cx);
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        let save_pt2 = vcx
            .debug_bounds("custom-datetime-save")
            .expect("custom-datetime-save button")
            .center();
        vcx.simulate_click(save_pt2, gpui::Modifiers::default());
        vcx.run_until_parked();

        let thread_cmds = handle_a.drain_commands();
        assert!(
            !thread_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "schedule-first thread reschedule must NOT delete Q_RESCHED_THREAD before confirmation: {thread_cmds:?}"
        );
        let new_thread_post_at = thread_cmds
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::ScheduleMessage {
                    channel,
                    post_at,
                    content,
                    thread_ts: Some(got_root),
                }) if channel == &ch_a
                    && *post_at > now_secs()
                    && *post_at != old_post_at + 600
                    && content.text == "thread follow-up"
                    && got_root == &root_ts =>
                {
                    Some(*post_at)
                }
                _ => None,
            })
            .expect("reschedule must preserve thread_ts on replacement ScheduleMessage");

        vcx.update(|_, cx| {
            handle_a.emit(
                Event::MessageScheduled {
                    channel: ch_a.clone(),
                    scheduled_message_id: "Q_RESCHED_THREAD_NEW".into(),
                    post_at: new_thread_post_at,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let confirm_thread_cmds = handle_a.drain_commands();
        assert!(
            confirm_thread_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch_a && scheduled_message_id == "Q_RESCHED_THREAD"
            )),
            "confirmed thread reschedule must delete old Q_RESCHED_THREAD: {confirm_thread_cmds:?}"
        );
        vcx.read(|cx| {
            assert_eq!(app.read(cx).drafts.read(cx).scheduled_count(), 2);
        });
    }

    #[gpui_kit::gpui::test]
    fn scheduled_edit_and_reschedule_safety_invariants(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Team, TeamId};
        use slackless_core::{Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge};
        use crate::drafts::{Entry, now_secs};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let make_bridge = |team: &str, name: &str, ch_id: &str, cx: &mut gpui::App| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            let team_id = TeamId::from(team);
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: name.into(),
                        domain: name.to_ascii_lowercase(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from(ch_id),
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
                workspace_url: format!("https://{}.slack.com", name.to_ascii_lowercase()),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, shared, cx)
        };

        let ch_a = ChannelId::from("C0SAFE_A");
        let (bridge_a, handle_a) = cx.update(|cx| make_bridge("T0SAFE_A", "Alpha", "C0SAFE_A", cx));
        let (bridge_b, handle_b) = cx.update(|cx| make_bridge("T0SAFE_B", "Beta", "C0SAFE_B", cx));

        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0SAFE_A"),
                name: "Alpha".into(),
                domain: "alpha".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0SAFE_B"),
                name: "Beta".into(),
                domain: "beta".into(),
                ..Default::default()
            },
        ]);
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx_a), vec![bridge_a, bridge_b], window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();
        handle_a.drain_commands();
        handle_b.drain_commands();

        let future_at = now_secs() + 48 * 3_600;

        // 1. Live mode blocks opening Edit or Reschedule on an unconfirmed optimistic (`id: None`) entry.
        let optimistic = Entry {
            id: None,
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "still in flight".into(),
            at: future_at,
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(optimistic.clone(), cx));
            app.update(cx, |a, cx| {
                a.edit_scheduled_message(optimistic.clone(), window, cx);
            });
            assert!(
                !window.has_active_dialog(cx),
                "live mode must not open Edit dialog for unconfirmed optimistic entry"
            );
            app.update(cx, |a, cx| {
                a.reschedule_scheduled_message(optimistic.clone(), window, cx);
            });
            assert!(
                !window.has_active_dialog(cx),
                "live mode must not open Reschedule dialog for unconfirmed optimistic entry"
            );
            drafts.update(cx, |d, cx| d.drop_pending_scheduled(0, cx));
        });

        // 2. Expired `entry.at <= now_secs()` is rejected on Edit without modifying or deleting it.
        let past_entry = Entry {
            id: Some("Q_PAST".into()),
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "already due".into(),
            at: now_secs().saturating_sub(60),
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(past_entry.clone(), cx));
            app.update(cx, |a, cx| {
                a.commit_edit_scheduled_message(
                    past_entry.clone(),
                    "edited past text".into(),
                    window,
                    cx,
                );
            });
            let rows = drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_PAST"));
            assert_eq!(rows[0].1.text, "already due");
            drafts.update(cx, |d, cx| {
                let _ = d.take_matching_scheduled(
                    0,
                    &ch_a,
                    past_entry.at,
                    Some("Q_PAST"),
                    None,
                    "already due",
                    cx,
                );
            });
        });
        assert!(
            handle_a.drain_commands().is_empty(),
            "past-time edit must emit no commands"
        );

        // 3. `Event::Error("chat.scheduleMessage: ...")` on BOTH active and background workspaces
        //    keeps the original scheduled entry intact (zero data loss) and never deletes it.
        let live_entry = Entry {
            id: Some("Q_SAFE_1".into()),
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "important reminder".into(),
            at: future_at,
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(live_entry.clone(), cx));
            app.update(cx, |a, cx| {
                a.commit_edit_scheduled_message(
                    live_entry.clone(),
                    "edited reminder".into(),
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let edit_cmds = handle_a.drain_commands();
        assert!(
            edit_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::ScheduleMessage { .. })
            )),
            "edit must send ScheduleMessage first"
        );
        assert!(
            !edit_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "edit must not delete before confirmation"
        );
        // Reject on active workspace 0.
        vcx.update(|_, cx| {
            handle_a.emit(
                Event::Error("chat.scheduleMessage: time_in_past".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "rejected ScheduleMessage must never emit DeleteScheduledMessage"
        );
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_SAFE_1"));
            assert_eq!(rows[0].1.text, "important reminder");
            assert!(app.read(cx).in_flight_schedules.is_empty());
        });

        // Repeat rejection while workspace 0 is in the background (viewing workspace 1).
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(1, window, cx);
                a.commit_reschedule_scheduled_message(
                    live_entry.clone(),
                    future_at + 3_600,
                    "later".into(),
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        handle_a.drain_commands();
        vcx.update(|_, cx| {
            handle_a.emit(
                Event::Error("chat.scheduleMessage: rate_limited".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_SAFE_1"));
            assert_eq!(rows[0].1.at, future_at);
            assert!(app.read(cx).in_flight_schedules.is_empty());
        });

        // 4. Stale entry removed while Edit or Reschedule dialog is open aborts without phantom
        //    re-scheduling.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.switch_workspace(0, window, cx);
                a.edit_scheduled_message(live_entry.clone(), window, cx);
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            // Simulate original entry being delivered/canceled while Edit dialog is open.
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| {
                let _ = d.take_matching_scheduled(
                    0,
                    &ch_a,
                    live_entry.at,
                    Some("Q_SAFE_1"),
                    None,
                    "important reminder",
                    cx,
                );
            });
        });
        handle_a.drain_commands();
        let edit_save_pt = vcx
            .debug_bounds("sched-edit-save")
            .expect("sched-edit-save button")
            .center();
        vcx.simulate_click(edit_save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::ScheduleMessage { .. }
                        | MessagingCommand::DeleteScheduledMessage { .. }
                )
            )),
            "stale Edit must abort without phantom ScheduleMessage or DeleteScheduledMessage"
        );
        vcx.read(|cx| {
            assert_eq!(app.read(cx).drafts.read(cx).scheduled_count(), 0);
        });

        // Same stale-entry check for Reschedule while custom datetime picker is open.
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(live_entry.clone(), cx));
            app.update(cx, |a, cx| {
                a.reschedule_scheduled_message(live_entry.clone(), window, cx);
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            drafts.update(cx, |d, cx| {
                let _ = d.take_matching_scheduled(
                    0,
                    &ch_a,
                    live_entry.at,
                    Some("Q_SAFE_1"),
                    None,
                    "important reminder",
                    cx,
                );
            });
        });
        handle_a.drain_commands();
        let resched_save_pt = vcx
            .debug_bounds("custom-datetime-save")
            .expect("custom-datetime-save button")
            .center();
        vcx.simulate_click(resched_save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(
            !handle_a.drain_commands().iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::ScheduleMessage { .. }
                        | MessagingCommand::DeleteScheduledMessage { .. }
                )
            )),
            "stale Reschedule must abort without phantom ScheduleMessage or DeleteScheduledMessage"
        );
        vcx.read(|cx| {
            assert_eq!(app.read(cx).drafts.read(cx).scheduled_count(), 0);
        });

        // 5. Consistent outgoing transforms on Reschedule: emoticons + tracking-param stripping
        //    match between `ScheduleMessage.content.text` and the confirmed `DraftsView` entry.
        let transform_entry = Entry {
            id: Some("Q_XFORM".into()),
            workspace: 0,
            channel: ch_a.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "Check https://example.com/a?utm_source=x&ok=1 :)".into(),
            at: future_at,
        };
        let new_at = future_at + 7_200;
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.convert_emoticons = true;
                    s.strip_tracking_params = true;
                    prefs.load_settings(s, window, cx);
                });
                a.apply_preferences(window, cx);
            });
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(transform_entry.clone(), cx));
            app.update(cx, |a, cx| {
                a.commit_reschedule_scheduled_message(
                    transform_entry.clone(),
                    new_at,
                    "later".into(),
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let xform_cmds = handle_a.drain_commands();
        let sent_text = xform_cmds
            .iter()
            .find_map(|c| match c {
                Command::Messaging(MessagingCommand::ScheduleMessage { content, .. }) => {
                    Some(content.text.clone())
                }
                _ => None,
            })
            .expect("reschedule must emit ScheduleMessage");
        assert!(
            sent_text.contains("https://example.com/a?ok=1")
                && !sent_text.contains("utm_source")
                && sent_text.contains(":slightly_smiling_face:"),
            "outgoing rescheduled ScheduleMessage must apply transforms: {sent_text:?}"
        );
        vcx.update(|_, cx| {
            handle_a.emit(
                Event::MessageScheduled {
                    channel: ch_a.clone(),
                    scheduled_message_id: "Q_XFORM_NEW".into(),
                    post_at: new_at,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch_a);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.id.as_deref(), Some("Q_XFORM_NEW"));
            assert_eq!(
                rows[0].1.text, "Check https://example.com/a?ok=1 :slightly_smiling_face:",
                "local DraftsView entry text must match transformed outgoing text"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn in_flight_schedule_fifo_guards_against_orphan_id_swap_and_concurrent_error(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Team, TeamId};
        use slackless_core::{Command, Event, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, ScheduleSpec};
        use crate::drafts::{DraftsEvent, Entry, now_secs};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0FIFO");
        let ch = ChannelId::from("C0FIFO");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "Fifo".into(),
                    domain: "fifo".into(),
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
            workspace_url: "https://fifo.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, handle) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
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
        handle.drain_commands();

        let base_at = now_secs() + 48 * 3_600;

        // 1. P1 #1: Canceling the original entry while an Edit replacement is in flight must NOT
        //    re-insert the replacement on Event::MessageScheduled, and must delete the orphaned
        //    replacement ID on Slack.
        let orphan_orig = Entry {
            id: Some("Q_ORPHAN_ORIG".into()),
            workspace: 0,
            channel: ch.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "to be canceled".into(),
            at: base_at,
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(orphan_orig.clone(), cx));
            app.update(cx, |a, cx| {
                a.commit_edit_scheduled_message(
                    orphan_orig.clone(),
                    "edited while canceling".into(),
                    window,
                    cx,
                );
            });
            // User cancels the original entry before Slack confirms the replacement.
            drafts.update(cx, |d, cx| {
                let removed = d
                    .take_matching_scheduled(
                        0,
                        &ch,
                        orphan_orig.at,
                        Some("Q_ORPHAN_ORIG"),
                        None,
                        "to be canceled",
                        cx,
                    )
                    .expect("original must be removed");
                cx.emit(DraftsEvent::CancelScheduled(removed));
            });
        });
        vcx.run_until_parked();
        let cancel_cmds = handle.drain_commands();
        assert!(
            cancel_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch && scheduled_message_id == "Q_ORPHAN_ORIG"
            )),
            "canceling original must delete Q_ORPHAN_ORIG: {cancel_cmds:?}"
        );
        // Late confirmation arrives for the now-orphaned replacement.
        vcx.update(|_, cx| {
            handle.emit(
                Event::MessageScheduled {
                    channel: ch.clone(),
                    scheduled_message_id: "Q_ORPHAN_NEW".into(),
                    post_at: base_at,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let orphan_cmds = handle.drain_commands();
        assert!(
            orphan_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch && scheduled_message_id == "Q_ORPHAN_NEW"
            )),
            "late confirmation for canceled original must delete orphaned Q_ORPHAN_NEW: {orphan_cmds:?}"
        );
        vcx.read(|cx| {
            assert_eq!(
                app.read(cx).drafts.read(cx).scheduled_count(),
                0,
                "orphaned replacement must NOT be inserted into DraftsView"
            );
            assert!(app.read(cx).in_flight_schedules.is_empty());
        });

        // 2. P1 #2: Regular `schedule_at` at T followed by Edit of another confirmed entry at the
        //    same T must match confirmations in strict FIFO order without ID swapping.
        let same_t = base_at + 3_600;
        let existing_t = Entry {
            id: Some("Q_EXIST_T".into()),
            workspace: 0,
            channel: ch.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "existing at T".into(),
            at: same_t,
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(existing_t.clone(), cx));
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: "brand new at T".into(),
                        post_at: same_t,
                        when_label: "later".into(),
                    },
                    window,
                    cx,
                );
                a.commit_edit_scheduled_message(
                    existing_t.clone(),
                    "edited existing at T".into(),
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        handle.drain_commands();

        // First confirmation belongs to `schedule_at` ("brand new at T"): must NOT delete Q_EXIST_T.
        vcx.update(|_, cx| {
            handle.emit(
                Event::MessageScheduled {
                    channel: ch.clone(),
                    scheduled_message_id: "Q_NEW_FIFO".into(),
                    post_at: same_t,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let after_first = handle.drain_commands();
        assert!(
            !after_first.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage { .. })
            )),
            "first FIFO confirmation belongs to schedule_at and must not delete Q_EXIST_T: {after_first:?}"
        );
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch);
            assert_eq!(rows.len(), 2);
            assert!(
                rows.iter()
                    .any(|(_, e)| e.text == "brand new at T" && e.id.as_deref() == Some("Q_NEW_FIFO")),
                "Q_NEW_FIFO must attach to brand new entry: {rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|(_, e)| e.text == "existing at T" && e.id.as_deref() == Some("Q_EXIST_T")),
                "existing entry must stay intact until second confirmation: {rows:?}"
            );
        });

        // Second confirmation belongs to the Edit replacement: swaps Q_EXIST_T -> Q_EDIT_FIFO and
        // deletes Q_EXIST_T.
        vcx.update(|_, cx| {
            handle.emit(
                Event::MessageScheduled {
                    channel: ch.clone(),
                    scheduled_message_id: "Q_EDIT_FIFO".into(),
                    post_at: same_t,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let after_second = handle.drain_commands();
        assert!(
            after_second.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch && scheduled_message_id == "Q_EXIST_T"
            )),
            "second FIFO confirmation must delete Q_EXIST_T: {after_second:?}"
        );
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch);
            assert_eq!(rows.len(), 2);
            assert!(
                rows.iter()
                    .any(|(_, e)| e.text == "brand new at T"
                        && e.id.as_deref() == Some("Q_NEW_FIFO")),
                "brand new entry must retain Q_NEW_FIFO: {rows:?}"
            );
            assert!(
                rows.iter().any(|(_, e)| {
                    e.text == "edited existing at T" && e.id.as_deref() == Some("Q_EDIT_FIFO")
                }),
                "edited entry must receive Q_EDIT_FIFO: {rows:?}"
            );
            assert!(app.read(cx).in_flight_schedules.is_empty());
        });

        // Reverse FIFO ordering: Edit at T2 first, then a new `schedule_at` at T2 that is canceled
        // before either confirms -> first confirmation completes Edit, second deletes canceled new.
        let same_t2 = base_at + 5_400;
        let existing_t2 = Entry {
            id: Some("Q_EXIST_T2".into()),
            workspace: 0,
            channel: ch.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "existing at T2".into(),
            at: same_t2,
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(existing_t2.clone(), cx));
            app.update(cx, |a, cx| {
                a.commit_edit_scheduled_message(
                    existing_t2.clone(),
                    "edited at T2".into(),
                    window,
                    cx,
                );
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: "canceled new at T2".into(),
                        post_at: same_t2,
                        when_label: "later".into(),
                    },
                    window,
                    cx,
                );
            });
            drafts.update(cx, |d, cx| {
                let removed = d
                    .take_matching_scheduled(0, &ch, same_t2, None, None, "canceled new at T2", cx)
                    .expect("optimistic entry must be removed");
                cx.emit(DraftsEvent::CancelScheduled(removed));
            });
        });
        vcx.run_until_parked();
        handle.drain_commands();

        vcx.update(|_, cx| {
            handle.emit(
                Event::MessageScheduled {
                    channel: ch.clone(),
                    scheduled_message_id: "Q_EDIT_T2_NEW".into(),
                    post_at: same_t2,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let rev_cmds1 = handle.drain_commands();
        assert!(
            rev_cmds1.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch && scheduled_message_id == "Q_EXIST_T2"
            )),
            "first confirmation must complete earlier Edit (deleting Q_EXIST_T2), not be stolen by later cancel: {rev_cmds1:?}"
        );
        vcx.update(|_, cx| {
            handle.emit(
                Event::MessageScheduled {
                    channel: ch.clone(),
                    scheduled_message_id: "Q_CANCELED_T2".into(),
                    post_at: same_t2,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let rev_cmds2 = handle.drain_commands();
        assert!(
            rev_cmds2.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch && scheduled_message_id == "Q_CANCELED_T2"
            )),
            "second confirmation must delete the later canceled optimistic request Q_CANCELED_T2: {rev_cmds2:?}"
        );

        // 3. P1 #3: A failing `schedule_at` while an Edit replacement is concurrently in flight on
        //    the same workspace drops ONLY the failed optimistic entry and lets the Edit complete.
        let t_fail = base_at + 7_200;
        let t_edit = base_at + 10_800;
        let edit_target = Entry {
            id: Some("Q_CONCURRENT_ORIG".into()),
            workspace: 0,
            channel: ch.clone(),
            thread_ts: None,
            label: "# general".into(),
            text: "keep me alive".into(),
            at: t_edit,
        };
        vcx.update(|window, cx| {
            let drafts = app.read(cx).drafts.clone();
            drafts.update(cx, |d, cx| d.schedule(edit_target.clone(), cx));
            app.update(cx, |a, cx| {
                a.schedule_at(
                    ScheduleSpec {
                        channel: ch.clone(),
                        thread_ts: None,
                        text: "will fail".into(),
                        post_at: t_fail,
                        when_label: "later".into(),
                    },
                    window,
                    cx,
                );
                a.commit_edit_scheduled_message(
                    edit_target.clone(),
                    "concurrent edit succeeds".into(),
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        handle.drain_commands();

        // First request (`schedule_at`) fails with chat.scheduleMessage error.
        vcx.update(|_, cx| {
            handle.emit(
                Event::Error("chat.scheduleMessage: time_in_past".into()),
                cx,
            );
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch);
            assert!(
                !rows.iter().any(|(_, e)| e.text == "will fail"),
                "failed optimistic entry must be dropped: {rows:?}"
            );
            assert!(
                rows.iter().any(|(_, e)| {
                    e.text == "keep me alive" && e.id.as_deref() == Some("Q_CONCURRENT_ORIG")
                }),
                "original entry awaiting replacement must stay intact: {rows:?}"
            );
            assert_eq!(
                app.read(cx).in_flight_schedules.len(),
                1,
                "concurrent Edit replacement must remain in flight after unrelated schedule_at error"
            );
        });

        // Second request (Edit replacement) now confirms cleanly and deletes Q_CONCURRENT_ORIG.
        vcx.update(|_, cx| {
            handle.emit(
                Event::MessageScheduled {
                    channel: ch.clone(),
                    scheduled_message_id: "Q_CONCURRENT_NEW".into(),
                    post_at: t_edit,
                },
                cx,
            );
        });
        vcx.run_until_parked();
        let final_cmds = handle.drain_commands();
        assert!(
            final_cmds.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::DeleteScheduledMessage {
                    channel,
                    scheduled_message_id,
                }) if channel == &ch && scheduled_message_id == "Q_CONCURRENT_ORIG"
            )),
            "concurrent Edit must still delete Q_CONCURRENT_ORIG on confirmation: {final_cmds:?}"
        );
        vcx.read(|cx| {
            let rows = app.read(cx).drafts.read(cx).scheduled_for_channel(0, &ch);
            assert!(
                rows.iter().any(|(_, e)| {
                    e.text == "concurrent edit succeeds"
                        && e.id.as_deref() == Some("Q_CONCURRENT_NEW")
                }),
                "concurrent Edit replacement must complete cleanly: {rows:?}"
            );
            assert!(app.read(cx).in_flight_schedules.is_empty());
        });
    }

    #[gpui_kit::gpui::test]
    fn maybe_mark_open_read_gates_on_live_bottom_and_explicit_unread_and_overlay_guard(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui::px;
        use gpui_kit::base::Root;
        use slackless_core::api::{
            ConversationCounts, ThreadSubscription, ThreadsView as SlackThreads,
        };
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Message, Team, TeamId, Ts};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, MainPage, PickerTarget};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0READ");
        let ch = ChannelId::from("C0READ");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "ReadGate".into(),
                    domain: "readgate".into(),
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
        let mut history = Vec::with_capacity(40);
        for ix in 0..40_u32 {
            let msg = Message {
                ts: Ts::from(format!("170000{:04}.000100", ix + 1)),
                user: Some(UserId::from("U0OTHER")),
                text: format!("message line {ix}"),
                ..Default::default()
            };
            store
                .upsert_message(&team_id, &ch, &msg)
                .expect("upsert message");
            history.push(msg);
        }
        let newest_ts = history.last().expect("40 messages").ts.clone();
        let older_ts = history.first().expect("40 messages").ts.clone();
        let shared: SharedStore = Arc::new(Mutex::new(store));
        let session = Session {
            team_id,
            user_id: UserId::from("U0ME"),
            workspace_url: "https://readgate.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, handle) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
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

        // Populate messages and unread state, then scroll up to item 0.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.window_active = true;
                a.messages
                    .update(cx, |list, cx| list.set_history(ch.clone(), history, cx));
                a.ws.counts.insert(
                    ch.clone(),
                    ConversationCounts {
                        id: ch.clone(),
                        last_read: Some(older_ts.clone()),
                        latest: Some(newest_ts.clone()),
                        has_unreads: true,
                        ..Default::default()
                    },
                );
                a.sidebar.update(cx, |s, cx| s.mark_unread(&ch, cx));
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            app.update(cx, |a, cx| {
                a.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        handle.drain_commands();

        // 1. Scrolled up: maybe_mark_open_read must NOT mark the channel read.
        vcx.update(|_, cx| {
            assert!(
                !app.read(cx).messages.read(cx).is_at_live_bottom(cx),
                "scrolling to item 0 must leave MessageList away from live bottom"
            );
            app.update(cx, |a, cx| a.maybe_mark_open_read(cx));
        });
        vcx.run_until_parked();
        let cmds_scrolled = handle.drain_commands();
        assert!(
            !cmds_scrolled
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
            "maybe_mark_open_read must NOT emit MarkRead while scrolled up: {cmds_scrolled:?}"
        );

        // 2. Return to live bottom, but pin channel in `explicit_unread`: still must NOT mark read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.messages
                    .update(cx, |list, cx| list.jump(crate::messages::Jump::Recent, cx));
                a.ws.explicit_unread.insert(ch.clone());
            });
            let _ = window.draw(cx);
            assert!(
                app.read(cx).messages.read(cx).is_at_live_bottom(cx),
                "Jump::Recent must return MessageList to live bottom"
            );
            app.update(cx, |a, cx| a.maybe_mark_open_read(cx));
        });
        vcx.run_until_parked();
        let cmds_explicit = handle.drain_commands();
        assert!(
            !cmds_explicit
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. }))),
            "maybe_mark_open_read must NOT emit MarkRead when channel is in explicit_unread: {cmds_explicit:?}"
        );

        // 3. Overlay open (picker): direct mark_open_read must NOT mark Channel or Threads read.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.ws.explicit_unread.remove(&ch);
                a.picker = Some((PickerTarget::Composer, gpui::point(px(0.), px(0.))));
                a.mark_open_read(cx);
                a.page = MainPage::Threads;
                a.threads.update(cx, |view, cx| {
                    view.set_remote(
                        SlackThreads {
                            threads: vec![ThreadSubscription {
                                root: Message {
                                    channel: Some(ch.clone()),
                                    ts: Ts::from("1760000001.000100"),
                                    text: "unread thread".into(),
                                    reply_count: Some(1),
                                    ..Default::default()
                                },
                                latest_replies: vec![],
                                unread_replies: vec![Message {
                                    ts: Ts::from("1760000001.000200"),
                                    text: "unread reply".into(),
                                    ..Default::default()
                                }],
                            }],
                            has_more: false,
                            total_unread_replies: 1,
                        },
                        cx,
                    );
                });
                a.mark_open_read(cx);
                assert!(
                    a.threads.read(cx).has_unreads(),
                    "mark_open_read with open picker must NOT mark Threads read"
                );
                a.picker = None;
                a.page = MainPage::Channel;
            });
        });
        vcx.run_until_parked();
        let cmds_overlay = handle.drain_commands();
        assert!(
            !cmds_overlay.iter().any(|c| matches!(
                c,
                Command::Messaging(
                    MessagingCommand::MarkRead { .. } | MessagingCommand::MarkThreadRead { .. }
                )
            )),
            "mark_open_read while picker is open must emit neither MarkRead nor MarkThreadRead: {cmds_overlay:?}"
        );

        // 4. At live bottom with no explicit_unread and no overlay: maybe_mark_open_read marks read.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| a.maybe_mark_open_read(cx));
        });
        vcx.run_until_parked();
        let cmds_live = handle.drain_commands();
        assert!(
            cmds_live.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::MarkRead { channel, .. }) if channel == &ch
            )),
            "maybe_mark_open_read at live bottom without explicit_unread must emit MarkRead: {cmds_live:?}"
        );
    }

    /// Regression (Wave 23-2): inline edits run outgoing transforms (tracking-param stripping &
    /// emoticon conversion) and trigger the secret confirmation dialog when
    /// `warn_before_sending_secrets` is enabled, rolling back optimistic UI edits on cancel and
    /// dispatching transformed `EditMessage` on confirm.
    #[gpui_kit::gpui::test]
    fn inline_edit_applies_outgoing_transforms_and_guards_secrets(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};
        use slackless_core::{Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, MessageChange};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
        });

        let team_id = TeamId::from("T0EDIT");
        let ch = ChannelId::from("C0GEN");
        let me = UserId::from("U0ME");
        let ts1 = Ts::from("1700000001.000100");
        let orig_msg = Message {
            channel: Some(ch.clone()),
            ts: ts1.clone(),
            user: Some(me.clone()),
            text: "original safe text".into(),
            ..Default::default()
        };

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Edit".into(),
                        domain: "edit".into(),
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
                .upsert_messages(&team_id, &ch, std::slice::from_ref(&orig_msg))
                .expect("seed message");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id: team_id.clone(),
                user_id: me.clone(),
                workspace_url: "https://edit.slack.com".into(),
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
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
            app.update(cx, |a, cx| {
                a.select(ch.clone(), cx);
            });
        });
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        // 1. Safe edit runs tracking-param stripping before dispatching EditMessage.
        vcx.update(|window, cx| {
            let fx = app.read(cx).fixtures.clone();
            let content = crate::composer::content_of(
                "see https://example.com/page?utm_source=newsletter&keep=1",
                &fx,
            );
            app.update(cx, |a, cx| {
                a.post_change_in(
                    &ch,
                    &MessageChange::Edit {
                        ts: ts1.clone(),
                        content,
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let cmds = handle.drain_commands();
        let edited = cmds.iter().find_map(|c| match c {
            Command::Messaging(MessagingCommand::EditMessage {
                channel,
                ts,
                content,
            }) if channel == &ch && ts == &ts1 => Some(content.clone()),
            _ => None,
        });
        let edited = edited.expect("safe inline edit must emit EditMessage");
        assert!(
            !edited.text.contains("utm_source"),
            "EditMessage must strip tracking params: {:?}",
            edited.text
        );
        assert!(
            edited.text.contains("keep=1"),
            "EditMessage must preserve non-tracking query params: {:?}",
            edited.text
        );

        // 2. Secret edit opens confirmation dialog; canceling rolls back optimistic edit from SQLite.
        let secret = format!("key AKIA{}", "IOSFODNN7EXAMPLE");
        vcx.update(|window, cx| {
            let fx = app.read(cx).fixtures.clone();
            let content = crate::composer::content_of(&secret, &fx);
            app.update(cx, |a, cx| {
                let mut opt = orig_msg.clone();
                opt.text = secret.clone();
                a.messages
                    .update(cx, |list, cx| list.set_history(ch.clone(), vec![opt], cx));
                a.post_change_in(
                    &ch,
                    &MessageChange::Edit {
                        ts: ts1.clone(),
                        content,
                    },
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "inline edit containing a secret must open confirmation dialog"
            );
        });
        assert!(
            !handle
                .drain_commands()
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::EditMessage { .. }))),
            "EditMessage must not dispatch before confirming secret dialog"
        );

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(
            !handle
                .drain_commands()
                .iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::EditMessage { .. }))),
            "canceling secret dialog must not dispatch EditMessage"
        );
        vcx.read(|cx| {
            let restored = app
                .read(cx)
                .messages
                .read(cx)
                .message_by_ts(&ch, &ts1, cx)
                .map(|m| m.text);
            assert_eq!(
                restored.as_deref(),
                Some("original safe text"),
                "canceling secret edit dialog must roll back optimistic edit from SQLite"
            );
        });

        // 3. Confirming secret edit dialog dispatches EditMessage with tracking params stripped.
        let secret_with_utm = format!(
            "key AKIA{} https://example.com/a?utm_medium=cpc&id=9",
            "IOSFODNN7EXAMPLE"
        );
        vcx.update(|window, cx| {
            let fx = app.read(cx).fixtures.clone();
            let content = crate::composer::content_of(&secret_with_utm, &fx);
            app.update(cx, |a, cx| {
                a.post_change_in(
                    &ch,
                    &MessageChange::Edit {
                        ts: ts1.clone(),
                        content,
                    },
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        let confirmed_cmds = handle.drain_commands();
        let confirmed = confirmed_cmds.iter().find_map(|c| match c {
            Command::Messaging(MessagingCommand::EditMessage {
                channel,
                ts,
                content,
            }) if channel == &ch && ts == &ts1 => Some(content.clone()),
            _ => None,
        });
        let confirmed = confirmed.expect("confirming secret edit must dispatch EditMessage");
        assert!(
            !confirmed.text.contains("utm_medium"),
            "confirmed secret EditMessage must still strip tracking params: {:?}",
            confirmed.text
        );
        assert!(confirmed.text.contains("id=9"));
    }

    /// Regression (Wave 23-2):
    /// 1. Thread file uploads forward `broadcast: true` into `CollabCommand::UploadFiles`.
    /// 2. Canceling a secret confirmation dialog during a thread file upload restores BOTH the
    ///    reply caption text AND all staged files back to the thread composer.
    /// 3. `MessageAction::SendToChannel` on `MessageSurface::Threads` preserves `blocks` and
    ///    `attachments`.
    #[gpui_kit::gpui::test]
    fn thread_file_upload_broadcast_cancel_restore_and_send_to_channel_rich_content(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::api::MessageContent;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{
            Attachment, ChannelId, Conversation, Message, Team, TeamId, Ts, UserId,
        };
        use slackless_core::{CollabCommand, Command, MessagingCommand, SharedStore};

        use super::{App, CoreBridge, MessageAction, MessageSurface, MessageTarget};
        use crate::composer::PendingAttachment;
        use crate::threads::ThreadPanelEvent;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
        });

        let team_id = TeamId::from("T0THUP");
        let ch = ChannelId::from("C0GEN");
        let me = UserId::from("U0ME");
        let root_ts = Ts::from("1700000001.000100");
        let root_msg = Message {
            channel: Some(ch.clone()),
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "thread root".into(),
            ..Default::default()
        };

        let (bridge, handle) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "ThUp".into(),
                        domain: "thup".into(),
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
                .upsert_messages(&team_id, &ch, std::slice::from_ref(&root_msg))
                .expect("seed root");
            let shared: SharedStore = Arc::new(Mutex::new(store));
            let session = Session {
                team_id: team_id.clone(),
                user_id: me.clone(),
                workspace_url: "https://thup.slack.com".into(),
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
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
            app.update(cx, |a, cx| {
                a.select(ch.clone(), cx);
                a.open_thread(ch.clone(), root_ts.clone(), cx);
            });
        });
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        let att = PendingAttachment {
            id: 42,
            filename: "diagram.png".into(),
            bytes: b"pngbytes".to_vec(),
            preview: None,
        };

        // 1. Safe thread file upload with `broadcast: true` emits `UploadFiles { broadcast: true }`.
        vcx.update(|_, cx| {
            let thread = app.read(cx).thread.clone();
            thread.update(cx, |_, cx| {
                cx.emit(ThreadPanelEvent::ReplyWithFiles {
                    channel: ch.clone(),
                    thread_ts: root_ts.clone(),
                    content: Some(MessageContent::plain("broadcast upload")),
                    files: vec![att.clone()],
                    broadcast: true,
                });
            });
        });
        vcx.run_until_parked();
        let upload_cmds = handle.drain_commands();
        assert!(
            upload_cmds.iter().any(|c| matches!(
                c,
                Command::Collab(CollabCommand::UploadFiles {
                    channel,
                    thread_ts,
                    broadcast: true,
                    files,
                    ..
                }) if channel == &ch
                    && thread_ts.as_ref() == Some(&root_ts)
                    && files.len() == 1
                    && files[0].filename == "diagram.png"
            )),
            "ReplyWithFiles with broadcast=true must emit UploadFiles with broadcast=true: {upload_cmds:?}"
        );

        // 2. Secret caption on thread file upload opens secret dialog; canceling restores BOTH
        //    reply text AND staged files back into ThreadPanel's composer.
        let secret_caption = format!("leaked AKIA{}", "IOSFODNN7EXAMPLE");
        vcx.update(|_window, cx| {
            let thread = app.read(cx).thread.clone();
            thread.update(cx, |_, cx| {
                cx.emit(ThreadPanelEvent::ReplyWithFiles {
                    channel: ch.clone(),
                    thread_ts: root_ts.clone(),
                    content: Some(MessageContent::plain(secret_caption.clone())),
                    files: vec![att.clone()],
                    broadcast: true,
                });
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "thread file upload with secret caption must open secret confirmation dialog"
            );
        });
        assert!(
            !handle
                .drain_commands()
                .iter()
                .any(|c| matches!(c, Command::Collab(CollabCommand::UploadFiles { .. }))),
            "UploadFiles must wait for secret dialog confirmation"
        );

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let thread = app.read(cx).thread.read(cx);
            assert_eq!(
                thread.composer_text_for_test(cx),
                secret_caption,
                "canceling secret dialog on thread upload must restore reply caption text"
            );
            let restored_files = thread.composer_attachments_for_test(cx);
            assert_eq!(
                restored_files.len(),
                1,
                "canceling secret dialog on thread upload must restore staged files"
            );
            assert_eq!(restored_files[0].filename, "diagram.png");
        });

        // 3. `MessageAction::SendToChannel` on `MessageSurface::Threads` preserves rich blocks & attachments.
        vcx.update(|window, cx| {
            let fx = app.read(cx).fixtures.clone();
            let rich = crate::composer::content_of("<u>pinned note</u> *bold*", &fx);
            let gif = Attachment {
                fallback: Some("wow.gif".into()),
                image_url: Some("https://example.com/wow.gif".into()),
                ..Default::default()
            };
            let reply_msg = Message {
                channel: Some(ch.clone()),
                ts: Ts::from("1700000001.000200"),
                thread_ts: Some(root_ts.clone()),
                user: Some(me.clone()),
                text: rich.text.clone(),
                blocks: rich.blocks.clone(),
                attachments: vec![gif.clone()],
                ..Default::default()
            };
            app.update(cx, |a, cx| {
                a.handle_message_action(
                    MessageTarget {
                        surface: MessageSurface::Threads,
                        channel: ch.clone(),
                        thread_ts: Some(root_ts.clone()),
                    },
                    reply_msg,
                    MessageAction::SendToChannel,
                    window,
                    cx,
                );
            });
            let cmds = handle.drain_commands();
            let sent = cmds.iter().find_map(|c| match c {
                Command::Messaging(MessagingCommand::ReplyThread {
                    channel,
                    thread_ts,
                    broadcast: true,
                    content,
                }) if channel == &ch && thread_ts == &root_ts => Some(content.clone()),
                _ => None,
            });
            let sent = sent.expect("SendToChannel must emit ReplyThread with broadcast=true");
            assert_eq!(sent.blocks, rich.blocks);
            assert_eq!(sent.attachments, vec![gif]);
        });

        // 4. ThreadsView file upload secret-cancel restores BOTH reply caption text and staged
        //    files back into ThreadsView's docked composer via `OutgoingOrigin::ThreadsView`.
        vcx.update(|window, cx| {
            let threads = app.read(cx).threads.clone();
            threads.update(cx, |v, cx| {
                v.set_remote(
                    slackless_core::api::ThreadsView {
                        threads: vec![slackless_core::api::ThreadSubscription {
                            root: root_msg.clone(),
                            latest_replies: vec![],
                            unread_replies: vec![],
                        }],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                v.activate_thread(&ch, &root_ts, window, cx);
                cx.emit(crate::threads_view::ThreadsEvent::ReplyWithFiles {
                    channel: ch.clone(),
                    thread_ts: root_ts.clone(),
                    content: Some(MessageContent::plain(secret_caption.clone())),
                    files: vec![att.clone()],
                });
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "ThreadsView file upload with secret caption must open confirmation dialog"
            );
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let threads = app.read(cx).threads.read(cx);
            assert_eq!(
                threads.composer_text_for_test(cx),
                secret_caption,
                "canceling secret dialog on ThreadsView upload must restore caption text"
            );
            let restored = threads.composer_attachments_for_test(cx);
            assert_eq!(
                restored.len(),
                1,
                "canceling secret dialog on ThreadsView upload must restore staged files"
            );
            assert_eq!(restored[0].filename, "diagram.png");
        });
    }

    /// Regression (Wave 23R-3): canceling an inline edit secret dialog restores the exact
    /// pre-edit message even in sample mode (`MessageList`, `ThreadPanel`, `ThreadsView`) and
    /// even when the user switched workspaces before canceling (restoring parked views).
    #[gpui_kit::gpui::test]
    fn inline_edit_secret_cancel_restores_pre_edit_in_sample_mode_and_after_workspace_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use slackless_core::SharedStore;
        use slackless_core::api::MessageContent;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};

        use super::{
            App, CoreBridge, MessageAction, MessageChange, OutgoingMessage, OutgoingOrigin,
        };

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
        });

        let secret = format!("leaked AKIA{}", "IOSFODNN7EXAMPLE");

        // 1. Sample mode: canceling secret edit restores MessageList, ThreadPanel, and ThreadsView.
        let sample_fx = Arc::new(crate::fixtures::load());
        let sample_ch = sample_fx.channels[0].id.clone();
        let sample_me = sample_fx.self_user.clone();
        let sample_orig = sample_fx
            .messages
            .get(&sample_ch)
            .and_then(|h| h.first())
            .cloned()
            .expect("sample channel has fixture messages");
        let sample_orig_ts = sample_orig.ts.clone();
        let sample_orig_text = sample_orig.text.clone();

        let mounted_sample = Rc::new(RefCell::new(None));
        let slot_s = mounted_sample.clone();
        let fx_s = sample_fx.clone();
        let (_root_s, vcx_s) = cx.add_window_view(move |window, cx| {
            let app = App::new(fx_s, CoreBridge::offline(), window, cx);
            *slot_s.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let sample_app = mounted_sample.borrow_mut().take().expect("sample App");
        vcx_s.run_until_parked();

        // 1a. Sample mode MessageList secret edit cancel restores original fixture message.
        vcx_s.update(|window, cx| {
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
            sample_app.update(cx, |a, cx| {
                a.select(sample_ch.clone(), cx);
                let mut mutated = sample_orig.clone();
                mutated.text = secret.clone();
                let mut history = sample_fx
                    .messages
                    .get(&sample_ch)
                    .cloned()
                    .unwrap_or_default();
                if let Some(slot) = history.iter_mut().find(|m| m.ts == sample_orig_ts) {
                    *slot = mutated;
                }
                a.messages.update(cx, |list, cx| {
                    list.set_history(sample_ch.clone(), history, cx)
                });
                a.post_change_in(
                    &sample_ch,
                    &MessageChange::Edit {
                        ts: sample_orig_ts.clone(),
                        content: MessageContent::plain(secret.clone()),
                    },
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "sample mode MessageList edit with secret must open confirmation dialog"
            );
        });
        vcx_s.simulate_keystrokes("escape");
        vcx_s.run_until_parked();
        vcx_s.read(|cx| {
            let restored = sample_app
                .read(cx)
                .messages
                .read(cx)
                .message_by_ts(&sample_ch, &sample_orig_ts, cx)
                .map(|m| m.text);
            assert_eq!(
                restored.as_deref(),
                Some(sample_orig_text.as_str()),
                "sample mode MessageList must restore exact pre-edit text on secret cancel"
            );
        });

        // 1b. Sample mode ThreadPanel secret edit cancel restores exact pre-edit reply.
        let sample_reply_ts = Ts::from("1700090001.000200");
        let sample_reply = Message {
            channel: Some(sample_ch.clone()),
            ts: sample_reply_ts.clone(),
            thread_ts: Some(sample_orig_ts.clone()),
            user: Some(sample_me.clone()),
            text: "sample thread reply before edit".into(),
            ..Default::default()
        };
        vcx_s.update(|window, cx| {
            sample_app.update(cx, |a, cx| {
                a.open_thread(sample_ch.clone(), sample_orig_ts.clone(), cx);
                a.thread.update(cx, |panel, cx| {
                    panel.set_thread(
                        sample_ch.clone(),
                        sample_orig_ts.clone(),
                        vec![sample_orig.clone(), sample_reply.clone()],
                        cx,
                    );
                    panel.run_action_for_test(&sample_reply_ts, MessageAction::Edit, window, cx);
                    panel.save_edit_for_test(MessageContent::plain(secret.clone()), cx);
                });
            });
        });
        vcx_s.run_until_parked();
        vcx_s.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "sample mode ThreadPanel edit with secret must open confirmation dialog"
            );
        });
        vcx_s.simulate_keystrokes("escape");
        vcx_s.run_until_parked();
        vcx_s.read(|cx| {
            let restored = sample_app
                .read(cx)
                .thread
                .read(cx)
                .message_for_test(&sample_reply_ts)
                .map(|m| m.text);
            assert_eq!(
                restored.as_deref(),
                Some("sample thread reply before edit"),
                "sample mode ThreadPanel must restore exact pre-edit reply on secret cancel"
            );
        });

        // 1c. Sample mode ThreadsView secret edit cancel restores exact pre-edit card reply.
        vcx_s.update(|window, cx| {
            let threads = sample_app.read(cx).threads.clone();
            threads.update(cx, |v, cx| {
                v.set_remote(
                    slackless_core::api::ThreadsView {
                        threads: vec![slackless_core::api::ThreadSubscription {
                            root: sample_orig.clone(),
                            latest_replies: vec![sample_reply.clone()],
                            unread_replies: vec![],
                        }],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                v.start_edit(sample_ch.clone(), &sample_reply, window, cx);
                v.set_edit_value_for_test(secret.clone(), window, cx);
                v.save_edit_for_test(cx);
            });
        });
        vcx_s.run_until_parked();
        vcx_s.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "sample mode ThreadsView edit with secret must open confirmation dialog"
            );
        });
        vcx_s.simulate_keystrokes("escape");
        vcx_s.run_until_parked();
        vcx_s.read(|cx| {
            let restored = sample_app
                .read(cx)
                .threads
                .read(cx)
                .message_in_for_test(&sample_ch, &sample_orig_ts, &sample_reply_ts)
                .map(|m| m.text);
            assert_eq!(
                restored.as_deref(),
                Some("sample thread reply before edit"),
                "sample mode ThreadsView must restore exact pre-edit reply on secret cancel"
            );
        });

        // 2. Switched workspaces before canceling: restoring `OutgoingOrigin::Edit` for parked
        //    workspace 0 while viewing workspace 1 restores both parked MessageList & ThreadPanel.
        let team_a = TeamId::from("T0WSA");
        let team_b = TeamId::from("T0WSB");
        let ch_a = ChannelId::from("C0WSA");
        let ch_b = ChannelId::from("C0WSB");
        let me_a = UserId::from("U0MEA");
        let me_b = UserId::from("U0MEB");
        let root_a_ts = Ts::from("1700100001.000100");
        let reply_a_ts = Ts::from("1700100001.000200");
        let root_a = Message {
            channel: Some(ch_a.clone()),
            ts: root_a_ts.clone(),
            user: Some(me_a.clone()),
            text: "ws A original channel message".into(),
            reply_count: Some(1),
            ..Default::default()
        };
        let reply_a = Message {
            channel: Some(ch_a.clone()),
            ts: reply_a_ts.clone(),
            thread_ts: Some(root_a_ts.clone()),
            user: Some(me_a.clone()),
            text: "ws A original thread reply".into(),
            ..Default::default()
        };

        let ((bridge_a, _handle_a), (bridge_b, _handle_b)) = cx.update(|cx| {
            let mut store_a = Store::open_in_memory().expect("store A");
            store_a
                .upsert_team(
                    &team_a,
                    &Team {
                        id: team_a.clone(),
                        name: "Alpha".into(),
                        domain: "alpha".into(),
                        ..Default::default()
                    },
                )
                .expect("team A");
            store_a
                .upsert_conversation(
                    &team_a,
                    &Conversation {
                        id: ch_a.clone(),
                        name: Some("general".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("conv A");
            store_a
                .upsert_messages(&team_a, &ch_a, &[root_a.clone(), reply_a.clone()])
                .expect("msgs A");
            let shared_a: SharedStore = Arc::new(Mutex::new(store_a));
            let session_a = Session {
                team_id: team_a.clone(),
                user_id: me_a.clone(),
                workspace_url: "https://alpha.slack.com".into(),
                xoxc_token: "xoxc-a".into(),
                d_cookie: "xoxd-a".into(),
            };
            let a = CoreBridge::test_harness(session_a, shared_a, cx);

            let mut store_b = Store::open_in_memory().expect("store B");
            store_b
                .upsert_team(
                    &team_b,
                    &Team {
                        id: team_b.clone(),
                        name: "Beta".into(),
                        domain: "beta".into(),
                        ..Default::default()
                    },
                )
                .expect("team B");
            store_b
                .upsert_conversation(
                    &team_b,
                    &Conversation {
                        id: ch_b.clone(),
                        name: Some("beta".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("conv B");
            let shared_b: SharedStore = Arc::new(Mutex::new(store_b));
            let session_b = Session {
                team_id: team_b.clone(),
                user_id: me_b.clone(),
                workspace_url: "https://beta.slack.com".into(),
                xoxc_token: "xoxc-b".into(),
                d_cookie: "xoxd-b".into(),
            };
            let b = CoreBridge::test_harness(session_b, shared_b, cx);
            (a, b)
        });

        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            Team {
                id: team_a.clone(),
                name: "Alpha".into(),
                domain: "alpha".into(),
                ..Default::default()
            },
            Team {
                id: team_b.clone(),
                name: "Beta".into(),
                domain: "beta".into(),
                ..Default::default()
            },
        ]);
        let fx_a = Arc::new(fx_a);
        let mounted_m = Rc::new(RefCell::new(None));
        let slot_m = mounted_m.clone();
        let (_root_m, vcx_m) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(fx_a, vec![bridge_a, bridge_b], window, cx);
            *slot_m.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let multi_app = mounted_m.borrow_mut().take().expect("multi App");
        vcx_m.run_until_parked();

        vcx_m.update(|window, cx| {
            crate::composer::set_outgoing_guard_prefs(true, true, cx);
            multi_app.update(cx, |a, cx| {
                a.select(ch_a.clone(), cx);
                a.open_thread(ch_a.clone(), root_a_ts.clone(), cx);
            });
            let _ = window.draw(cx);
        });
        vcx_m.run_until_parked();

        // Switch to workspace 1, mutate workspace 0's parked views as if an optimistic edit was
        // pending before workspace switch, then cancel the edit for `workspace: 0`.
        vcx_m.update(|window, cx| {
            multi_app.update(cx, |a, cx| {
                a.switch_workspace(1, window, cx);
                assert_eq!(a.workspace, 1);

                let parked = a.slots[0].parked.as_ref().expect("ws 0 parked");
                let mut mutated_root = root_a.clone();
                mutated_root.text = secret.clone();
                let mut mutated_reply = reply_a.clone();
                mutated_reply.text = secret.clone();
                parked.views.messages.update(cx, |list, cx| {
                    list.set_history(ch_a.clone(), vec![mutated_root], cx);
                });
                parked.views.thread.update(cx, |panel, cx| {
                    panel.set_thread(
                        ch_a.clone(),
                        root_a_ts.clone(),
                        vec![root_a.clone(), mutated_reply],
                        cx,
                    );
                });

                a.restore_canceled_send(
                    OutgoingMessage {
                        workspace: 0,
                        channel: ch_a.clone(),
                        thread_ts: None,
                        broadcast: false,
                        content: MessageContent::plain(secret.clone()),
                        files: None,
                        origin: OutgoingOrigin::Edit {
                            ts: reply_a_ts.clone(),
                            previous: Some(Box::new(reply_a.clone())),
                        },
                    },
                    cx,
                );
            });
        });
        vcx_m.run_until_parked();
        vcx_m.read(|cx| {
            let parked = multi_app.read(cx).slots[0]
                .parked
                .as_ref()
                .expect("ws 0 still parked");
            let parked_ch_text = parked
                .views
                .messages
                .read(cx)
                .message_by_ts(&ch_a, &root_a_ts, cx)
                .map(|m| m.text);
            assert_eq!(
                parked_ch_text.as_deref(),
                Some("ws A original channel message"),
                "canceling edit after workspace switch must restore parked workspace MessageList"
            );
            let parked_th_text = parked
                .views
                .thread
                .read(cx)
                .message_for_test(&reply_a_ts)
                .map(|m| m.text);
            assert_eq!(
                parked_th_text.as_deref(),
                Some("ws A original thread reply"),
                "canceling edit after workspace switch must restore parked workspace ThreadPanel"
            );
        });
    }
}
