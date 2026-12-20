//! Async SQLite snapshot reloads, count/read-marker folding, history/thread paging, and user resolution.

use super::super::*;

impl App {
    /// Live mode: rebuild the workspace snapshot off the UI thread on the read-only WAL
    /// connection, debounced with every other pending reload ([`App::schedule_reload`]) so
    /// boot hydration builds `Fixtures` once instead of spawning concurrent duplicate SQLite
    /// reads and peaking heap memory.
    pub(in crate::app) fn reload_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.schedule_reload(Reload::Full, window, cx);
    }

    /// Live mode: `users` changed in the store (a status or profile change, a stranger
    /// resolved): re-read only them, off the UI thread, and patch them into the shown
    /// snapshot, as one person's status must not rebuild the whole workspace.
    pub(in crate::app) fn reload_users(
        &mut self,
        users: &[UserId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.schedule_reload(Reload::Users(users.iter().cloned().collect()), window, cx);
    }

    /// Fold `reload` into the shown workspace's pending reload and restart its read. Every
    /// request supersedes the read in flight, and pending work is cleared only when a read
    /// lands, so no result lands over a newer store write and none is lost.
    fn schedule_reload(&mut self, reload: Reload, window: &mut Window, cx: &mut Context<Self>) {
        if self.bridge.store().is_none() {
            return;
        }
        self.ws.reload = Some(match self.ws.reload.take() {
            Some(pending) => pending.merge(reload),
            None => reload,
        });
        self.start_reload(window, cx);
    }

    /// (Re)start the debounced read of the shown workspace's pending reload, dropping the read
    /// in flight (another workspace's, after a switch, whose own stays pending in its state).
    pub(in crate::app) fn start_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_generation += 1;
        self.reload_task = match self.ws.reload {
            Some(Reload::Full) => self.reload_snapshot(window, cx),
            Some(Reload::Users(_)) => self.reload_people(window, cx),
            None => gpui::Task::ready(()),
        };
    }

    /// The debounced people read of [`App::start_reload`]: the pending people's stored
    /// records, patched into a copy of the shown snapshot, both off the UI thread. A patch
    /// whose snapshot was replaced meanwhile (a transcript landed) is redone on the new one.
    fn reload_people(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Task<()> {
        let generation = self.reload_generation;
        let workspace = self.workspace;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(RELOAD_DEBOUNCE).await;
            let read = this
                .update(cx, |app, _| {
                    if app.reload_generation != generation || app.workspace != workspace {
                        return None;
                    }
                    let Some(Reload::Users(users)) = &app.ws.reload else {
                        return None;
                    };
                    let read = app.bridge.users(users.iter().cloned().collect())?;
                    Some((app.fixtures.clone(), read))
                })
                .ok()
                .flatten();
            let Some((base, read)) = read else {
                return;
            };
            let shown = base.clone();
            let patched = cx
                .background_executor()
                .spawn(async move {
                    let users = read.await;
                    (!users.is_empty()).then(|| base.with_users(users))
                })
                .await;
            let _ = this.update_in(cx, |app, window, cx| {
                if app.reload_generation != generation || app.workspace != workspace {
                    return;
                }
                if !app.fixtures.shares_data(&shown) {
                    app.start_reload(window, cx);
                    return;
                }
                app.ws.reload = None;
                if let Some(mut patched) = patched {
                    // Counts may have moved while the people were read.
                    patched.counts = app.fixtures.counts.clone();
                    app.apply_snapshot(Arc::new(patched), window, cx);
                }
            });
        })
    }

    /// The debounced full snapshot read of [`App::start_reload`].
    fn reload_snapshot(&self, window: &mut Window, cx: &mut Context<Self>) -> gpui::Task<()> {
        let generation = self.reload_generation;
        let workspace = self.workspace;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(RELOAD_DEBOUNCE).await;
            let task = this
                .update(cx, |app, _| {
                    if app.reload_generation != generation || app.workspace != workspace {
                        return None;
                    }
                    app.bridge.snapshot_async(app.ws.counts.clone())
                })
                .ok()
                .flatten();
            let Some(task) = task else {
                return;
            };
            let snapshot = cx.background_executor().spawn(task).await;
            let Some(mut snapshot) = snapshot else {
                return;
            };
            let _ = this.update_in(cx, |app, window, cx| {
                if app.reload_generation != generation || app.workspace != workspace {
                    return;
                }
                app.ws.reload = None;
                // This workspace's stored team record refreshes its slot; the rail keeps every
                // workspace, in its order.
                if let Some(own) = snapshot.own_team().cloned() {
                    app.slots[app.workspace].team = own;
                }
                snapshot.set_rail_workspaces(app.rail_teams());
                // The store's cached bot profiles join the map every snapshot shares (a first
                // visit's state starts it empty); profiles resolved this session stay.
                let cached = mem::take(
                    &mut *snapshot
                        .bots
                        .write()
                        .unwrap_or_else(PoisonError::into_inner),
                );
                {
                    let mut bots = app.ws.bots.write().unwrap_or_else(PoisonError::into_inner);
                    for (id, profile) in cached {
                        bots.entry(id).or_insert(profile);
                    }
                }
                // Presence, usergroups, self_usergroups, and app_commands are transient (never stored), so they ride along.
                snapshot.presence = app.ws.presence.clone();
                snapshot.bots = app.ws.bots.clone();
                snapshot.usergroups = app.ws.usergroups.clone();
                snapshot.self_usergroups = app.ws.self_usergroups.clone();
                snapshot.app_commands = app.ws.app_commands.clone();
                app.apply_snapshot(Arc::new(snapshot), window, cx);
            });
        })
    }

    /// Push `fixtures` to every mounted view (shared by both `apply_snapshot` and
    /// `switch_workspace` so no view—including Activity, Unreads, Huddles, Directory, Compose,
    /// Details, or HuddleDock—ever retains stale workspace data).
    pub(in crate::app) fn sync_all_views_fixtures(
        &mut self,
        fixtures: Arc<Fixtures>,
        cx: &mut Context<Self>,
    ) {
        self.sidebar
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.messages
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.thread
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.results
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.browser
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.profile
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.switcher
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.search_menu
            .update(cx, |menu, cx| menu.set_fixtures(fixtures.clone(), cx));
        self.composer
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.threads
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.unreads
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.huddles
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.directory
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.compose
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        self.details
            .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
        let activity_visible =
            self.page == MainPage::Activity || self.activity.read(cx).has_open_popout();
        self.activity.update(cx, |view, cx| {
            if activity_visible {
                view.set_fixtures(fixtures.clone(), cx);
            } else {
                view.defer_fixtures(fixtures.clone(), cx);
            }
        });
        self.files_page
            .update(cx, |page, cx| page.set_fixtures(fixtures.clone(), cx));
        self.tools_page
            .update(cx, |page, cx| page.set_fixtures(fixtures.clone(), cx));
        self.modal_stack
            .update(cx, |stack, cx| stack.set_fixtures(fixtures.clone(), cx));
        self.emoji_picker
            .update(cx, |picker, cx| picker.set_fixtures(fixtures.clone(), cx));
        self.status_picker
            .update(cx, |picker, cx| picker.set_fixtures(fixtures.clone(), cx));
        self.user_menu
            .update(cx, |menu, cx| menu.set_fixtures(fixtures.clone(), cx));
        self.preferences
            .update(cx, |prefs, cx| prefs.set_fixtures(fixtures.clone(), cx));
        if let Some(viewer) = &self.image_viewer {
            viewer.update(cx, |viewer, cx| viewer.set_fixtures(fixtures.clone(), cx));
        }
        // The dock names people from the workspace running the huddle.
        if let Some(state) = &self.huddle_state
            && self.huddle_owner == Some(self.workspace)
        {
            state.update(cx, |state, cx| state.set_fixtures(fixtures.clone(), cx));
        }
        let team = self
            .bridge
            .team_id()
            .or_else(|| fixtures.own_team_id())
            .cloned();
        crate::popout::update_fixtures_for_workspace(self.workspace, team.as_ref(), fixtures, cx);
    }

    /// Fast in-memory update pushing `self.ws.counts` (and updated per-conversation `last_read`
    /// cursors) into `self.fixtures` and the views that draw unread state, without touching
    /// SQLite or requiring `&mut Window`. The other views keep the snapshot they hold: its
    /// workspace data is the same, and unchanged counts redraw nothing.
    pub(in crate::app) fn sync_counts_to_views(&mut self, cx: &mut Context<Self>) {
        if self.fixtures.sample {
            return;
        }
        if self.fixtures.counts != self.ws.counts {
            let fixtures = Arc::new(self.fixtures.with_counts(self.ws.counts.clone()));
            self.sidebar
                .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
            self.messages
                .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
            let activity_visible =
                self.page == MainPage::Activity || self.activity.read(cx).has_open_popout();
            self.activity.update(cx, |view, cx| {
                if activity_visible {
                    view.set_fixtures(fixtures.clone(), cx);
                } else {
                    view.defer_fixtures(fixtures.clone(), cx);
                }
            });
            self.unreads
                .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
            self.compose
                .update(cx, |view, cx| view.set_fixtures(fixtures.clone(), cx));
            self.fixtures = fixtures;
            if self.page == MainPage::Unreads {
                self.refresh_unreads(cx);
            }
            cx.notify();
        }
        self.sync_badge(cx);
    }

    /// Until the user opens a conversation, live updates open the one most recently read in
    /// Slack; one that is gone from the snapshot is left for it too.
    pub(in crate::app) fn keep_or_pick_conversation(&mut self, cx: &mut Context<Self>) {
        let keep = self.ws.chosen && self.fixtures.conversation(&self.channel).is_some();
        if !keep {
            self.show_conversation(first_conversation(&self.fixtures), cx);
        }
    }

    /// Fold an RTM `*_marked` (`im_marked`, `mpim_marked`, `channel_marked`, `group_marked`) event
    /// into local counts, `fixtures`, sidebar, and badge state.
    pub(in crate::app) fn apply_read_marker(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        cx: &mut Context<Self>,
    ) {
        let dm = self
            .fixtures
            .conversation(channel)
            .is_some_and(|c| matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim));
        if self.ws.fold_read_marker(channel, ts, dm) {
            self.sidebar
                .update(cx, |sidebar, cx| sidebar.mark_read(channel.clone(), cx));
        } else {
            self.sidebar
                .update(cx, |sidebar, cx| sidebar.mark_unread(channel, cx));
        }
        self.sync_counts_to_views(cx);
    }

    /// Push a freshly built `Arc<Fixtures>` snapshot to all views. Preferences are applied
    /// when they change, not here: a snapshot only brings the self status and the badge along.
    pub(in crate::app) fn apply_snapshot(
        &mut self,
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let activity_settings_changed =
            self.fixtures.activity_settings != fixtures.activity_settings;
        // Refresh the views in place, as Slack does: a status change or a new channel keeps
        // every scroll position, collapsed section and open panel.
        self.sync_all_views_fixtures(fixtures.clone(), cx);
        self.fixtures = fixtures;
        if activity_settings_changed
            && (self.page == MainPage::Activity || self.activity.read(cx).has_open_popout())
        {
            self.fetch_activity(cx);
        }
        // Take Slack's copy of the custom status from the live self profile; focus mode's own
        // status comes back unchanged, one set on another device replaces it.
        if let Some(me) = self.fixtures.user(&self.fixtures.self_user) {
            let remote = crate::status::UserStatus::from_profile(&me.profile);
            let pause_on_status = self.pause_on_status(cx);
            let (_, out) = self.ws.self_state.remote_status(
                remote,
                pause_on_status,
                crate::messages::now_secs(),
            );
            self.deliver_self(self.workspace, out, cx);
        }
        self.sync_connect_orgs(cx);
        self.resolve_users(
            self.fixtures
                .dms
                .iter()
                .flat_map(|dm| dm.user.iter().chain(&dm.members).cloned()),
        );
        self.keep_or_pick_conversation(cx);
        if (!self.fixtures.channels.is_empty() || !self.fixtures.dms.is_empty())
            && let Some(url) = self.ws.pending_deep_link.take()
        {
            self.replay_pending_deep_link(&url, window, cx);
        }
        self.sync_composer_placeholder(cx);
        self.sync_badge(cx);
        if self.page == MainPage::Unreads {
            self.refresh_unreads(cx);
        }
        // Conversation names may have arrived: the History menu shows them.
        self.update_menus(cx);
        self.sync_window_title_in(window);
        cx.notify();
    }

    /// Live mode: show `channel`'s stored history, read off the UI thread. A read that a newer
    /// one overtook, or whose conversation is no longer open, is dropped.
    /// Live mode: a DM's messages changed (a send, an arrival, an edit or a deletion): re-read
    /// its newest message off the UI thread so the DM list's preview and order follow, as in
    /// Slack, without rebuilding the whole snapshot.
    pub(in crate::app) fn refresh_dm_latest(
        &mut self,
        channel: &ChannelId,
        cx: &mut Context<Self>,
    ) {
        let is_dm = self
            .fixtures
            .conversation(channel)
            .is_some_and(|c| matches!(c.kind(), ConversationKind::Im | ConversationKind::Mpim));
        let Some(read) = is_dm.then(|| self.bridge.latest(channel.clone())).flatten() else {
            return;
        };
        let epoch = self.workspace_epoch;
        let channel = channel.clone();
        cx.spawn(async move |this, cx| {
            let latest = cx.background_executor().spawn(read).await;
            this.update(cx, |app, cx| {
                if app.workspace_epoch != epoch {
                    return;
                }
                app.sidebar
                    .update(cx, |sidebar, cx| sidebar.set_latest(channel, latest, cx));
            })
        })
        .detach();
    }

    pub(in crate::app) fn load_history(&mut self, channel: &ChannelId, cx: &mut Context<Self>) {
        let Some(read) = self.bridge.history_with_floor(channel.clone(), None) else {
            return;
        };
        // Bump `history_generation` so older `load_history` snapshots drop, while preserving any
        // in-flight attached older-page request across `StoreChanged` reloads (S5).
        self.history_generation += 1;
        let generation = self.history_generation;
        let epoch = self.workspace_epoch;
        let channel = channel.clone();
        cx.spawn(async move |this, cx| {
            let (history, floor_state) = cx.background_executor().spawn(read).await;
            let raw_fallback = this
                .update(cx, |app, cx| {
                    if app.workspace_epoch != epoch
                        || app.history_generation != generation
                        || app.channel != channel
                    {
                        return None;
                    }
                    if let Some(state) = floor_state {
                        let floor = state.floor;
                        if state.tail_verified {
                            app.ws.initial_history_requested.remove(&channel);
                        } else if !app.is_connection_offline()
                            && app.bridge.is_live()
                            && app.ws.initial_history_requested.insert(channel.clone())
                        {
                            app.bridge
                                .send(ChannelCommand::FetchLatestHistory(channel.clone()));
                        }
                        let keep_unverified =
                            if app.ws.unverified_history_anchor.contains_key(&channel) {
                                let oldest_shown = app.messages.read(cx).oldest_loaded(cx);
                                match oldest_shown.as_ref() {
                                    Some(oldest) if oldest < &floor => {
                                        app.ws
                                            .unverified_history_anchor
                                            .insert(channel.clone(), Some(floor.clone()));
                                        true
                                    }
                                    _ => {
                                        app.ws.unverified_history_anchor.remove(&channel);
                                        false
                                    }
                                }
                            } else {
                                false
                            };
                        let drop_below = (!keep_unverified).then_some(&floor);
                        if drop_below.is_some()
                            && app
                                .messages
                                .read(cx)
                                .oldest_loaded(cx)
                                .as_ref()
                                .is_some_and(|oldest| oldest < &floor)
                        {
                            app.ws.history_complete.remove(&channel);
                            app.ws.remote_history_start_known.remove(&channel);
                            if app
                                .ws
                                .in_flight_attached_older
                                .as_ref()
                                .is_some_and(|(ch, before)| ch == &channel && before < &floor)
                            {
                                app.ws.in_flight_attached_older = None;
                            }
                        }
                        app.apply_loaded_history(&channel, history, drop_below, cx);
                        return None;
                    }
                    // Floor unknown (N1): e.g. only replies pages exist for this channel.
                    // Offline, fall back to raw stored rows per S1; online, show nothing as proven
                    // and ask Slack for the first page.
                    if app.is_connection_offline() {
                        return app.bridge.raw_history(channel.clone(), None);
                    }
                    if !app.ws.unverified_history_anchor.contains_key(&channel) {
                        app.apply_loaded_history(&channel, Vec::new(), None, cx);
                    }
                    if app.bridge.is_live()
                        && app.ws.initial_history_requested.insert(channel.clone())
                    {
                        app.bridge
                            .send(ChannelCommand::FetchLatestHistory(channel.clone()));
                    }
                    None
                })
                .ok()
                .flatten();
            if let Some(raw_read) = raw_fallback {
                let raw = cx.background_executor().spawn(raw_read).await;
                let _ = this.update(cx, |app, cx| {
                    if app.workspace_epoch == epoch
                        && app.history_generation == generation
                        && app.channel == channel
                    {
                        if !raw.is_empty() {
                            app.ws
                                .unverified_history_anchor
                                .entry(channel.clone())
                                .or_insert(None);
                        }
                        app.apply_loaded_history(&channel, raw, None, cx);
                    }
                });
            }
        })
        .detach();
    }

    fn apply_loaded_history(
        &mut self,
        channel: &ChannelId,
        history: Vec<Message>,
        floor: Option<&Ts>,
        cx: &mut Context<Self>,
    ) {
        self.resolve_named_users(&history);
        let newest = history.last().map(|message| message.ts.clone());
        let (mark_read_mode, no_bg_mark_read) = {
            let settings = self.preferences.read(cx).settings();
            (settings.mark_read, settings.no_bg_mark_read)
        };
        self.messages.update(cx, |list, cx| {
            list.set_history_with_floor(channel.clone(), history, floor, cx);
            if mark_read_mode == 0 {
                list.scroll_to_unread_once(cx);
            }
        });
        let allow_mark = self.transcript_visible(cx)
            && mark_read_mode != 2
            && (!no_bg_mark_read || self.window_active)
            && self.messages.read(cx).is_at_live_bottom(cx)
            && !self.ws.explicit_unread.contains(channel);
        if allow_mark && let Some(newest) = newest {
            self.mark_read(channel, newest, cx);
        }
    }

    /// Whether attached (`generation == 0`) remote older-page fetches for `channel` are currently
    /// backed off after a network/outage failure.
    pub(in crate::app) fn is_attached_older_backed_off(&self, channel: &ChannelId) -> bool {
        self.ws
            .attached_older_retry_after
            .get(channel)
            .is_some_and(|(until, _)| std::time::Instant::now() < *until)
    }

    /// Record a network/outage failure on an attached older-page fetch for `channel` with
    /// exponential backoff (5s -> 10s -> 20s -> 40s -> 60s), cleared on reconnect or success.
    pub(in crate::app) fn record_attached_older_network_error(&mut self, channel: &ChannelId) {
        const BASE_SECS: u64 = 5;
        const MAX_SECS: u64 = 60;
        let count = self
            .ws
            .attached_older_retry_after
            .get(channel)
            .map_or(0, |(_, c)| *c)
            .saturating_add(1);
        let delay_secs = (BASE_SECS << count.saturating_sub(1).min(4)).min(MAX_SECS);
        self.ws.attached_older_retry_after.insert(
            channel.clone(),
            (
                std::time::Instant::now() + std::time::Duration::from_secs(delay_secs),
                count,
            ),
        );
    }

    /// Deduplicated attached (`generation == 0`) `FetchHistoryBefore` dispatch (S5).
    pub(in crate::app) fn send_attached_older_fetch(&mut self, channel: ChannelId, before: Ts) {
        if self.ws.in_flight_attached_older.as_ref() == Some(&(channel.clone(), before.clone())) {
            return;
        }
        self.ws.in_flight_attached_older = Some((channel.clone(), before.clone()));
        self.bridge.send(ChannelCommand::FetchHistoryBefore {
            channel,
            before,
            generation: 0,
        });
    }

    /// Offline / network-error fallback (S1): read raw stored channel history strictly older than
    /// `before` without sending `FetchHistoryBefore` or toasting, marking `channel` unverified so
    /// the next older request after reconnect verifies/fills the range from Slack.
    pub(in crate::app) fn load_older_raw_fallback(
        &self,
        channel: ChannelId,
        before: Ts,
        epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(read) = self
            .bridge
            .raw_history(channel.clone(), Some(before.clone()))
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let raw_older = cx.background_executor().spawn(read).await;
            let _ = this.update(cx, |app, cx| {
                if app.workspace_epoch != epoch || app.channel != channel {
                    return;
                }
                let matches = {
                    let list = app.messages.read(cx);
                    list.detached_generation(&channel).is_none()
                        && list.oldest_loaded(cx).as_ref() == Some(&before)
                };
                if !matches || raw_older.is_empty() {
                    return;
                }
                app.ws
                    .unverified_history_anchor
                    .entry(channel.clone())
                    .or_insert(Some(before));
                app.resolve_named_users(&raw_older);
                app.messages.update(cx, |list, cx| {
                    list.prepend_history(channel.clone(), raw_older, cx)
                });
            });
        })
        .detach();
    }

    /// Live mode: refresh visible rows of a detached local window by `ts` when `Event::StoreChanged`
    /// arrives so edits, deletes, reactions, and reply counts update without losing the window.
    pub(in crate::app) fn refresh_detached_window(
        &mut self,
        channel: &ChannelId,
        cx: &mut Context<Self>,
    ) {
        let Some((generation, tss)) = self.messages.read(cx).detached_window_tss(channel, cx)
        else {
            return;
        };
        if tss.is_empty() {
            return;
        }
        let Some(read) = self.bridge.messages_by_ts(channel.clone(), tss) else {
            return;
        };
        let epoch = self.workspace_epoch;
        let channel = channel.clone();
        cx.spawn(async move |this, cx| {
            let updated = cx.background_executor().spawn(read).await;
            let _ = this.update(cx, |app, cx| {
                if app.workspace_epoch != epoch
                    || app.channel != channel
                    || app.messages.read(cx).detached_generation(&channel) != Some(generation)
                {
                    return;
                }
                app.resolve_named_users(&updated);
                app.messages.update(cx, |list, cx| {
                    list.refresh_detached_rows(&channel, generation, updated, cx);
                });
            });
        })
        .detach();
    }

    /// Live mode: the transcript reached the top of `channel`; read the next older page from
    /// the store (or core when detached remote), off the UI thread, and prepend it. Any stale
    /// answer (overtaken reload, closed/switched detached window, or changed `oldest_loaded`) is
    /// dropped; an empty attached read marks the channel fully loaded.
    pub(in crate::app) fn load_older(
        &mut self,
        channel: &ChannelId,
        before: Ts,
        detached_gen: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(detached_gen) = detached_gen {
            if self.messages.read(cx).detached_generation(channel) != Some(detached_gen) {
                return;
            }
            if self
                .messages
                .read(cx)
                .detached_older_is_remote(channel, &before)
            {
                if self.is_connection_offline() {
                    if let Some(read) = self
                        .bridge
                        .raw_history(channel.clone(), Some(before.clone()))
                    {
                        let epoch = self.workspace_epoch;
                        let channel = channel.clone();
                        cx.spawn(async move |this, cx| {
                            let older = cx.background_executor().spawn(read).await;
                            let _ = this.update(cx, |app, cx| {
                                if app.workspace_epoch != epoch
                                    || app.channel != channel
                                    || older.is_empty()
                                {
                                    return;
                                }
                                app.resolve_named_users(&older);
                                app.messages.update(cx, |list, cx| {
                                    list.prepend_detached_older(
                                        channel.clone(),
                                        detached_gen,
                                        &before,
                                        older,
                                        false,
                                        cx,
                                    );
                                });
                            });
                        })
                        .detach();
                    }
                } else if self.bridge.is_live() {
                    self.bridge.send(ChannelCommand::FetchHistoryBefore {
                        channel: channel.clone(),
                        before,
                        generation: detached_gen,
                    });
                } else {
                    self.messages.update(cx, |list, cx| {
                        list.record_older_error(channel, detached_gen, &before, cx);
                    });
                }
                return;
            }
            let Some(read) = self.bridge.history(channel.clone(), Some(before.clone())) else {
                return;
            };
            let epoch = self.workspace_epoch;
            let channel = channel.clone();
            cx.spawn(async move |this, cx| {
                let older = cx.background_executor().spawn(read).await;
                let raw_fallback = this
                    .update(cx, |app, cx| {
                        if app.workspace_epoch != epoch || app.channel != channel {
                            return None;
                        }
                        let matches = {
                            let list = app.messages.read(cx);
                            list.detached_generation(&channel) == Some(detached_gen)
                                && list.oldest_loaded(cx).as_ref() == Some(&before)
                        };
                        if !matches {
                            return None;
                        }
                        if older.is_empty() {
                            if app.is_connection_offline() {
                                return app
                                    .bridge
                                    .raw_history(channel.clone(), Some(before.clone()));
                            }
                            if app.bridge.is_live()
                                && !app.ws.remote_history_start_known.contains(&channel)
                            {
                                app.messages.update(cx, |list, _| {
                                    list.set_detached_store_oldest(
                                        &channel,
                                        detached_gen,
                                        before.clone(),
                                    );
                                });
                                app.bridge.send(ChannelCommand::FetchHistoryBefore {
                                    channel: channel.clone(),
                                    before: before.clone(),
                                    generation: detached_gen,
                                });
                            } else {
                                app.messages.update(cx, |list, cx| {
                                    list.prepend_detached_older(
                                        channel.clone(),
                                        detached_gen,
                                        &before,
                                        older,
                                        true,
                                        cx,
                                    );
                                });
                            }
                            return None;
                        }
                        app.resolve_named_users(&older);
                        app.messages.update(cx, |list, cx| {
                            list.prepend_detached_older(
                                channel.clone(),
                                detached_gen,
                                &before,
                                older,
                                false,
                                cx,
                            );
                        });
                        None
                    })
                    .ok()
                    .flatten();
                if let Some(raw_read) = raw_fallback {
                    let raw_older = cx.background_executor().spawn(raw_read).await;
                    let _ = this.update(cx, |app, cx| {
                        if app.workspace_epoch != epoch
                            || app.channel != channel
                            || raw_older.is_empty()
                        {
                            return;
                        }
                        app.resolve_named_users(&raw_older);
                        app.messages.update(cx, |list, cx| {
                            list.prepend_detached_older(
                                channel.clone(),
                                detached_gen,
                                &before,
                                raw_older,
                                false,
                                cx,
                            );
                        });
                    });
                }
            })
            .detach();
            return;
        }
        if self.ws.history_complete.contains(channel)
            || self
                .messages
                .read(cx)
                .detached_generation(channel)
                .is_some()
        {
            return;
        }
        // S1 reconnect verification: when online again after showing raw stored rows below `F`,
        // ask Slack starting from the unverified boundary so missing messages are filled in order.
        // While backed off after a persistent online network error, keep paging raw rows below
        // `before` (`oldest_loaded`) so reading never stalls or hammers Slack.
        if !self.is_connection_offline()
            && self.bridge.is_live()
            && let Some(unverified_anchor) = self.ws.unverified_history_anchor.get(channel).cloned()
        {
            if self.is_attached_older_backed_off(channel) {
                self.load_older_raw_fallback(channel.clone(), before, self.workspace_epoch, cx);
                return;
            }
            match unverified_anchor {
                Some(anchor) => {
                    self.send_attached_older_fetch(channel.clone(), anchor);
                }
                None => {
                    if self.ws.initial_history_requested.insert(channel.clone()) {
                        self.bridge
                            .send(ChannelCommand::FetchLatestHistory(channel.clone()));
                    }
                }
            }
            return;
        }
        let Some(read) = self.bridge.history(channel.clone(), Some(before.clone())) else {
            return;
        };
        let epoch = self.workspace_epoch;
        let channel = channel.clone();
        cx.spawn(async move |this, cx| {
            let older = cx.background_executor().spawn(read).await;
            this.update(cx, |app, cx| {
                if app.workspace_epoch != epoch || app.channel != channel {
                    return;
                }
                let matches = {
                    let list = app.messages.read(cx);
                    list.detached_generation(&channel).is_none()
                        && list.oldest_loaded(cx).as_ref() == Some(&before)
                };
                if !matches {
                    return;
                }
                if older.is_empty() {
                    if app.is_connection_offline() {
                        app.load_older_raw_fallback(channel, before, epoch, cx);
                    } else if app.bridge.is_live()
                        && !app.ws.remote_history_start_known.contains(&channel)
                    {
                        if app.is_attached_older_backed_off(&channel) {
                            app.load_older_raw_fallback(channel, before, epoch, cx);
                        } else {
                            app.send_attached_older_fetch(channel, before);
                        }
                    } else {
                        app.ws.history_complete.insert(channel);
                    }
                    return;
                }
                app.resolve_named_users(&older);
                app.messages.update(cx, |list, cx| {
                    list.prepend_history(channel.clone(), older, cx)
                });
            })
        })
        .detach();
    }

    /// Live mode: while viewing a detached far-back window, page the next newer batch strictly
    /// after `after` (from local SQLite for `Local`, or via core `oldest=` for `Remote`) until
    /// it meets the saved live tail.
    pub(in crate::app) fn load_newer(
        &mut self,
        channel: &ChannelId,
        after: Ts,
        source: crate::messages::DetachedSource,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.messages.read(cx).detached_generation(channel) != Some(generation) {
            return;
        }
        if source == crate::messages::DetachedSource::Remote {
            if self.bridge.is_live() {
                self.bridge.send(ChannelCommand::FetchHistoryAfter {
                    channel: channel.clone(),
                    after,
                    generation,
                });
            } else {
                self.messages.update(cx, |list, cx| {
                    list.record_newer_error(channel, generation, &after, cx);
                });
            }
            return;
        }
        let Some(read) = self.bridge.history_after(channel.clone(), after.clone()) else {
            return;
        };
        let epoch = self.workspace_epoch;
        let channel = channel.clone();
        cx.spawn(async move |this, cx| {
            let newer = cx.background_executor().spawn(read).await;
            this.update(cx, |app, cx| {
                if app.workspace_epoch != epoch || app.channel != channel {
                    return;
                }
                let matches = {
                    let list = app.messages.read(cx);
                    list.detached_generation(&channel) == Some(generation)
                        && list.newest_loaded(cx).as_ref() == Some(&after)
                };
                if !matches {
                    return;
                }
                let reached_tail = newer.is_empty();
                app.resolve_named_users(&newer);
                app.messages.update(cx, |list, cx| {
                    list.append_newer_history(
                        channel.clone(),
                        generation,
                        &after,
                        newer,
                        reached_tail,
                        None,
                        cx,
                    );
                });
            })
        })
        .detach();
    }

    /// Live mode: resolve a "Jump to…" or message reveal to `since` (unix seconds).
    ///
    /// Inspects SQLite against the live tail's oldest message first (never the detached window):
    /// - If SQLite does not cover `since` and `allow_remote` is set, asks core for
    ///   [`ChannelCommand::FetchHistoryUntil`] immediately without inflating the live tail.
    /// - If SQLite covers `since` but more than `CONTIGUOUS_LOCAL_CAP` messages sit between `since`
    ///   and the live tail, opens a fresh detached `Local` window directly around `since` (keeping
    ///   the saved live tail at its pre-jump length).
    /// - Otherwise re-attaches the live tail (if detached) and pages the contiguous local span in.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn load_since(
        &mut self,
        channel: &ChannelId,
        since: i64,
        jump: u64,
        allow_remote: bool,
        remote_outcome: Option<slackless_core::HistoryRangeOutcome>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_since_with_mode(
            channel,
            since,
            jump,
            allow_remote,
            remote_outcome,
            false,
            window,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::app) fn load_since_with_mode(
        &mut self,
        channel: &ChannelId,
        since: i64,
        jump: u64,
        allow_remote: bool,
        remote_outcome: Option<slackless_core::HistoryRangeOutcome>,
        force_raw_offline: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        /// Maximum contiguous pages loaded onto the live tail before opening a detached Local window.
        const JUMP_PAGES: usize = 20;
        const CONTIGUOUS_LOCAL_CAP: usize = JUMP_PAGES * 200;
        if !allow_remote && !force_raw_offline {
            self.ws.history_complete.remove(channel);
        }
        let epoch = self.workspace_epoch;
        let channel = channel.clone();
        cx.spawn_in(window, async move |this, cx| {
            let inspect = this
                .update(cx, |app, cx| {
                    if app.workspace_epoch != epoch
                        || app.channel != channel
                        || !app.messages.read(cx).is_current_jump(jump)
                    {
                        return None;
                    }
                    let tail_oldest = app.messages.read(cx).live_tail_oldest(&channel, cx);
                    app.bridge.inspect_history_since(
                        channel.clone(),
                        since,
                        tail_oldest,
                        CONTIGUOUS_LOCAL_CAP + 1,
                    )
                })
                .ok()
                .flatten();
            let Some(inspect_fut) = inspect else {
                return;
            };
            let (mut oldest_stored, mut gap_count) =
                cx.background_executor().spawn(inspect_fut).await;
            let floor_before_raw = oldest_stored.clone();
            let mut use_raw = false;
            let raw_inspect = this
                .update(cx, |app, cx| {
                    if app.workspace_epoch != epoch
                        || app.channel != channel
                        || !app.messages.read(cx).is_current_jump(jump)
                    {
                        return None;
                    }
                    let offline = force_raw_offline || app.is_connection_offline();
                    let sqlite_covers = since > 0
                        && oldest_stored
                            .as_ref()
                            .and_then(Ts::secs)
                            .is_some_and(|secs| secs <= since);
                    if !sqlite_covers && offline {
                        let tail_oldest = app.messages.read(cx).live_tail_oldest(&channel, cx);
                        app.bridge.inspect_raw_history_since(
                            channel.clone(),
                            since,
                            tail_oldest,
                            CONTIGUOUS_LOCAL_CAP + 1,
                        )
                    } else {
                        None
                    }
                })
                .ok()
                .flatten();
            if let Some(raw_fut) = raw_inspect {
                let (raw_oldest, raw_gap_count) = cx.background_executor().spawn(raw_fut).await;
                oldest_stored = raw_oldest;
                gap_count = raw_gap_count;
                use_raw = true;
            }

            enum Plan {
                Abort,
                AskRemote,
                DetachedLocal { channel_created: Option<i64> },
                ContiguousLocal,
            }

            let plan = this
                .update(cx, |app, cx| {
                    if app.workspace_epoch != epoch
                        || app.channel != channel
                        || !app.messages.read(cx).is_current_jump(jump)
                    {
                        return Plan::Abort;
                    }
                    let offline = force_raw_offline || app.is_connection_offline();
                    let sqlite_covers = since > 0
                        && oldest_stored
                            .as_ref()
                            .and_then(Ts::secs)
                            .is_some_and(|secs| secs <= since);
                    let need_remote = !sqlite_covers
                        && !offline
                        && allow_remote
                        && app.bridge.is_live()
                        && !(since <= 0 && app.ws.remote_history_start_known.contains(&channel));
                    if need_remote {
                        app.pending_remote_jump = Some(PendingRemoteJump {
                            channel: channel.clone(),
                            since,
                            jump,
                        });
                        app.bridge.send(ChannelCommand::FetchHistoryUntil {
                            channel: channel.clone(),
                            since,
                        });
                        return Plan::AskRemote;
                    }
                    if gap_count > CONTIGUOUS_LOCAL_CAP {
                        let channel_created =
                            app.fixtures.conversation(&channel).and_then(|c| c.created);
                        Plan::DetachedLocal { channel_created }
                    } else {
                        // Target is within contiguous range of the live tail: re-attach before
                        // prepending so the local walk never reads against a stale detached window.
                        if app.messages.read(cx).detached_source(&channel).is_some() {
                            app.messages.update(cx, |list, cx| list.reattach_tail(cx));
                        }
                        Plan::ContiguousLocal
                    }
                })
                .unwrap_or(Plan::Abort);

            let mut reached = false;
            let mut exhausted_local = false;
            let mut aborted = false;

            match plan {
                Plan::Abort | Plan::AskRemote => return,
                Plan::DetachedLocal { channel_created } => {
                    let before_creation =
                        since <= 0 || channel_created.is_some_and(|created| since < created);
                    let read = this.update(cx, |app, cx| {
                        if app.workspace_epoch != epoch
                            || app.channel != channel
                            || !app.messages.read(cx).is_current_jump(jump)
                        {
                            return None;
                        }
                        if before_creation {
                            let anchor = channel_created.map_or(0, |c| c.saturating_sub(1).max(0));
                            let after = Ts::new(format!("{anchor}.000000"));
                            if use_raw {
                                app.bridge
                                    .raw_history_after(channel.clone(), after)
                                    .map(|f| {
                                        Box::pin(f)
                                            as std::pin::Pin<
                                                Box<
                                                    dyn std::future::Future<Output = Vec<Message>>
                                                        + Send,
                                                >,
                                            >
                                    })
                            } else {
                                app.bridge.history_after(channel.clone(), after).map(|f| {
                                    Box::pin(f)
                                        as std::pin::Pin<
                                            Box<
                                                dyn std::future::Future<Output = Vec<Message>>
                                                    + Send,
                                            >,
                                        >
                                })
                            }
                        } else {
                            let window_latest =
                                Ts::new(format!("{}.999999", since.saturating_add(60)));
                            if use_raw {
                                app.bridge
                                    .raw_history(channel.clone(), Some(window_latest))
                                    .map(|f| {
                                        Box::pin(f)
                                            as std::pin::Pin<
                                                Box<
                                                    dyn std::future::Future<Output = Vec<Message>>
                                                        + Send,
                                                >,
                                            >
                                    })
                            } else {
                                app.bridge
                                    .history(channel.clone(), Some(window_latest))
                                    .map(|f| {
                                        Box::pin(f)
                                            as std::pin::Pin<
                                                Box<
                                                    dyn std::future::Future<Output = Vec<Message>>
                                                        + Send,
                                                >,
                                            >
                                    })
                            }
                        }
                    });
                    if let Ok(Some(read)) = read {
                        let mut window_msgs = cx.background_executor().spawn(read).await;
                        let mut fallback_to_start = before_creation;
                        if !before_creation
                            && !window_msgs.is_empty()
                            && !window_msgs
                                .first()
                                .and_then(|m| m.ts.secs())
                                .is_some_and(|secs| secs <= since)
                        {
                            let exact_latest = Ts::new(format!("{since}.999999"));
                            let exact = this.update(cx, |app, cx| {
                                if app.workspace_epoch != epoch
                                    || app.channel != channel
                                    || !app.messages.read(cx).is_current_jump(jump)
                                {
                                    return None;
                                }
                                if use_raw {
                                    app.bridge
                                        .raw_history(channel.clone(), Some(exact_latest))
                                        .map(|f| {
                                            Box::pin(f)
                                                as std::pin::Pin<
                                                    Box<
                                                        dyn std::future::Future<
                                                                Output = Vec<Message>,
                                                            > + Send,
                                                    >,
                                                >
                                        })
                                } else {
                                    app.bridge.history(channel.clone(), Some(exact_latest)).map(
                                        |f| {
                                            Box::pin(f)
                                                as std::pin::Pin<
                                                    Box<
                                                        dyn std::future::Future<
                                                                Output = Vec<Message>,
                                                            > + Send,
                                                    >,
                                                >
                                        },
                                    )
                                }
                            });
                            if let Ok(Some(exact_read)) = exact {
                                let exact_msgs = cx.background_executor().spawn(exact_read).await;
                                if !exact_msgs.is_empty() {
                                    window_msgs = exact_msgs;
                                }
                            }
                        }
                        if window_msgs.is_empty() && !before_creation {
                            let anchor = channel_created.map_or(0, |c| c.saturating_sub(1).max(0));
                            let after = Ts::new(format!("{anchor}.000000"));
                            let fallback = this.update(cx, |app, cx| {
                                if app.workspace_epoch != epoch
                                    || app.channel != channel
                                    || !app.messages.read(cx).is_current_jump(jump)
                                {
                                    return None;
                                }
                                if use_raw {
                                    app.bridge
                                        .raw_history_after(channel.clone(), after)
                                        .map(|f| {
                                            Box::pin(f)
                                                as std::pin::Pin<
                                                    Box<
                                                        dyn std::future::Future<
                                                                Output = Vec<Message>,
                                                            > + Send,
                                                    >,
                                                >
                                        })
                                } else {
                                    app.bridge.history_after(channel.clone(), after).map(|f| {
                                        Box::pin(f)
                                            as std::pin::Pin<
                                                Box<
                                                    dyn std::future::Future<Output = Vec<Message>>
                                                        + Send,
                                                >,
                                            >
                                    })
                                }
                            });
                            if let Ok(Some(read_after)) = fallback {
                                window_msgs = cx.background_executor().spawn(read_after).await;
                                fallback_to_start = true;
                            }
                        }
                        if !window_msgs.is_empty() {
                            let _ = this.update(cx, |app, cx| {
                                if app.workspace_epoch != epoch
                                    || app.channel != channel
                                    || !app.messages.read(cx).is_current_jump(jump)
                                {
                                    aborted = true;
                                    return;
                                }
                                app.resolve_named_users(&window_msgs);
                                let floor = (!app.ws.remote_history_start_known.contains(&channel))
                                    .then(|| {
                                        if use_raw {
                                            floor_before_raw.clone()
                                        } else {
                                            oldest_stored.clone()
                                        }
                                    })
                                    .flatten();
                                app.messages.update(cx, |list, cx| {
                                    list.set_detached_history(
                                        channel.clone(),
                                        window_msgs,
                                        crate::messages::DetachedSource::Local,
                                        cx,
                                    );
                                    if let Some(floor) = floor
                                        && let Some(det_gen) = list.detached_generation(&channel)
                                    {
                                        list.set_detached_store_oldest(&channel, det_gen, floor);
                                    }
                                });
                                reached = !fallback_to_start
                                    && since > 0
                                    && app
                                        .messages
                                        .read(cx)
                                        .oldest_loaded(cx)
                                        .and_then(|ts| ts.secs())
                                        .is_some_and(|secs| secs <= since);
                            });
                        } else {
                            exhausted_local = true;
                        }
                    } else {
                        aborted = true;
                    }
                }
                Plan::ContiguousLocal => {
                    for _ in 0..=JUMP_PAGES {
                        let step = this.update(cx, |app, cx| {
                            if app.workspace_epoch != epoch
                                || app.channel != channel
                                || !app.messages.read(cx).is_current_jump(jump)
                            {
                                return Err(());
                            }
                            let before = app.messages.read(cx).oldest_loaded(cx);
                            if since > 0
                                && before
                                    .as_ref()
                                    .and_then(|ts| ts.secs())
                                    .is_some_and(|secs| secs <= since)
                            {
                                return Ok(None);
                            }
                            let fut = if use_raw {
                                app.bridge
                                    .raw_history(channel.clone(), before.clone())
                                    .map(|f| {
                                        Box::pin(f)
                                            as std::pin::Pin<
                                                Box<
                                                    dyn std::future::Future<Output = Vec<Message>>
                                                        + Send,
                                                >,
                                            >
                                    })
                            } else {
                                app.bridge
                                    .history(channel.clone(), before.clone())
                                    .map(|f| {
                                        Box::pin(f)
                                            as std::pin::Pin<
                                                Box<
                                                    dyn std::future::Future<Output = Vec<Message>>
                                                        + Send,
                                                >,
                                            >
                                    })
                            };
                            Ok(fut.map(|read| (before, read)))
                        });
                        let (before, read) = match step {
                            Ok(Ok(Some(pair))) => pair,
                            Ok(Ok(None)) => {
                                reached = this
                                    .update(cx, |app, cx| {
                                        since > 0
                                            && app
                                                .messages
                                                .read(cx)
                                                .oldest_loaded(cx)
                                                .and_then(|ts| ts.secs())
                                                .is_some_and(|secs| secs <= since)
                                    })
                                    .unwrap_or(false);
                                break;
                            }
                            _ => {
                                aborted = true;
                                break;
                            }
                        };
                        let older = cx.background_executor().spawn(read).await;
                        if older.is_empty() {
                            exhausted_local = true;
                            break;
                        }
                        let landed = this.update(cx, |app, cx| {
                            if app.workspace_epoch != epoch
                                || app.channel != channel
                                || !app.messages.read(cx).is_current_jump(jump)
                            {
                                return Err(());
                            }
                            if use_raw {
                                app.ws
                                    .unverified_history_anchor
                                    .entry(channel.clone())
                                    .or_insert_with(|| floor_before_raw.clone());
                            }
                            app.resolve_named_users(&older);
                            app.messages.update(cx, |list, cx| {
                                if before.is_none() {
                                    list.set_history(channel.clone(), older, cx);
                                } else {
                                    list.prepend_history(channel.clone(), older, cx);
                                }
                            });
                            Ok(since > 0
                                && app
                                    .messages
                                    .read(cx)
                                    .oldest_loaded(cx)
                                    .and_then(|ts| ts.secs())
                                    .is_some_and(|secs| secs <= since))
                        });
                        match landed {
                            Ok(Ok(true)) => {
                                reached = true;
                                break;
                            }
                            Ok(Ok(false)) => {}
                            _ => {
                                aborted = true;
                                break;
                            }
                        }
                    }
                }
            }

            if aborted {
                return;
            }

            let _ = this.update_in(cx, |app, window, cx| {
                if app.workspace_epoch != epoch
                    || app.channel != channel
                    || !app.messages.read(cx).is_current_jump(jump)
                {
                    return;
                }
                let hit_start = matches!(
                    remote_outcome,
                    Some(slackless_core::HistoryRangeOutcome::Start)
                );
                if hit_start {
                    app.ws.remote_history_start_known.insert(channel.clone());
                }
                if !use_raw
                    && exhausted_local
                    && !allow_remote
                    && (hit_start || remote_outcome.is_none())
                    && app.messages.read(cx).detached_source(&channel).is_none()
                    && app.messages.read(cx).oldest_loaded(cx).is_some()
                {
                    app.ws.history_complete.insert(channel.clone());
                }
                let finish = if reached && !hit_start {
                    crate::messages::JumpFinish::Reached
                } else {
                    crate::messages::JumpFinish::Start
                };
                let reveal_unavailable = app
                    .messages
                    .update(cx, |list, cx| list.finish_jump(jump, finish, cx));
                if reveal_unavailable {
                    notify(
                        "Message not available",
                        "This message is no longer available in channel history.",
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Live mode: show the open thread's stored history (root + replies, oldest first), read
    /// off the UI thread. A read that a newer one overtook is dropped; one whose thread is no
    /// longer open is ignored by the panel.
    pub(in crate::app) fn load_thread(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        cx: &mut Context<Self>,
    ) {
        // Drop explicit-unread pins for any other thread, and also clear this thread's pin when
        // opening it fresh while the thread panel is hidden (close + reopen).
        let key = (channel.clone(), thread_ts.clone());
        if !self.thread_visible() {
            self.ws.explicit_unread_threads.remove(&key);
        }
        self.ws.explicit_unread_threads.retain(|k| k == &key);

        let Some(read) = self.bridge.thread(channel.clone(), thread_ts.clone()) else {
            return;
        };
        self.thread_generation += 1;
        let generation = self.thread_generation;
        let epoch = self.workspace_epoch;
        let (channel, thread_ts) = (channel.clone(), thread_ts.clone());
        cx.spawn(async move |this, cx| {
            let messages = cx.background_executor().spawn(read).await;
            this.update(cx, |app, cx| {
                if app.workspace_epoch == epoch && app.thread_generation == generation {
                    app.resolve_named_users(&messages);
                    let newest = (messages.len() > 1)
                        .then(|| messages.last().map(|m| m.ts.clone()))
                        .flatten();
                    let root_has_unread =
                        messages
                            .first()
                            .zip(newest.as_ref())
                            .is_some_and(|(root, last)| {
                                root.last_read.as_ref().is_some_and(|lr| last > lr)
                            });
                    app.thread.update(cx, |panel, cx| {
                        panel.set_thread(channel.clone(), thread_ts.clone(), messages, cx)
                    });
                    if app.thread_visible()
                        && !app
                            .ws
                            .explicit_unread_threads
                            .contains(&(channel.clone(), thread_ts.clone()))
                    {
                        let settings = app.preferences.read(cx).settings();
                        let allow_mark = settings.mark_read != 2
                            && (!settings.no_bg_mark_read || app.window_active);
                        if allow_mark && let Some(newest) = newest {
                            let should_mark = root_has_unread
                                || app.threads.read(cx).is_thread_unread(&channel, &thread_ts)
                                || app.sidebar.read(cx).has_thread_unreads();
                            if should_mark {
                                app.mark_thread_read(channel, thread_ts, newest, false, cx);
                            }
                        }
                    }
                }
            })
        })
        .detach();
    }

    /// Ask the core to look up `users` the snapshot lacks: members of other organizations,
    /// whom `users.list` leaves out, so they show by name instead of id.
    pub(in crate::app) fn resolve_users(&self, users: impl IntoIterator<Item = UserId>) {
        // Dedupe before sending: a page names the same few people many times. Which ids
        // really need `users.info` (the store holds no full record for them yet) the core
        // decides, so a boot-only record - a connect channel's external people, or guests -
        // still gets its full profile asked for.
        let named: Vec<UserId> = users
            .into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !named.is_empty() {
            self.bridge.send(WorkspaceCommand::ResolveUsers(named));
        }
    }

    /// [`App::resolve_users`] for the people `messages` name: authors, repliers and
    /// `<@U…>` / `<@U…|name>` mentions.
    pub(in crate::app) fn resolve_named_users(&self, messages: &[Message]) {
        self.resolve_users(messages.iter().flat_map(|message| {
            let mentions = extract_mentioned_user_ids(&message.text);
            message
                .user
                .iter()
                .chain(&message.reply_users)
                .cloned()
                .chain(mentions)
        }));
        let bots: Vec<slackless_core::types::BotId> = messages
            .iter()
            .filter(|m| m.bot_profile.is_none())
            .filter_map(|m| m.bot_id.clone())
            .filter(|id| self.fixtures.bot_profile(id).is_none())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !bots.is_empty() {
            self.bridge.send(WorkspaceCommand::ResolveBots(bots));
        }
    }
}

/// Extract valid Slack user IDs from `<@U…>` / `<@W…|name>` mention tokens in `text`.
///
/// Rejects empty or 1-char tokens, non-`U`/`W` prefixes, lowercase or punctuation garbage (e.g.
/// code snippets like `<@foo>`), and the built-in `"USLACKBOT"` sentinel so invalid tokens never
/// trigger doomed `users.info` requests.
pub(in crate::app) fn extract_mentioned_user_ids(text: &str) -> Vec<UserId> {
    text.split("<@")
        .skip(1)
        .filter_map(|rest| {
            let end = rest.find(['>', '|'])?;
            let token = &rest[..end];
            is_valid_slack_user_id(token).then(|| UserId::from(token))
        })
        .collect()
}

fn is_valid_slack_user_id(token: &str) -> bool {
    token.len() >= 2
        && token != "USLACKBOT"
        && matches!(token.as_bytes().first(), Some(b'U' | b'W'))
        && token
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_mentioned_user_ids_filters_invalid_and_slackbot_tokens() {
        let text = concat!(
            "Hi <@U0123ABC> and <@W99XYZ|Alice>, ",
            "ignore <@USLACKBOT>, <@USLACKBOT|Slackbot>, <@>, <@U>, <@W>, ",
            "<@Ulower1>, <@B01234>, <@C01234>, <@U01-23>, <@U01 23>, <@UNCLOSED, ",
            "and keep <@U1>."
        );
        let ids: Vec<String> = extract_mentioned_user_ids(text)
            .into_iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        assert_eq!(ids, vec!["U0123ABC", "W99XYZ", "U1"]);
    }

    #[::gpui::test]
    fn apply_loaded_history_guards_mark_read_on_live_bottom_and_explicit_unread(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::sync::Mutex;

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::TeamId;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0HIST");
        let ch = ChannelId::from("C0HIST");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "HistGuard".into(),
                    domain: "histguard".into(),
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
            workspace_url: "https://histguard.slack.com".into(),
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
        let app = mounted.borrow_mut().take().expect("mounted app");
        vcx.run_until_parked();
        let _ = handle.drain_commands();

        let make_history = |count: usize| -> Vec<Message> {
            (0..count)
                .map(|ix| Message {
                    ts: Ts::from(format!("1700001{:03}.000100", ix)),
                    user: Some(UserId::from("U0PEER")),
                    text: format!("history msg {ix}"),
                    ..Default::default()
                })
                .collect()
        };
        let has_mark_read = |cmds: &[Command]| {
            cmds.iter()
                .any(|c| matches!(c, Command::Messaging(MessagingCommand::MarkRead { .. })))
        };

        // 1. Fresh channel at live bottom marks read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.window_active = true;
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.mark_read = 1;
                    s.no_bg_mark_read = false;
                    prefs.load_settings(s, window, cx);
                });
                a.select(ch.clone(), cx);
            });
            let _ = handle.drain_commands();
            app.update(cx, |a, cx| {
                a.apply_loaded_history(&ch, make_history(40), None, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(
            has_mark_read(&handle.drain_commands()),
            "apply_loaded_history at live bottom must send MarkRead"
        );

        // 2. Scrolled up into older history must NOT send MarkRead on history reload.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.messages
                    .update(cx, |list, cx| list.scroll_to_item_for_test(0, cx));
            });
            let _ = window.draw(cx);
            app.update(cx, |a, cx| {
                assert!(!a.messages.read(cx).is_at_live_bottom(cx));
                a.apply_loaded_history(&ch, make_history(41), None, cx);
            });
        });
        vcx.run_until_parked();
        assert!(
            !has_mark_read(&handle.drain_commands()),
            "apply_loaded_history while scrolled up must NOT mark newer messages read"
        );

        // 3. Detached far-back window must NOT send MarkRead on history reload.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.messages.update(cx, |list, cx| {
                    list.show_latest(cx);
                    list.set_detached_history(
                        ch.clone(),
                        vec![Message {
                            ts: Ts::from("1600000000.000100"),
                            user: Some(UserId::from("U0PEER")),
                            text: "far back".into(),
                            ..Default::default()
                        }],
                        crate::messages::DetachedSource::Local,
                        cx,
                    );
                });
                assert!(!a.messages.read(cx).is_at_live_bottom(cx));
                a.apply_loaded_history(&ch, make_history(42), None, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(
            !has_mark_read(&handle.drain_commands()),
            "apply_loaded_history while detached must NOT mark read"
        );

        // 4. Reattached at live bottom, but channel in explicit_unread must NOT send MarkRead.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.messages.update(cx, |list, cx| list.show_latest(cx));
            });
            let _ = window.draw(cx);
            app.update(cx, |a, cx| {
                assert!(a.messages.read(cx).is_at_live_bottom(cx));
                a.ws.explicit_unread.insert(ch.clone());
                a.apply_loaded_history(&ch, make_history(43), None, cx);
            });
        });
        vcx.run_until_parked();
        assert!(
            !has_mark_read(&handle.drain_commands()),
            "apply_loaded_history must NOT wipe out explicit Mark as unread"
        );
    }
}
