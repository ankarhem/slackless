//! Navigation history, workspace switching, search menu, and top-level views.

mod huddle;
mod links;
mod tabs;

use super::*;

impl App {
    pub(super) fn open_later(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Todos, cx);
        self.later_from_saved = false;
        self.show_later(cx);
    }

    pub(super) fn open_saved(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Saved, cx);
        self.later_from_saved = true;
        self.show_later(cx);
    }

    pub(super) fn show_later(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.close_full_column_views(cx);
        self.page = MainPage::Later;
        self.sidebar.update(cx, |s, cx| {
            if self.later_from_saved {
                s.set_home_page(Some(crate::sidebar::HomePage::Saved), cx);
            } else {
                s.show_nav(NavItem::Todos, cx);
            }
        });
        self.bridge.send(MessagingCommand::LoadSaved);
        self.sync_window_title(cx);
        cx.notify();
    }

    /// Transition the right-hand flexpane, always clearing open-thread tint when leaving
    /// `RightPane::Thread`, pausing or closing `ProfilePanel` (and cancelling its clock ticker)
    /// when leaving `RightPane::Profile` (resuming it when returning), and resetting
    /// `ConversationTab::Pins` when leaving `RightPane::Pins`.
    pub(super) fn set_right_pane(&mut self, mut next: RightPane, cx: &mut Context<Self>) {
        // Never allow `RightPane::Thread` while the Activity split already mounts `self.thread`.
        if next.is_thread() && self.activity_split_thread_open() {
            next = RightPane::None;
        }
        let prev = self.right_pane;
        if prev.is_thread() && !next.is_thread() {
            if let Some((channel, thread_ts, text)) =
                self.thread.update(cx, |panel, cx| panel.save_draft(cx))
            {
                self.sync_thread_draft(channel, thread_ts, text);
            }
            self.messages
                .update(cx, |list, cx| list.set_open_thread(None, cx));
            self.unreads
                .update(cx, |unreads, cx| unreads.set_open_thread(None, cx));
        }
        if matches!(prev, RightPane::Profile { .. }) && !matches!(next, RightPane::Profile { .. }) {
            if matches!(next, RightPane::None) {
                self.profile.update(cx, |p, _| p.pause_clock());
            } else {
                self.profile.update(cx, |p, cx| p.close(cx));
            }
        }
        if prev.is_pins() && !next.is_pins() && self.tab == ConversationTab::Pins {
            self.tab = ConversationTab::Messages;
        }
        self.right_pane = next;
        if matches!(next, RightPane::Profile { .. }) {
            self.profile.update(cx, |p, cx| p.resume_clock(cx));
        }
        if next.is_thread()
            && let Some((channel, thread_ts)) = self.thread.read(cx).open_thread()
        {
            if channel == self.channel {
                self.messages.update(cx, |list, cx| {
                    list.set_open_thread(Some(thread_ts.clone()), cx)
                });
            }
            self.unreads.update(cx, |unreads, cx| {
                unreads.set_open_thread(Some((channel, thread_ts)), cx)
            });
        }
    }

    /// Load `(channel, thread_ts)` into `self.thread` (warm LRU or bounded 1-row root seed, then
    /// background store read + Slack `conversations.replies` refresh). Does not touch `right_pane`.
    fn load_thread_panel(&mut self, channel: ChannelId, thread_ts: Ts, cx: &mut Context<Self>) {
        let thread_warm = self.thread.read(cx).has_cached(&channel, &thread_ts);
        let mut seed_root = self
            .messages
            .read(cx)
            .message_by_ts(&channel, &thread_ts, cx)
            .or_else(|| self.unreads.read(cx).message_by_ts(&channel, &thread_ts));
        // When opening a cold thread whose root isn't in memory (e.g. from Activity or a
        // permalink), fetch only the single root row via an O(1) WAL PK lookup so frame 0 renders
        // immediately without ever deserializing hundreds/thousands of replies on the UI thread.
        if !thread_warm && seed_root.is_none() {
            seed_root = self.bridge.thread_root_sync(&channel, &thread_ts);
            if let Some(root) = seed_root.as_ref() {
                self.resolve_named_users(std::slice::from_ref(root));
            }
        }
        self.thread.update(cx, |panel, cx| {
            panel.open(channel.clone(), thread_ts.clone(), seed_root, cx)
        });
        self.sync_thread_bar(cx);
        // Live mode: load the full stored thread once off the UI thread (guarded by workspace
        // epoch and thread generation), then refresh from Slack (fixture mode: both are no-ops).
        self.load_thread(&channel, &thread_ts, cx);
        self.bridge
            .send(MessagingCommand::OpenThread { channel, thread_ts });
        self.show_typing(cx);
    }

    pub(super) fn open_thread(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        cx: &mut Context<Self>,
    ) {
        let in_activity_thread_split = self.activity_split_thread_open();
        self.load_thread_panel(channel, thread_ts, cx);
        self.thread.update(cx, |panel, cx| {
            panel.set_show_channel_context(in_activity_thread_split, cx)
        });
        if !in_activity_thread_split {
            self.set_right_pane(RightPane::Thread, cx);
            if self.tab == ConversationTab::Pins {
                self.tab = ConversationTab::Messages;
            }
        }
        cx.notify();
    }

    /// Hide the thread panel and drop the open-thread tint from the transcript.
    pub(super) fn close_thread(&mut self, cx: &mut Context<Self>) {
        if self.right_pane.is_thread() {
            self.set_right_pane(RightPane::None, cx);
        } else {
            self.messages
                .update(cx, |list, cx| list.set_open_thread(None, cx));
            self.unreads
                .update(cx, |unreads, cx| unreads.set_open_thread(None, cx));
        }
        if self.activity_split.is_thread() {
            self.clear_activity_split(cx);
        }
    }

    pub(super) fn toggle_pins(&mut self, cx: &mut Context<Self>) {
        if self.right_pane.is_pins() {
            self.set_right_pane(RightPane::None, cx);
        } else {
            self.set_right_pane(RightPane::Pins, cx);
            self.load_tab_data(&ConversationTab::Pins);
        }
        cx.notify();
    }

    /// Toggle the leftmost workspace switcher rail (`Cmd+Shift+S` / View menu) and persist.
    pub(super) fn toggle_workspace_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preferences.update(cx, |prefs, cx| {
            let mut next = prefs.settings().clone();
            next.show_workspace_rail = !next.show_workspace_rail;
            prefs.load_settings(next, window, cx);
        });
        self.apply_preferences(window, cx);
        cx.notify();
    }

    /// Hide the open right sidebar (thread, profile, or pins) or restore the last hidden one
    /// (`Cmd+.` / View > Toggle Right Sidebar).
    pub(super) fn toggle_right_pane(&mut self, cx: &mut Context<Self>) {
        if self.right_pane.is_open() {
            self.last_right_pane = Some(self.right_pane);
            self.set_right_pane(RightPane::None, cx);
        } else {
            match self.last_right_pane {
                Some(RightPane::Thread) => {
                    if !self.activity_split_thread_open()
                        && let Some((channel, thread_ts)) = self.thread.read(cx).open_thread()
                        && (channel == self.channel || self.page == MainPage::Unreads)
                    {
                        self.load_thread(&channel, &thread_ts, cx);
                        self.set_right_pane(RightPane::Thread, cx);
                    } else {
                        self.set_right_pane(RightPane::Pins, cx);
                        if !self.fixtures.sample && !self.ws.pins.contains_key(&self.channel) {
                            self.bridge
                                .send(MessagingCommand::LoadPins(self.channel.clone()));
                        }
                    }
                }
                Some(pane @ RightPane::Profile { .. }) => {
                    if self.profile.read(cx).is_open() {
                        self.set_right_pane(pane, cx);
                    } else {
                        self.set_right_pane(RightPane::Pins, cx);
                        if !self.fixtures.sample && !self.ws.pins.contains_key(&self.channel) {
                            self.bridge
                                .send(MessagingCommand::LoadPins(self.channel.clone()));
                        }
                    }
                }
                Some(RightPane::Pins) => {
                    self.set_right_pane(RightPane::Pins, cx);
                }
                _ => {
                    self.set_right_pane(RightPane::Pins, cx);
                    if !self.fixtures.sample && !self.ws.pins.contains_key(&self.channel) {
                        self.bridge
                            .send(MessagingCommand::LoadPins(self.channel.clone()));
                    }
                }
            }
        }
        cx.notify();
    }

    /// Jump to the oldest unread message in the current conversation (`Cmd+J`). Like Slack's,
    /// it stays put when nothing here is unread; the next unread conversation is
    /// `Option+Shift+Down`.
    pub(super) fn jump_to_unread(&mut self, cx: &mut Context<Self>) {
        self.messages.update(cx, |list, cx| list.jump_to_unread(cx));
    }

    /// Return to the Home navigation tab and current conversation (`Cmd+Shift+H`).
    pub(super) fn open_home(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.record_nav(&NavPlace::Channel(self.channel.clone()), cx);
        self.close_full_column_views(cx);
        self.sidebar.update(cx, |sidebar, cx| sidebar.show_home(cx));
        self.sync_window_title(cx);
        cx.notify();
    }

    /// Swap rail tiles `from` and `to` and persist the order (`F-CORE-003`). Only the rail's
    /// order changes: every workspace keeps its slot, so its events, drafts and Later items
    /// stay its own.
    pub(super) fn reorder_workspace(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let len = self.rail.len();
        if from == to || from >= len || to >= len {
            return;
        }
        self.rail.swap(from, to);
        let order: Vec<String> = (self.rail.iter())
            .map(|&ix| self.slots[ix].team.id.as_str().to_owned())
            .collect();
        // Persist the rail order to every workspace's local store so cold launch reads the
        // latest order no matter which workspace sits first in SessionStore.
        for ix in 0..self.slots.len() {
            if let Some(write) = self
                .workspace_bridge(ix)
                .and_then(|bridge| bridge.remember(&WORKSPACE_ORDER, order.as_slice()))
            {
                cx.background_executor().spawn(write).detach();
            }
        }
        self.sync_rail(cx);
        self.sync_badge(cx);
        self.update_menus(cx);
    }

    /// The hover card's "Message": open the DM with `user` — the existing IM, else (live)
    /// have Slack open (or create) it, like the New message view's people picks.
    pub(super) fn message_user(
        &mut self,
        user: &UserId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_hover_card(cx);
        if let Some(dm) = self
            .fixtures
            .dms
            .iter()
            .find(|dm| dm.user.as_ref() == Some(user))
            .map(|dm| dm.id.clone())
        {
            self.select(dm, cx);
        } else if self.bridge.store().is_some() {
            self.bridge.send(ChannelCommand::OpenDm {
                users: vec![user.clone()],
            });
        } else {
            notify(
                "Needs a live workspace",
                "Sign in to start a new DM with this person.",
                window,
                cx,
            );
        }
    }

    /// The currently visible place for Back/Forward navigation history.
    pub(super) fn current_place(&self, cx: &gpui::App) -> NavPlace {
        match self.page {
            MainPage::CatchUp => NavPlace::CatchUp,
            MainPage::Search => NavPlace::Search,
            MainPage::Compose => NavPlace::Compose,
            MainPage::Threads => NavPlace::Threads,
            MainPage::Unreads => NavPlace::Unreads,
            MainPage::Huddles => NavPlace::Huddles,
            MainPage::Drafts => NavPlace::Drafts,
            MainPage::Later => {
                if self.later_from_saved {
                    NavPlace::Saved
                } else {
                    NavPlace::Todos
                }
            }
            MainPage::Directory => NavPlace::Directories,
            MainPage::Tools => NavPlace::Tools,
            MainPage::Activity => NavPlace::Activity,
            MainPage::Files => NavPlace::Files,
            MainPage::Channel => {
                if self.sidebar.read(cx).active_nav() == NavItem::Files {
                    NavPlace::Files
                } else {
                    NavPlace::Channel(self.channel.clone())
                }
            }
        }
    }

    /// Record the current place before moving to `dest`.
    pub(super) fn record_nav(&mut self, dest: &NavPlace, cx: &gpui::App) {
        let cur = self.current_place(cx);
        if cur != *dest {
            self.back.push(cur);
            self.forward.clear();
        }
    }

    pub(super) fn select(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Channel(channel.clone()), cx);
        self.navigate(channel, cx);
    }

    /// Whether the main column is currently showing `self.channel`'s transcript (either on the
    /// Channel page or in the Activity channel split pane, as opposed to a full-column overlay or
    /// thread-only Activity split).
    pub(super) fn transcript_visible(&self, cx: &gpui::App) -> bool {
        (self.page == MainPage::Channel
            && self.sidebar.read(cx).active_nav() != crate::sidebar::NavItem::Files)
            || self.activity_split_channel_open()
    }

    /// Show `channel` as the user's choice, leaving any full-column view (search, drafts,
    /// later). History is the caller's: [`App::select`] records it, back/forward replay it.
    pub(super) fn navigate(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        let was_covered = !self.transcript_visible(cx);
        self.ws.chosen = true;
        self.close_full_column_views(cx);
        self.close_hover_card(cx);
        cx.notify();
        if channel == self.channel && was_covered {
            self.maybe_mark_open_read(cx);
        }
        self.show_conversation(channel, cx);
    }

    fn show_search(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.close_full_column_views(cx);
        self.page = MainPage::Search;
        self.sync_window_title(cx);
        cx.notify();
    }

    fn show_compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_draft(cx);
        let fixtures = self.fixtures.clone();
        self.compose
            .update(cx, |view, cx| view.set_fixtures(fixtures, cx));
        self.close_full_column_views(cx);
        self.page = MainPage::Compose;
        self.sync_window_title_in(window);
        cx.notify();
    }

    fn go_to_place(&mut self, place: NavPlace, window: &mut Window, cx: &mut Context<Self>) {
        match place {
            NavPlace::Channel(ch) => self.navigate(ch, cx),
            NavPlace::CatchUp => self.show_catchup(window, cx),
            NavPlace::Search => self.show_search(cx),
            NavPlace::Compose => self.show_compose(window, cx),
            NavPlace::Threads => self.show_threads(cx),
            NavPlace::Unreads => self.show_unreads(window, cx),
            NavPlace::Huddles => self.show_huddles(cx),
            NavPlace::Drafts => self.show_drafts(cx),
            NavPlace::Saved => {
                self.later_from_saved = true;
                self.show_later(cx);
            }
            NavPlace::Todos => {
                self.later_from_saved = false;
                self.show_later(cx);
            }
            NavPlace::Directories => self.show_directory(cx),
            NavPlace::Activity => self.show_activity(window, cx),
            NavPlace::Files => self.show_files(cx),
            NavPlace::Tools => self.show_tools(cx),
        }
        self.sync_window_title_in(window);
    }

    /// Slack's back arrow (Cmd+[, mouse Back): the place before this one.
    pub(super) fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(previous) = self.back.pop() {
            let cur = self.current_place(cx);
            self.forward.push(cur);
            self.go_to_place(previous, window, cx);
        }
    }

    /// Slack's forward arrow (Cmd+], mouse Forward): undo the last back.
    pub(super) fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(next) = self.forward.pop() {
            let cur = self.current_place(cx);
            self.back.push(cur);
            self.go_to_place(next, window, cx);
        }
    }

    /// The history clock's "Recent" list: the open conversation, then the recently left
    /// ones still in the snapshot, each with Slack's kind icon.
    pub(super) fn recent_entries(&self) -> Vec<(ChannelId, SharedString, IconName)> {
        /// Slack lists about this many before its "Show more".
        const SHOWN: usize = 25;
        std::iter::once(&self.channel)
            .chain(&self.recent)
            .filter_map(|id| {
                let conversation = self.fixtures.conversation(id)?;
                let (label, icon) = match conversation.kind() {
                    ConversationKind::PublicChannel => (
                        conversation.name.clone().unwrap_or_else(|| id.to_string()),
                        IconName::Hash,
                    ),
                    ConversationKind::PrivateChannel => (
                        conversation.name.clone().unwrap_or_else(|| id.to_string()),
                        IconName::Lock,
                    ),
                    ConversationKind::Im => (
                        self.fixtures.conversation_label(conversation),
                        IconName::User,
                    ),
                    ConversationKind::Mpim => (
                        self.fixtures.conversation_label(conversation),
                        IconName::Users,
                    ),
                };
                Some((id.clone(), SharedString::from(label), icon))
            })
            .take(SHOWN)
            .collect()
    }

    /// A link to `channel` like Slack's "Copy link": the workspace's archive URL.
    pub(super) fn conversation_link(&self, channel: &ChannelId) -> String {
        let team = self.team();
        if team.domain.is_empty() {
            format!("https://app.slack.com/client/{}/{channel}", team.id)
        } else {
            format!("https://{}.slack.com/archives/{channel}", team.domain)
        }
    }

    /// The header's search icon: the top search field scoped to this channel, like Slack's
    /// "Search in #channel".
    /// Whether the main center column is currently showing the conversation transcript.
    pub(super) fn showing_transcript(&self) -> bool {
        self.page == MainPage::Channel || self.activity_split_channel_open()
    }

    pub(super) fn search_in_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scope = if self.preferences.read(cx).settings().search_in_channel {
            self.fixtures
                .conversation(&self.channel)
                .map(|c| match c.kind() {
                    ConversationKind::PublicChannel | ConversationKind::PrivateChannel => {
                        match c.name.as_deref().filter(|n| !n.is_empty()) {
                            Some(name) => format!("in:#{name} "),
                            None => format!("in:<#{}> ", c.id),
                        }
                    }
                    ConversationKind::Im | ConversationKind::Mpim => {
                        format!("in:<#{}> ", c.id)
                    }
                })
                .unwrap_or_default()
        } else {
            String::new()
        };
        self.search
            .update(cx, |search, cx| search.set_value(scope, window, cx));
        self.search.read(cx).focus_handle(cx).focus(window, cx);
        self.open_search_menu(cx);
    }

    /// Cycle keyboard focus between app panes (`F6` / `Shift+F6`), or between canvas regions
    /// when a Canvas tab is active (`F-COLLAB-194`).
    pub(super) fn cycle_pane_focus(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let showing_canvas = self.tab == ConversationTab::Canvas && self.transcript_visible(cx);
        if showing_canvas {
            let key = if self.fixtures.sample {
                "fixture".to_owned()
            } else {
                self.ws
                    .active_canvas
                    .clone()
                    .unwrap_or_else(|| "live-canvas".to_owned())
            };
            let has_outline = if self.fixtures.sample {
                true
            } else {
                self.ws
                    .canvases
                    .get(&key)
                    .and_then(|r| r.as_ref().ok())
                    .is_some_and(|doc| doc.outline_headings().len() >= 2)
            };
            let _ =
                crate::canvas::cycle_canvas_focus_region(&key, forward, has_outline, window, cx);
            return;
        }
        let has_right = self.right_pane.is_open();
        let count = if has_right { 4 } else { 3 };
        self.pane_focus = if forward {
            (self.pane_focus + 1) % count
        } else {
            (self.pane_focus + count - 1) % count
        };
        match self.pane_focus {
            0 => self.sidebar.update(cx, |s, cx| s.focus_find(window, cx)),
            1 => self.focus.focus(window, cx),
            2 => self.composer.update(cx, |c, cx| c.focus_input(window, cx)),
            3 => match self.right_pane {
                RightPane::Profile { .. } => {
                    self.profile.read(cx).focus_handle(cx).focus(window, cx)
                }
                RightPane::Thread => self.thread.update(cx, |t, cx| t.focus_composer(window, cx)),
                RightPane::Pins | RightPane::None => self.focus.focus(window, cx),
            },
            _ => self.focus.focus(window, cx),
        }
    }

    /// The slot of the workspace `team_id` names.
    pub(in crate::app) fn workspace_index_for(
        &self,
        team_id: &slackless_core::types::TeamId,
    ) -> Option<usize> {
        self.rail
            .iter()
            .copied()
            .find(|&ix| self.slots[ix].team.id == *team_id)
    }

    /// Build the list of all mounted workspace archives (active + parked live workspaces, or all
    /// fixture workspaces in sample mode) and hand them to `SearchView` for "All workspaces" FTS5.
    pub(in crate::app) fn sync_search_workspace_sources(&self, cx: &mut Context<Self>) {
        self.sync_search_workspace_sources_inner(true, cx);
    }

    fn sync_search_workspace_sources_inner(&self, refresh: bool, cx: &mut Context<Self>) {
        let mut sources: Vec<SearchWorkspaceSource> = Vec::new();
        if !self.fixtures.sample {
            for &idx in &self.rail {
                let slot = &self.slots[idx];
                if let Some(bridge) = self.workspace_bridge(idx)
                    && let (Some(store), Some(tid)) =
                        (bridge.read_store_clone(), bridge.team_id().cloned())
                {
                    let name = Some(slot.team.name.clone())
                        .filter(|n| !n.trim().is_empty())
                        .unwrap_or_else(|| tid.to_string());
                    sources.push(SearchWorkspaceSource {
                        team_id: tid,
                        name,
                        store,
                    });
                }
            }
        } else {
            for &idx in &self.rail {
                let team = &self.slots[idx].team;
                let fx = self
                    .workspace_fixtures(idx)
                    .unwrap_or_else(|| Arc::new(fixtures::workspace(idx)));
                if let Some(store) = fixture_archive_for(&fx, &team.id) {
                    sources.push(SearchWorkspaceSource {
                        team_id: team.id.clone(),
                        name: team.name.clone(),
                        store,
                    });
                }
            }
        }
        self.results.update(cx, |results, cx| {
            if refresh {
                results.set_workspace_sources(sources, cx);
            } else {
                results.set_workspace_sources_quiet(sources);
            }
        });
    }

    /// Jump to a search hit located in `workspace`: switches workspace if needed, selects the
    /// channel, and reveals `ts` in the transcript.
    pub(in crate::app) fn open_message_in_workspace(
        &mut self,
        workspace: &slackless_core::types::TeamId,
        channel: ChannelId,
        ts: Ts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.workspace_index_for(workspace) else {
            notify(
                "Workspace not loaded",
                format!(
                    "Workspace {} is archived on disk but not currently signed in.",
                    workspace
                ),
                window,
                cx,
            );
            return;
        };
        if idx != self.workspace {
            self.switch_workspace(idx, window, cx);
        }
        self.select(channel, cx);
        self.messages.update(cx, |list, cx| list.reveal(&ts, cx));
    }

    /// Search messages for `query`, showing results in place of the message column. The
    /// pill's Enter and the dropdown's rows both land here; the dropdown's filter chips
    /// (and only its non-empty query) narrow the run and join its history.
    pub(super) fn run_message_search(&mut self, query: String, cx: &mut Context<Self>) {
        let query = query.trim().to_owned();
        self.save_draft(cx);
        self.record_nav(&NavPlace::Search, cx);
        self.sync_search_workspace_sources_inner(false, cx);
        let filters = self
            .search_menu
            .read(cx)
            .search_filters(&self.channel, &self.fixtures.self_user);
        self.results.update(cx, |results, cx| {
            results.run_with_filters(query.clone(), filters, cx)
        });
        self.close_full_column_views(cx);
        self.page = MainPage::Search;
        if !query.is_empty() {
            self.search_menu
                .update(cx, |menu, cx| menu.record_search(&query, cx));
            let history = self.search_menu.read(cx).history().to_vec();
            if let Some(write) = self.bridge.remember(&SEARCH_HISTORY, history.as_slice()) {
                cx.background_executor().spawn(write).detach();
            }
        }
        self.sync_window_title(cx);
        cx.notify();
    }

    /// Open the search pill's dropdown under the pill: the empty-query sections (unreads
    /// & drafts, recent places) are computed here, once per open.
    pub(super) fn open_search_menu(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.search_menu_snapshot(cx);
        let query = self.search.read(cx).value().to_string();
        self.search_menu
            .update(cx, |menu, cx| menu.open(snapshot, &query, cx));
        self.search_menu_open = true;
        cx.notify();
    }

    /// Fold the dropdown and put the field's placeholder back to its resting text,
    /// leaving focus alone: a blur, a search run or a workspace switch folds this way, so
    /// whatever took the focus (a dialog, the field itself) keeps it.
    pub(super) fn fold_search_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search_menu_open {
            return;
        }
        self.search_menu_open = false;
        self.search.update(cx, |state, cx| {
            state.set_placeholder(SharedString::from(SEARCH_PLACEHOLDER), window, cx)
        });
        cx.notify();
    }

    /// Fold the dropdown and blur the pill (Escape or a click outside it): the open menu
    /// ghosts the row under the pointer or the arrows.
    pub(super) fn close_search_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search_menu_open {
            return;
        }
        self.fold_search_menu(window, cx);
        self.focus.focus(window, cx);
    }

    /// The dropdown's empty-query rows: conversations with unread messages (the sidebar's
    /// own read state) or a saved draft, then the recently left ones, current excluded —
    /// it is the place the user is jumping from.
    pub(super) fn search_menu_snapshot(&self, cx: &Context<Self>) -> Snapshot {
        let mut unreads = self.sidebar.read(cx).unread_ids();
        let drafts = self.drafts.read(cx);
        for conversation in self.fixtures.channels.iter().chain(&self.fixtures.dms) {
            if conversation.id != self.channel
                && !unreads.contains(&conversation.id)
                && drafts.draft(self.workspace, &conversation.id).is_some()
            {
                unreads.push(conversation.id.clone());
            }
        }
        // Slack lists them by latest activity, newest first.
        unreads.sort_by_cached_key(|id| {
            std::cmp::Reverse(self.fixtures.counts.get(id).and_then(|n| n.latest.clone()))
        });
        let recents = self
            .recent
            .iter()
            .filter(|id| self.fixtures.conversation(id).is_some())
            .cloned()
            .collect();
        let (mentions, threads) = self.sidebar.read(cx).search_unread_counts();
        Snapshot {
            unreads,
            recents,
            mentions,
            threads,
        }
    }

    /// "Leave channel": it drops out of the sidebar at once and the view steps back, as in
    /// Slack; the core leaves on Slack and stores the channel as left.
    pub(super) fn leave(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.bridge
            .send(ChannelCommand::LeaveConversation(channel.clone()));
        self.ws.counts.remove(&channel);
        self.back
            .retain(|p| *p != NavPlace::Channel(channel.clone()));
        self.forward
            .retain(|p| *p != NavPlace::Channel(channel.clone()));
        self.reload_live(window, cx);
        if self.channel == channel {
            let fallback = self
                .fixtures
                .dms
                .iter()
                .chain(self.fixtures.channels.iter())
                .find(|c| c.id != channel)
                .map(|c| c.id.clone())
                .unwrap_or_else(|| first_conversation(&self.fixtures));
            match self.back.pop() {
                Some(NavPlace::Channel(ch)) => {
                    self.navigate(ch, cx);
                }
                Some(non_channel) => {
                    // Always move `self.channel` off the left conversation even when stepping back
                    // to a non-channel page (Threads, Activity, Unreads, etc.) so `open_home`,
                    // History menus, and `LAST_CONVERSATION` never remain pinned to it.
                    self.show_conversation(fallback, cx);
                    self.go_to_place(non_channel, window, cx);
                }
                None => {
                    self.navigate(fallback, cx);
                }
            }
        }
        // Scrub `recent` after navigating away so `show_conversation` does not re-record the
        // channel we just left at the top of the history list.
        self.recent.retain(|c| *c != channel);
        if let Some(write) = self.bridge.remember(&RECENT_PLACES, self.recent.as_slice()) {
            cx.background_executor().spawn(write).detach();
        }
        self.update_menus(cx);
    }

    /// Open `channel` in the transcript (a no-op when it already is): the sidebar selection,
    /// the core's open conversation, its history and its draft follow.
    pub(super) fn show_conversation(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        if channel == self.channel {
            return;
        }
        self.close_hover_card(cx);
        if let Some(write) = self.bridge.remember(&LAST_CONVERSATION, &channel) {
            cx.background_executor().spawn(write).detach();
        }
        /// Recent conversations kept for the history menu.
        const RECENT_MAX: usize = 50;
        let left = self.channel.clone();
        self.recent
            .retain(|c| !c.as_str().is_empty() && *c != left && *c != channel);
        if !left.as_str().is_empty() {
            self.recent.insert(0, left);
        }
        self.recent.truncate(RECENT_MAX);
        *self.ws.visits.entry(channel.clone()).or_default() += 1;
        if let Some(write) = self.bridge.remember(&RECENT_PLACES, self.recent.as_slice()) {
            cx.background_executor().spawn(write).detach();
        }
        self.save_draft(cx);
        // Leaving a channel the user explicitly marked unread releases the in-view auto-mark
        // suppression so returning to it later marks it read again (while leaving it unread now).
        self.ws.explicit_unread.remove(&self.channel);
        self.ws.unverified_history_anchor.remove(&self.channel);
        self.ws.unverified_history_anchor.remove(&channel);
        self.ws.attached_older_retry_after.remove(&self.channel);
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_selected(channel.clone(), cx));
        self.bridge
            .send(ChannelCommand::CloseConversation(self.channel.clone()));
        if let Some(pending) = self.pending_remote_jump.take()
            && pending.channel != self.channel
        {
            self.bridge
                .send(ChannelCommand::CancelHistoryJump(pending.channel));
        }
        self.bridge
            .send(ChannelCommand::OpenConversation(channel.clone()));
        if !self.fixtures.sample
            && let Some(conv) = self.fixtures.conversation(&channel)
            && matches!(
                conv.kind(),
                ConversationKind::PublicChannel | ConversationKind::PrivateChannel
            )
        {
            if self.ws.channel_prefs_requested.insert(channel.clone()) {
                self.bridge.send(ChannelCommand::FetchChannelPrefs {
                    channel: channel.clone(),
                });
            }
            if crate::app::messaging::is_broadcast_restricted(conv)
                && self.ws.channel_managers_requested.insert(channel.clone())
            {
                self.bridge.send(ChannelCommand::FetchChannelManagers {
                    channel: channel.clone(),
                });
            }
        }
        if self.prefetch_channel.as_ref() == Some(&channel) {
            self.prefetch_channel = None;
            self.prefetch_task = gpui::Task::ready(());
        }
        let channel_warm = self.messages.read(cx).has_cached(&channel);
        self.messages
            .update(cx, |list, cx| list.set_conversation(channel.clone(), cx));
        // Seed frame 0 immediately from the read-only WAL SQLite cache only when the channel
        // isn't already warm in `MessageList`'s LRU (either recently visited or speculatively
        // prefetched on hover/Cmd+K), avoiding redundant UI-thread SQLite reads. Cap the sync
        // seed to a single viewport tail (`COLD_SYNC_SEED_LIMIT`) so cold switches avoid
        // UI-thread JSON-deserialization stalls while async `load_history` fills the full
        // `HISTORY_LIMIT` page right behind it.
        if !channel_warm {
            const COLD_SYNC_SEED_LIMIT: usize = 20;
            if let Some(seed) = self
                .bridge
                .history_sync_tail(&channel, COLD_SYNC_SEED_LIMIT)
                && !seed.messages.is_empty()
            {
                self.resolve_named_users(&seed.messages);
                let mark_read_mode = self.preferences.read(cx).settings().mark_read;
                // Only consume the one-shot unread jump on frame 0 when the bounded tail already
                // reaches the channel's read cursor (or no older local rows exist); otherwise let
                // the full async `load_history` page jump to the true first unread row.
                let seed_covers_read = !seed.has_older
                    || self
                        .fixtures
                        .last_read(&channel)
                        .is_none_or(|read| seed.messages[0].ts <= *read);
                let floor = seed.floor.floor;
                self.messages.update(cx, |list, cx| {
                    list.set_history_with_floor(channel.clone(), seed.messages, Some(&floor), cx);
                    if mark_read_mode == 0 && seed_covers_read {
                        list.scroll_to_unread_once(cx);
                    }
                });
            }
        }
        self.load_history(&channel, cx);
        self.pending_remote_jump = None;
        self.ws.in_flight_attached_older = None;
        self.channel = channel;
        self.open_members = None;
        self.members_hover = (false, false);
        self.channel_people = None;
        self.sync_connect_orgs(cx);
        self.load_join_people(cx);
        self.close_thread(cx);
        if self.last_right_pane == Some(RightPane::Thread) {
            self.last_right_pane = None;
        }
        if matches!(self.right_pane, RightPane::Profile { over_thread: true }) {
            self.right_pane = RightPane::Profile { over_thread: false };
        }
        self.tab = ConversationTab::Messages;
        // An open pins panel follows the conversation: fetch the new one's pins.
        if self.right_pane.is_pins() {
            self.load_tab_data(&ConversationTab::Pins);
        }
        let ws_outbox = self.ws.outbox.clone();
        let ws_offline = self.is_connection_offline();
        self.thread.update(cx, |panel, cx| {
            panel.set_outbox(ws_outbox, cx);
            panel.set_offline(ws_offline, cx);
        });
        self.load_draft(cx);
        self.sync_composer_placeholder(cx);
        self.sync_window_title(cx);
        cx.notify();
        self.update_menus(cx);
        self.show_typing(cx);
    }

    /// Speculatively warm an inactive channel's local SQLite history page into `MessageList`'s
    /// LRU and kick off author avatar fetches off the UI thread (triggered by sidebar hover or
    /// Quick-Switcher highlight). Never repaints the active channel or blocks the UI thread.
    pub(in crate::app) fn prefetch_conversation(
        &mut self,
        channel: ChannelId,
        cx: &mut Context<Self>,
    ) {
        if self.fixtures.sample
            || channel == self.channel
            || self.messages.read(cx).has_cached(&channel)
            || self.prefetch_channel.as_ref() == Some(&channel)
        {
            return;
        }
        let Some(read) = self.bridge.history(channel.clone(), None) else {
            return;
        };
        let fetcher = self.bridge.fetcher();
        let epoch = self.workspace_epoch;
        self.prefetch_channel = Some(channel.clone());
        self.prefetch_task = cx.spawn(async move |this, cx| {
            let history = cx.background_executor().spawn(read).await;
            let _ = this.update(cx, |app, cx| {
                if app.prefetch_channel.as_ref() == Some(&channel) {
                    app.prefetch_channel = None;
                }
                if app.workspace_epoch != epoch || app.channel == channel || history.is_empty() {
                    return;
                }
                app.resolve_named_users(&history);
                // Pre-warm up to 8 recent authors' avatars in the Fetcher LRU / disk cache so
                // clicking into the channel paints photos immediately.
                if let Some(fetcher) = fetcher {
                    let mut seen_urls = HashSet::new();
                    let urls: Vec<String> = history
                        .iter()
                        .rev()
                        .filter_map(|m| m.user.as_ref())
                        .filter_map(|uid| app.fixtures.user(uid))
                        .filter_map(|u| crate::avatars::photo_url(&u.profile, 36.))
                        .filter(|url| seen_urls.insert((*url).to_owned()))
                        .take(8)
                        .map(str::to_owned)
                        .collect();
                    if !urls.is_empty() {
                        cx.background_executor()
                            .spawn(async move {
                                for url in urls {
                                    let _ = fetcher.get(url).await;
                                }
                            })
                            .detach();
                    }
                }
                app.messages
                    .update(cx, |list, _| list.warm_history(channel, history));
            });
        });
    }

    /// Slack's Opt+Up/Down (any row) and Opt+Shift+Up/Down (unread rows): open the sidebar
    /// conversation above or below the open one.
    pub(super) fn step_conversation(
        &mut self,
        forward: bool,
        unread_only: bool,
        cx: &mut Context<Self>,
    ) {
        let next = self
            .sidebar
            .read(cx)
            .step(&self.channel, forward, unread_only);
        if let Some(next) = next {
            self.select(next, cx);
        }
    }

    /// Cmd+= / Cmd+- step Preferences' zoom a level up or down (`None`, Cmd+0: 100%), which
    /// applies it.
    pub(super) fn step_zoom(&mut self, step: Option<isize>, cx: &mut Context<Self>) {
        let level = self.preferences.read(cx).settings().zoom;
        let next = match step {
            Some(step) => level
                .saturating_add_signed(step)
                .min(crate::zoom::FACTORS.len() - 1),
            None => crate::zoom::ACTUAL_SIZE,
        };
        self.preferences
            .update(cx, |prefs, cx| prefs.set_zoom(next, cx));
    }

    /// Put `views` on screen as the workspace views; returns the ones they replace.
    pub(super) fn swap_views(&mut self, views: WorkspaceViews) -> WorkspaceViews {
        WorkspaceViews {
            sidebar: mem::replace(&mut self.sidebar, views.sidebar),
            messages: mem::replace(&mut self.messages, views.messages),
            thread: mem::replace(&mut self.thread, views.thread),
            results: mem::replace(&mut self.results, views.results),
            browser: mem::replace(&mut self.browser, views.browser),
            profile: mem::replace(&mut self.profile, views.profile),
            switcher: mem::replace(&mut self.switcher, views.switcher),
        }
    }

    /// The shown workspace's team.
    pub(super) fn team(&self) -> &Team {
        &self.slots[self.workspace].team
    }

    /// Every workspace's team in rail order: what the rail, the menus and the menu bar item
    /// list.
    pub(super) fn rail_teams(&self) -> Vec<Team> {
        (self.rail.iter())
            .map(|&ix| self.slots[ix].team.clone())
            .collect()
    }

    /// Where slot `ix` sits on the rail.
    pub(super) fn rail_position(&self, ix: usize) -> usize {
        self.rail
            .iter()
            .position(|&slot| slot == ix)
            .unwrap_or_default()
    }

    /// The live bridge of the workspace in slot `ix` (the shown one's is `self.bridge`).
    pub(super) fn workspace_bridge(&self, ix: usize) -> Option<&CoreBridge> {
        if ix == self.workspace {
            Some(&self.bridge)
        } else {
            self.slots.get(ix)?.bridge.as_ref()
        }
    }

    /// The snapshot of the workspace in slot `ix`: the shown one's, or a visited one's parked
    /// snapshot (`None` before a first visit).
    pub(super) fn workspace_fixtures(&self, ix: usize) -> Option<Arc<Fixtures>> {
        if ix == self.workspace {
            return Some(self.fixtures.clone());
        }
        let parked = self.slots.get(ix)?.parked.as_ref()?;
        Some(parked.fixtures.clone())
    }

    /// Show the workspace at rail position `position` (a tile, Cmd+1…9, the menus).
    pub(super) fn switch_workspace_at(
        &mut self,
        position: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(&ix) = self.rail.get(position) {
            self.switch_workspace(ix, window, cx);
        }
    }

    /// Show the next (or previous) workspace down the rail, wrapping (`Cmd+}` / `Cmd+{`).
    pub(super) fn step_workspace(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let len = self.rail.len();
        if len <= 1 {
            return;
        }
        let position = self.rail_position(self.workspace);
        let next = if forward {
            (position + 1) % len
        } else {
            (position + len - 1) % len
        };
        self.switch_workspace_at(next, window, cx);
    }

    /// Show the rail in its current order with the shown workspace's tile active. The rail
    /// lists the shown snapshot's `workspaces`, so a snapshot taken before the last reorder or
    /// team refresh (or a sample workspace's own list) takes the current order first.
    pub(super) fn sync_rail(&mut self, cx: &mut Context<Self>) {
        let teams = self.rail_teams();
        if self.fixtures.rail_workspaces() != teams {
            let mut fixtures = self.fixtures.with_counts(self.fixtures.counts.clone());
            fixtures.set_rail_workspaces(teams);
            let fixtures = Arc::new(fixtures);
            self.sync_all_views_fixtures(fixtures.clone(), cx);
            self.fixtures = fixtures;
        }
        let position = self.rail_position(self.workspace);
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_workspace(position, cx));
    }

    /// Show the workspace in slot `index`: park the current workspace's views (and live
    /// bridge/state) and bring back the target's (built from its live bridge or sample
    /// fixtures on the first visit). Drafts carry over through the store.
    pub(super) fn switch_workspace(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index == self.workspace || index >= self.slots.len() || !self.rail.contains(&index) {
            return;
        }
        // Stop any active inline video / PiP dock, inline audio, full-screen viewer, PDF render
        // cache, snippet/clip transcript store, pending media transcriptions, or open app modal /
        // workflow details dialog from the outgoing workspace before swapping bridges, auth
        // cookies, and fixtures. Restore any message or scheduled entry held by an open send /
        // schedule confirmation dialog before closing dialogs and saving drafts.
        self.restore_pending_send_guards(cx);
        crate::media::stop_active_inline_video(window, cx);
        crate::media::stop_audio(window, cx);
        crate::media::reset_transcriptions_for_workspace_switch(cx);
        self.close_image_viewer(window, cx);
        crate::media::clear_pdf_cache(window, cx);
        crate::files::clear_snippet_store(cx);
        window.close_dialog(cx);
        self.switcher.update(cx, |s, _| s.cancel_pending());
        self.modal_stack
            .update(cx, |stack, cx| stack.dismiss_all(window, cx));
        self.workflow_details = None;
        self.save_draft(cx);
        self.bridge
            .send(ChannelCommand::CloseConversation(self.channel.clone()));
        if let Some(pending) = self.pending_remote_jump.take()
            && pending.channel != self.channel
        {
            self.bridge
                .send(ChannelCommand::CancelHistoryJump(pending.channel));
        }
        // Swap live bridges when target workspace has its own `CoreBridge`; otherwise replace
        // `self.bridge` with an offline bridge (parking any outgoing live bridge in its slot) and
        // clear global authenticated fetchers so neither saved local state nor cookies leak into
        // an offline/sample slot.
        let incoming_bridge = self.slots[index].bridge.take();
        let incoming_is_live = incoming_bridge
            .as_ref()
            .is_some_and(|bridge| bridge.store().is_some());
        let outgoing_bridge = mem::replace(
            &mut self.bridge,
            incoming_bridge.unwrap_or_else(CoreBridge::offline),
        );
        let outgoing_is_live = outgoing_bridge.store().is_some();
        if outgoing_is_live {
            self.slots[self.workspace].bridge = Some(outgoing_bridge);
        }
        if incoming_is_live {
            self.bridge.activate_media(cx);
            crate::media::retry_failed_images(cx, true);
        } else {
            cx.set_http_client(Arc::new(crate::media::OfflineHttp));
            crate::media::disable_downloads(cx);
        }
        // The state kept while in the background (counts, presence, connection, ...) carries on.
        let mut state = mem::take(&mut self.slots[index].state);
        let incoming = match self.slots[index].parked.take() {
            Some(parked) => parked,
            None => {
                // Live: the workspace paints at once from a placeholder while its snapshot is
                // read off the UI thread, as the incoming state's pending reload.
                let local = self.bridge.all_local();
                let (fixtures, channel, archive, chosen, reload) =
                    if let Some(mut snap) = self.bridge.placeholder(&state.counts) {
                        snap.set_rail_workspaces(self.rail_teams());
                        // The conversation last open here opens at once; the snapshot confirms
                        // it when it lands, else the first conversation opens instead.
                        let restored = LAST_CONVERSATION.read(&local);
                        let chosen = restored.is_some();
                        let channel = restored.unwrap_or_default();
                        let archive = self.bridge.read_store_clone();
                        // Restore persisted drafts for this workspace on first visit.
                        if let Some(saved_drafts) = DRAFTS.read(&local) {
                            let entries: Vec<Entry> = saved_drafts
                                .into_iter()
                                .map(|d| Entry {
                                    id: None,
                                    workspace: index,
                                    channel: d.channel,
                                    thread_ts: None,
                                    label: d.label,
                                    text: d.text,
                                    at: d.at,
                                })
                                .collect();
                            self.drafts
                                .update(cx, |view, cx| view.load_drafts(entries, cx));
                        }
                        (Arc::new(snap), channel, archive, chosen, Some(Reload::Full))
                    } else {
                        let fixtures = Arc::new(fixtures::workspace(index));
                        let channel = first_conversation(&fixtures);
                        let archive = fixture_archive_for(&fixtures, &self.slots[index].team.id);
                        (fixtures, channel, archive, false, None)
                    };
                let views = build_workspace(
                    &fixtures,
                    &self.slots[index].team,
                    archive,
                    &channel,
                    window,
                    cx,
                );
                if let Some(prefs) = SECTION_PREFS.read(&local) {
                    views
                        .sidebar
                        .update(cx, |sidebar, cx| sidebar.restore_section_prefs(prefs, cx));
                }
                if self.huddle_session.is_some() {
                    views
                        .sidebar
                        .update(cx, |sidebar, cx| sidebar.set_self_in_huddle(true, cx));
                }
                if !state.active_huddles.is_empty() {
                    let active_huddles = state.active_huddles.clone();
                    views
                        .sidebar
                        .update(cx, |sidebar, cx| sidebar.set_huddles(active_huddles, cx));
                }
                let initial_outbox = self.bridge.outbox_sync();
                if !initial_outbox.is_empty() {
                    views
                        .thread
                        .update(cx, |panel, cx| panel.set_outbox(initial_outbox.clone(), cx));
                }
                let subscriptions = subscribe_workspace(&views, window, cx);
                let activity_views = ACTIVITY_VIEWS.read(&local).unwrap_or_default();
                let mut recent = RECENT_PLACES.read(&local).unwrap_or_default();
                recent.retain(|c| !c.as_str().is_empty());
                let search_history = SEARCH_HISTORY.read(&local).unwrap_or_default();
                let explicit_palette = crate::bridge::read_workspace_palette(&local);
                if let Some(palette) = explicit_palette
                    && crate::bridge::WORKSPACE_PALETTE.read(&local).is_none()
                    && let Some(write) = self
                        .bridge
                        .remember(&crate::bridge::WORKSPACE_PALETTE, &palette)
                {
                    cx.background_executor().spawn(write).detach();
                }
                state.chosen = chosen;
                state.outbox = initial_outbox;
                state.reload = reload;
                state.explicit_palette = explicit_palette;
                Parked {
                    fixtures,
                    channel,
                    views,
                    subscriptions,
                    activity_views,
                    recent,
                    search_history,
                    palette: explicit_palette,
                }
            }
        };
        // Clear the outgoing workspace's Activity split and right pane BEFORE swapping views so
        // its parked `MessageList` drops any active highlight or `open_thread` tint before being
        // stored away.
        self.clear_activity_split(cx);
        self.set_right_pane(RightPane::None, cx);
        // The rail badge of the workspace being left shows its Activity unread count.
        let left_activity_unread = self.activity.read(cx).unread_count();
        let outgoing_activity_views = self.activity.read(cx).added_views().to_vec();
        let outgoing_search_history = self.search_menu.read(cx).history().to_vec();
        if outgoing_is_live
            && self.workspace == 0
            && self.ws.explicit_palette.is_none()
            && self.slots[self.workspace].parked.is_none()
        {
            // Workspace 0 boots outside `switch_workspace`; if its active palette differs from its
            // synced/default fixture palette (seeded from saved `SETTINGS`), preserve it.
            let current = self.preferences.read(cx).settings().palette;
            if current != self.fixtures.palette.unwrap_or(Palette::Default) {
                self.ws.explicit_palette = Some(current);
            }
        }
        let outgoing_palette = self.ws.explicit_palette;
        let incoming_activity_views = incoming.activity_views;
        let incoming_search_history = incoming.search_history;
        let incoming_palette = incoming.palette;
        state.explicit_palette = incoming_palette;
        state.pending_deep_link = None;
        let outgoing = Parked {
            fixtures: mem::replace(&mut self.fixtures, incoming.fixtures),
            channel: mem::replace(&mut self.channel, incoming.channel),
            views: self.swap_views(incoming.views),
            subscriptions: mem::replace(&mut self.workspace_subscriptions, incoming.subscriptions),
            activity_views: outgoing_activity_views,
            recent: mem::replace(&mut self.recent, incoming.recent),
            search_history: outgoing_search_history,
            palette: outgoing_palette,
        };
        self.ws.later_hydration_in_flight = None;
        self.ws.pending_deep_link = None;
        let outgoing_state = mem::replace(&mut self.ws, state);
        let left = &mut self.slots[self.workspace];
        left.parked = Some(outgoing);
        left.state = outgoing_state;
        left.activity_unread = left_activity_unread;
        self.workspace = index;
        self.workspace_epoch = self.workspace_epoch.wrapping_add(1);
        self.history_generation = self.history_generation.wrapping_add(1);
        self.thread_generation = self.thread_generation.wrapping_add(1);
        self.catchup_generation = self.catchup_generation.wrapping_add(1);
        self.unreads_refresh.overtake();
        self.prefetch_channel = None;
        self.prefetch_task = gpui::Task::ready(());
        // The outgoing workspace's read in flight is dropped (its reload stays pending in its
        // parked state); the incoming one's pending reload resumes.
        self.start_reload(window, cx);
        self.open_members = None;
        self.members_hover = (false, false);
        self.channel_people = None;
        self.typing.clear();
        self.typing_expiry = gpui::Task::ready(());
        self.show_typing(cx);
        self.picker = None;
        self.remind_menu = None;
        self.profile_hover = hover_card::Lifecycle::default();
        self.link_hover = hover_card::LinkLifecycle::default();
        self.sync_connect_orgs(cx);
        self.load_join_people(cx);
        self.page = MainPage::Channel;
        // The incoming sidebar keeps the rail highlight it was parked with; its page does not
        // survive the switch, so clear a full-column highlight (Activity, Files) with the page.
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.leave_pages(cx));
        self.unreads_fetched.clear();
        self.back.clear();
        self.forward.clear();
        self.pending_dm = None;
        self.last_right_pane = None;
        self.user_menu_open = false;
        self.user_menu.update(cx, |menu, cx| menu.closed(cx));
        self.canvas_query.clear();
        self.canvas_search
            .update(cx, |state, cx| state.set_value("", window, cx));
        crate::canvas::clear_ui_store(cx);
        crate::lists::clear_ui_store(cx);
        self.app_home_kit.update(cx, |kit, cx| {
            *kit = crate::blockkit::BlockKitState::default();
            cx.notify();
        });
        self.list_query.clear();
        self.list_search
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.list_sort = None;
        let fixtures = self.fixtures.clone();
        self.emoji_picker.update(cx, |picker, cx| {
            picker.sync_workspace(fixtures.clone(), window, cx);
        });
        self.threads.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), cx)
        });
        self.catchup
            .update(cx, |view, cx| view.clear_for_workspace(cx));
        self.compose.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), window, cx)
        });
        let preserved_activity_unread = self.slots[index].activity_unread;
        let is_live = !fixtures.sample;
        self.activity.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), cx);
            if is_live {
                view.restore_unread_count(preserved_activity_unread as usize, cx);
            }
            if !incoming_activity_views.is_empty() {
                view.restore_added_views(incoming_activity_views, cx);
            }
        });
        self.unreads.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), cx)
        });
        self.huddles.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), cx)
        });
        self.status_picker.update(cx, |picker, cx| {
            picker.clear_for_workspace(fixtures.clone(), cx)
        });
        self.files_page.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), window, cx)
        });
        self.directory.update(cx, |view, cx| {
            view.clear_for_workspace(fixtures.clone(), window, cx)
        });
        self.drafts
            .update(cx, |drafts, cx| drafts.set_workspace(index, cx));
        let draft_count = self.drafts.read(cx).draft_count_for(index);
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_draft_count(draft_count, cx));
        self.later.update(cx, |later, cx| {
            later.set_workspace(index, cx);
            if fixtures.sample {
                later.seed(index, &fixtures, cx);
            }
        });
        self.fold_search_menu(window, cx);
        self.search
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.search_menu.update(cx, |menu, cx| {
            menu.clear_for_workspace(incoming_search_history, cx)
        });
        // Keep every shared view (Activity, Unreads, Huddles, Directory, Compose, Details,
        // SearchMenu, Files, Tools, Composer, HuddleDock) synced with the active workspace.
        self.sync_all_views_fixtures(fixtures, cx);
        if !self.fixtures.sample {
            self.fetch_activity(cx);
        }
        self.sync_rail(cx);
        self.sync_saved(cx);
        self.sync_later_count(cx);
        self.tab = ConversationTab::Messages;
        let channel = self.channel.clone();
        if !channel.as_str().is_empty() {
            self.bridge
                .send(ChannelCommand::OpenConversation(channel.clone()));
            self.load_history(&channel, cx);
        }
        let ws_outbox = self.ws.outbox.clone();
        let ws_offline = self.is_connection_offline();
        self.thread.update(cx, |panel, cx| {
            panel.set_outbox(ws_outbox, cx);
            panel.set_offline(ws_offline, cx);
        });
        self.load_draft(cx);
        self.sync_composer_placeholder(cx);
        // Apply per-workspace color theme palette (`F-SHELL-076`) without triggering a spurious
        // `SetUserPref("sidebar_theme")` write or clobbering the incoming workspace's `SETTINGS`.
        let incoming_explicit_palette = self.ws.explicit_palette;
        let palette = incoming_explicit_palette
            .or(self.fixtures.palette)
            .unwrap_or(Palette::Default);
        self.preferences.update(cx, |prefs, cx| {
            let mut next = prefs.settings().clone();
            if next.palette != palette {
                next.palette = palette;
                prefs.load_settings(next, window, cx);
            }
        });
        if let Some(ref mut saved) = self.saved_settings {
            saved.palette = palette;
        }
        // New thread panels / profile panes pick up Enter-to-send and the self state.
        let active_team =
            (self.bridge.team_id().cloned()).unwrap_or_else(|| self.team().id.clone());
        self.results
            .update(cx, |view, cx| view.set_workspace(active_team, cx));
        let bf_progress = self.ws.backfill_progress.clone();
        self.preferences.update(cx, |prefs, cx| {
            prefs.set_backfill_progress(bf_progress, cx);
        });
        self.refresh_storage_stats(cx);
        self.sync_search_workspace_sources(cx);
        self.apply_preferences(window, cx);
        self.ws.explicit_palette = incoming_explicit_palette;
        self.update_menus(cx);
        self.sync_window_title_in(window);
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn open_drafts(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Drafts, cx);
        self.show_drafts(cx);
    }

    pub(super) fn show_drafts(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.close_full_column_views(cx);
        self.page = MainPage::Drafts;
        self.sidebar.update(cx, |s, cx| {
            s.set_home_page(Some(crate::sidebar::HomePage::Drafts), cx)
        });
        if !self.fixtures.sample {
            self.bridge.send(MessagingCommand::LoadScheduledMessages);
            self.bridge.send(MessagingCommand::FetchCloudDrafts);
            if let Some(read) = self.bridge.recent_sent(self.fixtures.self_user.clone(), 50) {
                let workspace = self.workspace;
                let fixtures = self.fixtures.clone();
                let drafts = self.drafts.downgrade();
                cx.spawn(async move |_, cx| {
                    let stored = cx.background_executor().spawn(read).await;
                    let entries: Vec<Entry> = stored
                        .into_iter()
                        .filter_map(|row| {
                            let text = crate::messages::plain_text(&row.message.text, &*fixtures);
                            if text.trim().is_empty() {
                                return None;
                            }
                            let label = fixtures
                                .conversation(&row.channel)
                                .map(|c| fixtures.conversation_label(c))
                                .unwrap_or_else(|| row.channel.to_string());
                            let at = row.message.ts.secs().unwrap_or(0).max(0) as u64;
                            Some(Entry {
                                id: None,
                                workspace,
                                channel: row.channel,
                                thread_ts: sent_entry_thread_ts(&row.message),
                                label,
                                text,
                                at,
                            })
                        })
                        .collect();
                    let _ = drafts.update(cx, |view, cx| {
                        view.set_stored_sent(workspace, entries, cx);
                    });
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// Close every full-column view (a conversation or another view is taking the column).
    pub(super) fn close_full_column_views(&mut self, cx: &mut Context<Self>) {
        self.clear_activity_split(cx);
        self.page = MainPage::Channel;
        // The Activity and Files pages are sidebar destinations, so leaving the full-column
        // views returns the rail to Home.
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.leave_pages(cx);
            sidebar.set_home_page(None, cx);
        });
    }

    /// The Threads view: fixture cards in sample mode, or Slack's own list
    /// (`subscriptions.thread.getView`) in live mode — keeping any already-fetched remote cards
    /// on screen while refreshing silently so there is never a flash of stale/empty content.
    pub(super) fn open_threads(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Threads, cx);
        self.show_threads(cx);
    }

    pub(super) fn show_threads(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        let fixtures = self.fixtures.clone();
        if self.fixtures.sample {
            let cards = local_cards(&self.fixtures);
            self.threads.update(cx, |view, cx| {
                view.set_fixtures(fixtures, cx);
                view.show_local(cards, cx);
            });
        } else {
            self.threads
                .update(cx, |view, cx| view.begin_remote_load(fixtures, cx));
            self.bridge.send(MessagingCommand::FetchThreads);
        }
        self.close_full_column_views(cx);
        self.page = MainPage::Threads;
        self.sidebar.update(cx, |s, cx| {
            s.set_home_page(Some(crate::sidebar::HomePage::Threads), cx)
        });
        cx.notify();
    }

    /// Offline / error fallback for Threads: derive cards from the local SQLite store only when
    /// `subscriptions.thread.getView` fails.
    pub(super) fn load_threads_store_fallback(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.bridge.read_store_clone() else {
            return;
        };
        let team = self.team().id.clone();
        let me = self.fixtures.self_user.clone();
        let epoch = self.workspace_epoch;
        cx.spawn(async move |this, cx| {
            let cards = cx
                .background_executor()
                .spawn(async move {
                    let Ok(store) = store.lock() else {
                        return Vec::new();
                    };
                    store_cards(&store, &team, &me)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.workspace_epoch != epoch {
                    return;
                }
                app.threads
                    .update(cx, |view, cx| view.show_store(cards, cx));
            });
        })
        .detach();
    }

    /// Open the Local Catch-Up / Daily Briefing view (`Cmd+Shift+B` / sidebar / Go menu).
    pub(super) fn open_catchup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::CatchUp, cx);
        self.show_catchup(window, cx);
    }

    pub(super) fn show_catchup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.close_full_column_views(cx);
        self.page = MainPage::CatchUp;
        self.sidebar.update(cx, |s, cx| {
            s.set_home_page(Some(crate::sidebar::HomePage::CatchUp), cx)
        });
        self.focus.focus(window, cx);
        self.refresh_catchup(cx);
        self.sync_window_title_in(window);
        cx.notify();
    }

    /// Build the list of workspace store targets for Catch-Up (`This workspace` or `All workspaces`).
    fn catchup_workspace_targets(
        &self,
        all_workspaces: bool,
    ) -> (Vec<slackless_core::catchup::WorkspaceCatchUpTarget>, bool) {
        use slackless_core::catchup::WorkspaceCatchUpTarget;

        let mut targets = Vec::new();
        let total_workspaces = self.rail.len();
        let indices: Vec<usize> = if all_workspaces {
            self.rail.clone()
        } else {
            vec![self.workspace]
        };

        if !self.fixtures.sample {
            for idx in indices {
                if let Some(bridge) = self.workspace_bridge(idx)
                    && let (Some(store), Some(tid)) =
                        (bridge.read_store_clone(), bridge.team_id().cloned())
                {
                    let name =
                        Some(self.slots[idx].team.name.clone()).filter(|n| !n.trim().is_empty());
                    targets.push(WorkspaceCatchUpTarget {
                        workspace: tid,
                        workspace_name: name,
                        self_user: bridge.self_user_id().cloned(),
                        store,
                    });
                }
            }
        } else {
            for idx in indices {
                let team = &self.slots[idx].team;
                let fx = self
                    .workspace_fixtures(idx)
                    .unwrap_or_else(|| Arc::new(fixtures::workspace(idx)));
                if let Some(store) = fixture_archive_for(&fx, &team.id) {
                    targets.push(WorkspaceCatchUpTarget {
                        workspace: team.id.clone(),
                        workspace_name: Some(team.name.clone()),
                        self_user: Some(fx.self_user.clone()),
                        store,
                    });
                }
            }
        }
        (targets, total_workspaces > 1)
    }

    /// Recompute the Local Catch-Up briefing off the UI thread against SQLite read-only stores.
    pub(super) fn refresh_catchup(&mut self, cx: &mut Context<Self>) {
        let multi_available = self.rail.len() > 1;
        self.catchup.update(cx, |view, cx| {
            let _ = view.set_multi_workspace_available(multi_available, cx);
            view.set_loading(true, cx);
        });
        let window = self.catchup.read(cx).window();
        let all_workspaces = self.catchup.read(cx).all_workspaces();
        let (targets, _) = self.catchup_workspace_targets(all_workspaces);
        self.catchup_generation = self.catchup_generation.wrapping_add(1);
        let generation = self.catchup_generation;
        let now_secs = slackless_core::types::time::now_epoch_secs();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    slackless_core::catchup::build_catchup_across_stores(
                        &targets,
                        window,
                        now_secs,
                        slackless_core::catchup::DEFAULT_CATCHUP_LIMIT,
                    )
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.catchup_generation != generation {
                    return;
                }
                match result {
                    Ok(briefing) => {
                        app.catchup
                            .update(cx, |view, cx| view.set_briefing(briefing, cx));
                    }
                    Err(err) => {
                        app.catchup
                            .update(cx, |view, cx| view.set_error(err.to_string(), cx));
                    }
                }
            });
        })
        .detach();
    }

    /// Persist the current timestamp as the Catch-Up visit watermark for the scoped workspace(s)
    /// and refresh the briefing once the SQLite write(s) complete.
    pub(super) fn mark_catchup_visited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let all_workspaces = self.catchup.read(cx).all_workspaces();
        let now_secs = slackless_core::types::time::now_epoch_secs();
        let mut writes = Vec::new();
        if !self.fixtures.sample {
            if let Some(write) = self.bridge.record_catchup_visit(now_secs) {
                writes.push(write);
            }
            if all_workspaces {
                for bg in self.slots.iter().filter_map(|slot| slot.bridge.as_ref()) {
                    if let Some(write) = bg.record_catchup_visit(now_secs) {
                        writes.push(write);
                    }
                }
            }
        }
        notify(
            "Marked caught up",
            "Updated Catch-Up visit timestamp.",
            window,
            cx,
        );
        if writes.is_empty() {
            self.refresh_catchup(cx);
            return;
        }
        let epoch = self.workspace_epoch;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .spawn(async move {
                    for write in writes {
                        write.await;
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.workspace_epoch == epoch {
                    app.refresh_catchup(cx);
                }
            });
        })
        .detach();
    }

    /// Jump from Catch-Up into a channel (switching workspaces if needed) and optionally reveal `ts`.
    pub(super) fn open_catchup_channel(
        &mut self,
        workspace: &slackless_core::types::TeamId,
        channel: ChannelId,
        ts: Option<Ts>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.workspace_index_for(workspace) else {
            notify(
                "Workspace unavailable",
                format!("Workspace {} is not signed in.", workspace.as_str()),
                window,
                cx,
            );
            return;
        };
        if idx != self.workspace {
            self.switch_workspace(idx, window, cx);
        }
        self.select(channel, cx);
        if let Some(ts) = ts {
            self.messages.update(cx, |list, cx| list.reveal(&ts, cx));
        }
    }

    /// Jump from Catch-Up into a thread (switching workspaces if needed) and opening the thread panel.
    pub(super) fn open_catchup_thread(
        &mut self,
        workspace: &slackless_core::types::TeamId,
        channel: ChannelId,
        thread_ts: Ts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.workspace_index_for(workspace) else {
            notify(
                "Workspace unavailable",
                format!("Workspace {} is not signed in.", workspace.as_str()),
                window,
                cx,
            );
            return;
        };
        if idx != self.workspace {
            self.switch_workspace(idx, window, cx);
        }
        self.select(channel.clone(), cx);
        self.open_thread(channel, thread_ts, cx);
    }

    /// Jump from Catch-Up into a huddle transcript modal (switching workspaces if needed).
    pub(super) fn open_catchup_huddle(
        &mut self,
        workspace: &slackless_core::types::TeamId,
        call_id: String,
        channel: Option<ChannelId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.workspace_index_for(workspace) else {
            notify(
                "Workspace unavailable",
                format!("Workspace {} is not signed in.", workspace.as_str()),
                window,
                cx,
            );
            return;
        };
        if idx != self.workspace {
            self.switch_workspace(idx, window, cx);
        }
        let target_channel = channel.unwrap_or_else(|| self.channel.clone());
        self.open_huddle_transcript(call_id, target_channel, None, None, window, cx);
    }

    /// The All Unreads view (Slack's `p-unreads_view`, Cmd+Shift+A): the sidebar's unread
    /// order as one card per conversation - its rows from the bundled workspace at once
    /// and, in live mode, from the local store off the UI thread.
    pub(super) fn open_unreads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Unreads, cx);
        self.show_unreads(window, cx);
    }

    pub(super) fn show_unreads(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.close_full_column_views(cx);
        self.page = MainPage::Unreads;
        self.sidebar.update(cx, |s, cx| {
            s.set_home_page(Some(crate::sidebar::HomePage::Unreads), cx)
        });
        self.focus.focus(window, cx);
        self.refresh_unreads(cx);
        cx.notify();
    }

    /// Re-derive the open Unreads view's cards: the view opened, the workspace reloaded, a
    /// message landed, or everything was marked read. Live mode reads the store off the UI
    /// thread one read at a time ([`LiveRefresh`]): a burst of refreshes costs the read in
    /// flight plus one more, and a read a newer refresh overtook never lands.
    pub(super) fn refresh_unreads(&mut self, cx: &mut Context<Self>) {
        let Some(store) = self.bridge.read_store_clone() else {
            let order = self.sidebar.read(cx).unread_ids();
            let groups = local_groups(&self.fixtures, &order);
            self.unreads_refresh.overtake();
            let fixtures = self.fixtures.clone();
            self.unreads
                .update(cx, |view, cx| view.show_local(fixtures, groups, cx));
            return;
        };
        let team = self.team().id.clone();
        let Some(generation) = self.unreads_refresh.request(&team) else {
            return;
        };
        let order = self.sidebar.read(cx).unread_ids();
        let targets = store_targets(&self.fixtures, &local_groups(&self.fixtures, &order));
        // Keep already-loaded store groups on screen while refreshing off-thread (never flash
        // empty `local_groups` placeholders).
        let fixtures = self.fixtures.clone();
        let self_user = self.fixtures.self_user.clone();
        let epoch = self.workspace_epoch;
        self.unreads
            .update(cx, |view, cx| view.begin_live_refresh(fixtures, cx));
        cx.spawn(async move |this, cx| {
            let groups = cx
                .background_executor()
                .spawn(async move {
                    let Ok(store) = store.lock() else {
                        return Vec::new();
                    };
                    crate::unreads::store_groups_for_user(&store, &team, &targets, Some(&self_user))
                })
                .await;
            this.update(cx, |app, cx| {
                let Some(again) = app.unreads_refresh.land(generation) else {
                    return;
                };
                if app.workspace_epoch != epoch {
                    return;
                }
                // The view closed while the store was read: its next opening reads again.
                if app.page != MainPage::Unreads {
                    return;
                }
                // Only conversations Slack still counts unread take part: a mark may have
                // raced the store read.
                let keep = app.sidebar.read(cx).unread_ids();
                for group in &groups {
                    if group.messages.is_empty()
                        && keep.contains(&group.channel)
                        && app.unreads_fetched.insert(group.channel.clone())
                    {
                        app.bridge
                            .send(ChannelCommand::FetchLatestHistory(group.channel.clone()));
                    }
                }
                app.unreads
                    .update(cx, |view, cx| view.show_store(groups, &keep, cx));
                if again {
                    app.refresh_unreads(cx);
                }
            })
        })
        .detach();
    }

    /// The directory: the workspace's people and channels.
    pub(super) fn open_directory(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Directories, cx);
        self.show_directory(cx);
    }

    pub(super) fn show_directory(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        let fixtures = self.fixtures.clone();
        self.directory
            .update(cx, |view, cx| view.set_fixtures(fixtures, cx));
        self.close_full_column_views(cx);
        self.page = MainPage::Directory;
        self.sidebar.update(cx, |s, cx| {
            s.set_home_page(Some(crate::sidebar::HomePage::Directories), cx)
        });
        cx.notify();
    }

    /// The "New message" view, focused on its To field.
    /// Slack's "New message" view, empty or with `draft` (Forward drafts the permalink).
    pub(super) fn open_compose(
        &mut self,
        draft: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_draft(cx);
        self.record_nav(&NavPlace::Compose, cx);
        let fixtures = self.fixtures.clone();
        self.compose
            .update(cx, |view, cx| view.set_fixtures(fixtures, cx));
        self.compose
            .update(cx, |view, cx| view.open(draft, window, cx));
        self.close_full_column_views(cx);
        self.page = MainPage::Compose;
        self.sync_window_title_in(window);
        cx.notify();
    }

    /// The gear menu's "Create a channel section": Slack-side in live mode (the section
    /// arrives with the next sidebar reload), local in the bundled sample workspace.
    pub(super) fn create_section(&mut self, name: String, cx: &mut Context<Self>) {
        if self.fixtures.sample {
            self.sidebar
                .update(cx, |sidebar, cx| sidebar.add_section(name, cx));
        } else {
            self.bridge.send(ChannelCommand::CreateSection { name });
        }
    }

    pub(super) fn show_nav(&mut self, item: NavItem, window: &mut Window, cx: &mut Context<Self>) {
        match item {
            NavItem::Activity => self.open_activity(window, cx),
            NavItem::Files => self.open_files(cx),
            NavItem::Todos => self.open_later(cx),
            NavItem::Agents => self.open_tools(cx),
            _ => {
                self.close_full_column_views(cx);
                self.sidebar
                    .update(cx, |sidebar, cx| sidebar.show_nav(item, cx));
                cx.notify();
            }
        }
    }

    /// Native `Agents & tools` view (Apps, Slash commands, Slack Connect).
    pub(super) fn open_tools(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Tools, cx);
        self.show_tools(cx);
    }

    pub(super) fn show_tools(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        let fixtures = self.fixtures.clone();
        self.tools_page
            .update(cx, |page, cx| page.set_fixtures(fixtures, cx));
        self.close_full_column_views(cx);
        self.page = MainPage::Tools;
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.show_nav(NavItem::Agents, cx));
        cx.notify();
    }

    /// Open Slack workspace administration in the default browser.
    pub(super) fn open_admin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let domain = Some(self.team().domain.as_str()).filter(|d| !d.is_empty());
        if let Some(domain) = domain {
            cx.open_url(&format!("https://{domain}.slack.com/admin"));
        } else {
            notify(
                "Workspace Admin",
                "Sign in to a workspace to open Slack Admin settings.",
                window,
                cx,
            );
        }
    }

    /// The Activity page (the rail's Activity destination): a full-width page right of the
    /// rail - the sidebar hides its list column while it is active. Slack's own feed
    /// (`activity.feed`) lands with the next [`Event::ActivityView`]; the fixture workspace
    /// serves its derived rows.
    pub(super) fn open_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Activity, cx);
        self.show_activity(window, cx);
    }

    pub(super) fn show_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_draft(cx);
        if self.activity_split.is_open() {
            self.close_activity_split(cx);
        }
        self.close_full_column_views(cx);
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.show_nav(NavItem::Activity, cx));
        self.page = MainPage::Activity;
        let fixtures = self.fixtures.clone();
        self.activity.update(cx, |view, cx| {
            view.close_all_popovers(cx);
            view.set_fixtures(fixtures, cx);
        });
        self.activity.read(cx).focus_handle(cx).focus(window, cx);
        self.fetch_activity(cx);
        cx.notify();
    }

    /// Whether the Activity page is currently displaying a channel split panel beside the feed.
    pub(super) fn activity_split_channel_open(&self) -> bool {
        self.page == MainPage::Activity && self.activity_split.is_channel()
    }

    /// Whether the Activity page is currently displaying a thread-only split panel beside the feed.
    pub(super) fn activity_split_thread_open(&self) -> bool {
        self.page == MainPage::Activity && self.activity_split.is_thread()
    }

    /// Whether `self.thread` is currently visible anywhere (right-hand flexpane or Activity
    /// thread-only split).
    pub(super) fn thread_visible(&self) -> bool {
        self.right_pane.is_thread() || self.activity_split_thread_open()
    }

    /// Clear the Activity split state and its persistent target-message highlight when leaving the
    /// Activity page (navigating to a channel, another page, or another workspace).
    pub(super) fn clear_activity_split(&mut self, cx: &mut Context<Self>) {
        if self.activity_split.is_open() {
            self.activity_split = ActivitySplit::Closed;
            self.activity
                .update(cx, |feed, cx| feed.clear_selection(cx));
            self.messages
                .update(cx, |list, cx| list.clear_highlight(cx));
            self.thread.update(cx, |panel, cx| {
                panel.set_show_channel_context(false, cx);
                panel.clear_highlight(cx);
            });
        }
    }

    /// Close the Activity split panel while staying on the Activity page, returning to the
    /// full-width feed and dismissing any right-hand thread pane opened with it.
    pub(super) fn close_activity_split(&mut self, cx: &mut Context<Self>) {
        if !self.activity_split.is_open() {
            return;
        }
        self.save_draft(cx);
        self.clear_activity_split(cx);
        if self.right_pane.is_thread() {
            self.set_right_pane(RightPane::None, cx);
        }
        cx.notify();
    }

    /// Close the Activity split panel and hand keyboard focus back to the Activity feed.
    pub(super) fn close_activity_split_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.activity_split.is_open() {
            return;
        }
        self.close_activity_split(cx);
        self.activity.read(cx).focus_handle(cx).focus(window, cx);
    }

    /// Open an Activity feed row: while on the Activity page, thread rows open a 2-column
    /// feed | thread-only split and non-thread rows open a 2-column feed | conversation split
    /// (keeping `MainPage::Activity` and `NavItem::Activity`), persistently highlighting the
    /// target message. Outside Activity, navigate directly to the channel.
    pub(super) fn open_activity_row(
        &mut self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        ts: Ts,
        cx: &mut Context<Self>,
    ) {
        if channel.as_str().is_empty() {
            return;
        }
        let non_empty_thread = thread_ts.filter(|t| !t.as_str().is_empty());
        if self.page != MainPage::Activity {
            self.select(channel.clone(), cx);
            if let Some(thread_ts) = non_empty_thread {
                self.messages
                    .update(cx, |list, cx| list.reveal(&thread_ts, cx));
                self.open_thread(channel, thread_ts, cx);
                if !ts.as_str().is_empty() {
                    self.thread.update(cx, |panel, cx| panel.reveal(ts, cx));
                }
            } else if !ts.as_str().is_empty() {
                self.messages.update(cx, |list, cx| list.reveal(&ts, cx));
            }
            return;
        }

        self.ws.chosen = true;
        self.close_hover_card(cx);
        if let Some(thread_ts) = non_empty_thread {
            if self.activity_split.is_channel() {
                self.save_draft(cx);
            }
            self.activity_split = ActivitySplit::Thread;
            if self.right_pane.is_thread() {
                self.set_right_pane(RightPane::None, cx);
            } else if matches!(self.right_pane, RightPane::Profile { over_thread: true }) {
                self.right_pane = RightPane::Profile { over_thread: false };
            }
            if self.last_right_pane == Some(RightPane::Thread) {
                self.last_right_pane = None;
            }
            self.messages
                .update(cx, |list, cx| list.clear_highlight(cx));
            self.load_thread_panel(channel, thread_ts, cx);
            self.thread.update(cx, |panel, cx| {
                panel.set_show_channel_context(true, cx);
                if !ts.as_str().is_empty() {
                    panel.reveal_persistent(ts, cx);
                } else {
                    panel.clear_highlight(cx);
                }
            });
        } else {
            let was_covered = !self.transcript_visible(cx);
            self.activity_split = ActivitySplit::Channel;
            if self.right_pane.is_thread() {
                self.set_right_pane(RightPane::None, cx);
            }
            self.thread.update(cx, |panel, cx| {
                panel.set_show_channel_context(false, cx);
                panel.clear_highlight(cx);
            });
            if channel == self.channel {
                self.tab = ConversationTab::Messages;
                if was_covered {
                    self.maybe_mark_open_read(cx);
                }
            } else {
                self.show_conversation(channel, cx);
            }
            if !ts.as_str().is_empty() {
                self.messages
                    .update(cx, |list, cx| list.reveal_persistent(&ts, cx));
            } else {
                self.messages
                    .update(cx, |list, cx| list.clear_highlight(cx));
            }
        }
        cx.notify();
    }

    /// Ask the core for page one of the Activity feed (live mode; fixture mode keeps its derived rows).
    pub(super) fn fetch_activity(&mut self, cx: &mut Context<Self>) {
        if self.bridge.store().is_some() {
            let filter = self.activity.read(cx).feed_filter();
            self.activity.update(cx, |view, cx| view.start_loading(cx));
            self.bridge.send(MessagingCommand::FetchActivity {
                with_bodies: true,
                cursor: None,
                filter,
            });
        }
    }

    /// Ask the core for the next older page of the Activity feed (`cursor` from the prior page).
    pub(super) fn fetch_activity_more(&self, cursor: String, cx: &Context<Self>) {
        if self.bridge.store().is_some() {
            let filter = self.activity.read(cx).feed_filter();
            self.bridge.send(MessagingCommand::FetchActivity {
                with_bodies: true,
                cursor: Some(cursor),
                filter,
            });
        }
    }

    /// The Files view (the rail's Files destination): the sidebar shows its Files list
    /// column and the page takes the main area. Live mode refetches the shown page's rows
    /// (`files.list`, answered by [`Event::FilesLoaded`]); the sample workspace derives them
    /// from its messages.
    pub(super) fn open_files(&mut self, cx: &mut Context<Self>) {
        self.record_nav(&NavPlace::Files, cx);
        self.show_files(cx);
    }

    pub(super) fn show_files(&mut self, cx: &mut Context<Self>) {
        self.save_draft(cx);
        self.close_full_column_views(cx);
        self.page = MainPage::Files;
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.show_nav(NavItem::Files, cx));
        let fixtures = self.fixtures.clone();
        self.files_page
            .update(cx, |page, cx| page.open(fixtures, cx));
        cx.notify();
    }
}

/// Extract the parent thread timestamp when hydrating a Sent tab entry from SQLite.
/// Thread replies carry `thread_ts != ts`; top-level messages and thread roots (`thread_ts == ts`)
/// return `None`.
fn sent_entry_thread_ts(message: &Message) -> Option<Ts> {
    message
        .thread_ts
        .clone()
        .filter(|t| !t.as_str().is_empty() && *t != message.ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::gpui::test]
    fn switch_workspace_clears_huddles_status_recent_and_canvas_list_search_fields(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use std::cell::RefCell;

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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let ch = app.channel.clone();
                let me = app.fixtures.self_user.clone();
                app.canvas_query = "roadmap".into();
                app.canvas_search
                    .update(cx, |s, cx| s.set_value("roadmap", window, cx));
                app.list_query = "urgent".into();
                app.list_search
                    .update(cx, |s, cx| s.set_value("urgent", window, cx));
                app.huddles.update(cx, |view, cx| {
                    view.set_huddles(
                        vec![crate::huddles::RecentHuddle {
                            channel: ch,
                            ts: Ts::from("1700000100.000100"),
                            participants: vec![me],
                            live: true,
                            duration_secs: None,
                            reply_count: 0,
                            transcript_call_id: None,
                            transcript_lines: 0,
                        }],
                        cx,
                    );
                });
                app.status_picker.update(cx, |picker, _| {
                    picker.seed_recent_for_test("coffee", "Break")
                });

                assert_eq!(app.canvas_search.read(cx).value().as_str(), "roadmap");
                assert_eq!(app.list_search.read(cx).value().as_str(), "urgent");
                assert_eq!(app.huddles.read(cx).test_state(), (1, false));
                assert_eq!(app.status_picker.read(cx).recent_count(), 1);

                app.switch_workspace(1, window, cx);

                assert!(app.canvas_query.is_empty());
                assert_eq!(
                    app.canvas_search.read(cx).value().as_str(),
                    "",
                    "workspace switch must clear canvas_search textarea"
                );
                assert!(app.list_query.is_empty());
                assert_eq!(
                    app.list_search.read(cx).value().as_str(),
                    "",
                    "workspace switch must clear list_search textarea"
                );
                assert_eq!(
                    app.huddles.read(cx).test_state(),
                    (0, false),
                    "workspace switch must clear HuddlesView rows and loading state"
                );
                assert_eq!(
                    app.status_picker.read(cx).recent_count(),
                    0,
                    "workspace switch must clear StatusPicker recent statuses"
                );
            });
        });
    }

    #[test]
    fn sent_entry_thread_ts_preserves_thread_replies_only() {
        let top_level = Message {
            ts: Ts::from("1700000100.000100"),
            thread_ts: None,
            ..Default::default()
        };
        assert_eq!(sent_entry_thread_ts(&top_level), None);

        let root = Message {
            ts: Ts::from("1700000100.000100"),
            thread_ts: Some(Ts::from("1700000100.000100")),
            ..Default::default()
        };
        assert_eq!(sent_entry_thread_ts(&root), None);

        let empty = Message {
            ts: Ts::from("1700000100.000100"),
            thread_ts: Some(Ts::from("")),
            ..Default::default()
        };
        assert_eq!(sent_entry_thread_ts(&empty), None);

        let reply = Message {
            ts: Ts::from("1700000200.000200"),
            thread_ts: Some(Ts::from("1700000100.000100")),
            ..Default::default()
        };
        assert_eq!(
            sent_entry_thread_ts(&reply),
            Some(Ts::from("1700000100.000100"))
        );
    }

    #[::gpui::test]
    fn run_message_search_trims_query_and_switch_workspace_resets_user_menu(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use std::cell::RefCell;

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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.run_message_search("  release notes \n ".into(), cx);
                assert_eq!(app.page, MainPage::Search);
                assert_eq!(
                    app.search_menu.read(cx).history(),
                    &["release notes".to_owned()],
                    "run_message_search must trim query before recording search history"
                );
                assert!(
                    app.window_title.starts_with("Search Results"),
                    "run_message_search must sync window title, got {:?}",
                    app.window_title
                );

                // Blank-only query must not pollute search history.
                app.run_message_search("   ".into(), cx);
                assert_eq!(
                    app.search_menu.read(cx).history(),
                    &["release notes".to_owned()]
                );

                // Workspace switch must close UserMenu cleanly and reset hover/submenu state.
                app.user_menu_open = true;
                app.switch_workspace(1, window, cx);
                assert!(
                    !app.user_menu_open,
                    "workspace switch must close the user menu"
                );
            });
        });
    }

    fn make_live_workspace_store(
        team: &str,
        name: &str,
        channels: &[(&str, &str)],
        store: &mut slackless_core::store::Store,
    ) -> slackless_core::auth::Session {
        use slackless_core::types::{TeamId, User};
        let team_id = TeamId::from(team);
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: name.to_owned(),
                    domain: team.to_lowercase(),
                    ..Default::default()
                },
            )
            .expect("upsert team");
        for (id, cname) in channels {
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: ChannelId::from(*id),
                        name: Some((*cname).to_owned()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert conversation");
        }
        store
            .upsert_users(
                &team_id,
                &[
                    User {
                        id: UserId::from("U0ME"),
                        name: "me".into(),
                        real_name: Some("Me".into()),
                        ..Default::default()
                    },
                    User {
                        id: UserId::from("U0PEER"),
                        name: "peer".into(),
                        real_name: Some("Peer".into()),
                        ..Default::default()
                    },
                ],
            )
            .expect("upsert users");
        slackless_core::auth::Session {
            team_id,
            user_id: UserId::from("U0ME"),
            workspace_url: format!("https://{}.slack.com", team.to_lowercase()),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        }
    }

    #[::gpui::test]
    fn switch_workspace_isolates_search_recent_catchup_compose_prefetch_focus_and_later(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use slackless_core::catchup::{
            CatchUpBriefing, CatchUpMention, CatchUpWindow, CatchUpWorkspaceSummary, MentionKind,
        };
        use slackless_core::store::{SearchFilters, Store};
        use slackless_core::types::TeamId;
        use std::cell::RefCell;
        use std::sync::Mutex;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut store_a = Store::open_in_memory().expect("store A");
        let session_a = make_live_workspace_store(
            "T0ALPHA",
            "Alpha",
            &[("C0A1", "a-one"), ("C0A2", "a-two")],
            &mut store_a,
        );
        let shared_a: SharedStore = Arc::new(Mutex::new(store_a));

        let mut store_b = Store::open_in_memory().expect("store B");
        let session_b = make_live_workspace_store(
            "T0BETA",
            "Beta",
            &[("C0B1", "b-one"), ("C0B2", "b-two"), ("C0B3", "b-three")],
            &mut store_b,
        );
        store_b
            .set_local(
                &TeamId::from("T0BETA"),
                SEARCH_HISTORY.name(),
                r#"["beta-saved-query"]"#,
            )
            .expect("seed B search history");
        store_b
            .set_local(
                &TeamId::from("T0BETA"),
                RECENT_PLACES.name(),
                r#"["C0B2","C0B3"]"#,
            )
            .expect("seed B recent places");
        store_b
            .set_local(
                &TeamId::from("T0BETA"),
                crate::later::LATER_TODOS_LOCAL_KEY,
                r#"{"personal":[{"ts":"1700000100.000001","text":"Beta personal todo","state":0}],"todo_keys":[]}"#,
            )
            .expect("seed B later todos");
        let shared_b: SharedStore = Arc::new(Mutex::new(store_b));

        let (bridge_a, _handle_a) =
            cx.update(|cx| CoreBridge::test_harness(session_a, shared_a.clone(), cx));
        let (bridge_b, _handle_b) =
            cx.update(|cx| CoreBridge::test_harness(session_b, shared_b.clone(), cx));
        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("ws A snapshot");
        fx_a.set_rail_workspaces(vec![
            bridge_a.team_summary().expect("team A"),
            bridge_b.team_summary().expect("team B"),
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

        // Populate Workspace A with private search history, filters, search text, recent places,
        // CatchUp briefing, NewMessageView draft + picked recipient, prefetch, and non-root focus.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.select(ChannelId::from("C0A2"), cx);
                app.run_message_search("alpha-confidential".into(), cx);
                app.search
                    .update(cx, |s, cx| s.set_value("alpha-typing", window, cx));
                app.search_menu.update(cx, |menu, cx| {
                    menu.set_filters_for_test(
                        crate::search_menu::Filters {
                            in_channel: true,
                            from_me: true,
                            includes_me: false,
                            has_link: true,
                            threads_only: false,
                        },
                        cx,
                    );
                });
                let briefing = CatchUpBriefing {
                    generated_at_secs: 1_750_000_000,
                    window: CatchUpWindow::Last24h,
                    cutoff_secs: 1_749_913_600,
                    workspaces: vec![CatchUpWorkspaceSummary {
                        team_id: TeamId::from("T0ALPHA"),
                        name: Some("Alpha".into()),
                        cutoff_secs: 1_749_913_600,
                    }],
                    mentions: vec![CatchUpMention {
                        workspace: TeamId::from("T0ALPHA"),
                        workspace_name: Some("Alpha".into()),
                        channel: ChannelId::from("C0A1"),
                        channel_label: "#a-one".into(),
                        ts: Ts::from("1749999000.000100"),
                        thread_ts: None,
                        author_id: Some(UserId::from("U0PEER")),
                        author_name: "Peer".into(),
                        excerpt: "Alpha secret mention".into(),
                        created_at: 1_749_999_000,
                        kind: MentionKind::DirectMention,
                    }],
                    unread_channels: Vec::new(),
                    active_threads: Vec::new(),
                    transcripts: Vec::new(),
                };
                app.catchup
                    .update(cx, |view, cx| view.set_briefing(briefing, cx));
                app.compose.update(cx, |view, cx| {
                    view.open("Alpha secret draft", window, cx);
                    view.picked.push(crate::compose_targets::Picked {
                        recipient: crate::compose_targets::Recipient::Conversation(
                            ChannelId::from("C0A1"),
                        ),
                        label: "#a-one".into(),
                    });
                });
                app.prefetch_channel = Some(ChannelId::from("C0A1"));
                // Focus a parked-away search field so root `app.focus` is NOT focused before switch.
                app.search.read(cx).focus_handle(cx).focus(window, cx);
                assert!(!app.focus.is_focused(window));

                app.switch_workspace(1, window, cx);

                assert_eq!(
                    app.search_menu.read(cx).history(),
                    &["beta-saved-query".to_owned()],
                    "Workspace B must load its own SEARCH_HISTORY and never inherit Workspace A's"
                );
                assert_eq!(
                    app.search_menu
                        .read(cx)
                        .search_filters(&ChannelId::from("C0B1"), &UserId::from("U0ME")),
                    SearchFilters::default(),
                    "workspace switch must clear active SearchMenu filter chips"
                );
                assert_eq!(
                    app.search.read(cx).value().as_str(),
                    "",
                    "workspace switch must clear title-bar search input text"
                );
                assert_eq!(
                    app.recent,
                    vec![ChannelId::from("C0B2"), ChannelId::from("C0B3")],
                    "workspace switch must restore Workspace B's persisted RECENT_PLACES"
                );
                assert!(
                    app.catchup.read(cx).briefing().is_empty(),
                    "workspace switch must clear Workspace A's CatchUpView briefing"
                );
                assert!(
                    app.compose.read(cx).picked.is_empty(),
                    "workspace switch must clear NewMessageView picked recipients"
                );
                assert_eq!(
                    app.compose.read(cx).composer.read(cx).text(),
                    "",
                    "workspace switch must clear NewMessageView draft text"
                );
                assert_eq!(
                    app.prefetch_channel, None,
                    "workspace switch must clear pending prefetch_channel"
                );
                assert!(
                    app.focus.is_focused(window),
                    "workspace switch must move focus to root self.focus"
                );
            });
        });

        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();

        // Async Later hydration must have loaded Workspace B's persisted personal to-do.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert!(
                    app.later.read(cx).todos_hydrated(1),
                    "async hydrate_later_todos must complete on run_until_parked"
                );
                assert!(
                    app.later
                        .read(cx)
                        .items_for_popout()
                        .iter()
                        .any(|item| item.is_personal_todo() && item.text == "Beta personal todo"),
                    "Workspace B's persisted personal to-do must be imported into LaterView"
                );

                // Switching back to Workspace A restores Workspace A's parked search history and
                // recent places without clobbering Workspace B's.
                app.switch_workspace(0, window, cx);
                assert_eq!(
                    app.search_menu.read(cx).history(),
                    &["alpha-confidential".to_owned()]
                );
                assert_eq!(app.recent, vec![ChannelId::from("C0A1")]);

                // Switching back to Workspace B restores Workspace B's cached state from `Parked`.
                app.switch_workspace(1, window, cx);
                assert_eq!(
                    app.search_menu.read(cx).history(),
                    &["beta-saved-query".to_owned()]
                );
                assert_eq!(
                    app.recent,
                    vec![ChannelId::from("C0B2"), ChannelId::from("C0B3")]
                );
            });
        });
    }

    #[::gpui::test]
    fn open_home_records_back_history_search_compose_preserve_back_and_leave_updates_channel(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use std::cell::RefCell;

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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let initial = app.channel.clone();
                let eng = app
                    .fixtures
                    .channels
                    .iter()
                    .find(|c| c.id != initial)
                    .expect("second channel")
                    .id
                    .clone();
                let third = app
                    .fixtures
                    .channels
                    .iter()
                    .find(|c| c.id != initial && c.id != eng)
                    .expect("third channel")
                    .id
                    .clone();

                // 1. `open_home` records Back history and updates window title.
                app.open_threads(cx);
                app.sync_window_title_in(window);
                assert!(app.window_title.starts_with("Threads"));
                app.open_home(cx);
                assert_eq!(app.page, MainPage::Channel);
                assert_eq!(app.back.last(), Some(&NavPlace::Threads));
                assert!(
                    !app.window_title.starts_with("Threads"),
                    "open_home must refresh window_title off Threads, got {:?}",
                    app.window_title
                );
                app.go_back(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Threads);

                // 2. `Threads -> Search -> Channel B` keeps `Threads` and `Search` intact in Back.
                app.back.clear();
                app.forward.clear();
                app.navigate(initial.clone(), cx);
                app.open_threads(cx);
                app.run_message_search("deploy".into(), cx);
                app.select(eng.clone(), cx);
                assert_eq!(
                    app.back,
                    vec![
                        NavPlace::Channel(initial.clone()),
                        NavPlace::Threads,
                        NavPlace::Search,
                    ],
                    "Search must not overwrite Back history with Channel(self.channel)"
                );
                app.go_back(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Search);
                assert_eq!(app.page, MainPage::Search);
                app.go_back(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Threads);
                app.go_back(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Channel(initial.clone()));
                app.go_forward(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Threads);
                app.go_forward(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Search);
                app.go_forward(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Channel(eng.clone()));

                // 3. `Threads -> Compose -> Channel C` keeps `Threads` and `Compose` in Back.
                app.open_threads(cx);
                app.open_compose("hello", window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Compose);
                app.select(third.clone(), cx);
                app.go_back(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Compose);
                app.go_back(window, cx);
                assert_eq!(app.current_place(cx), NavPlace::Threads);

                // 4. `leave()` must update `self.channel` even when `back.pop()` resolves to a
                //    non-channel page (e.g. `NavPlace::Threads`).
                app.back.clear();
                app.forward.clear();
                app.open_threads(cx);
                app.select(eng.clone(), cx);
                assert_eq!(app.channel, eng);
                assert_eq!(app.back.last(), Some(&NavPlace::Threads));

                app.leave(eng.clone(), window, cx);
                assert_eq!(
                    app.page,
                    MainPage::Threads,
                    "leave() should still step back to the prior non-channel page"
                );
                assert_ne!(
                    app.channel, eng,
                    "leave() must ALWAYS update self.channel off the left channel"
                );
                assert!(
                    !app.recent.contains(&eng),
                    "left channel must be scrubbed from recent places"
                );
                app.open_home(cx);
                assert_ne!(
                    app.channel, eng,
                    "returning Home after leaving must not land on the left channel"
                );
            });
        });
    }

    #[::gpui::test]
    fn hydrate_later_todos_is_non_blocking_on_background_lock_and_discards_stale_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use slackless_core::store::Store;
        use slackless_core::types::TeamId;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let dir = std::env::temp_dir().join(format!(
            "slackless-gui-nav-later-hydration-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path_a = dir.join("T0A.sqlite");
        let path_b = dir.join("T0B.sqlite");

        let session_a = {
            let mut store = Store::open(&path_a).expect("open A");
            make_live_workspace_store("T0A", "Alpha", &[("C0A1", "a-one")], &mut store)
        };
        let session_b = {
            let mut store = Store::open(&path_b).expect("open B");
            let session =
                make_live_workspace_store("T0B", "Beta", &[("C0B1", "b-one")], &mut store);
            store
                .set_local(
                    &TeamId::from("T0B"),
                    crate::later::LATER_TODOS_LOCAL_KEY,
                    r#"{"personal":[{"ts":"1700000200.000001","text":"Async todo B","state":0}],"todo_keys":[]}"#,
                )
                .expect("seed B todos");
            session
        };

        let bridge_a = CoreBridge::with_store_file(session_a, &path_a);
        let bridge_b = CoreBridge::with_store_file(session_b, &path_b);
        let bg_lock_b = bridge_b
            .read_store_clone()
            .expect("B background WAL reader");
        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            bridge_a.team_summary().expect("team A"),
            bridge_b.team_summary().expect("team B"),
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

        // Hold Workspace B's `readers.background` lock on another OS thread to simulate a slow
        // concurrent `snapshot_async` read; switching to Workspace B + calling `hydrate_later_todos`
        // must return immediately on the UI thread without deadlocking or blocking.
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = bg_lock_b.lock().expect("lock B background reader");
            held_tx.send(()).expect("signal locked");
            !matches!(
                release_rx.recv_timeout(std::time::Duration::from_secs(5)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            )
        });
        held_rx.recv().expect("wait for background lock");

        // Switch 0 -> 1 (triggers async `hydrate_later_todos(1)`), then immediately switch 1 -> 0
        // BEFORE releasing the background lock or parking, so the in-flight hydration is stale.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.switch_workspace(1, window, cx);
                assert!(
                    !app.later.read(cx).todos_hydrated(1),
                    "hydration must run off the UI thread, not synchronously"
                );
                app.switch_workspace(0, window, cx);
            });
        });

        drop(release_tx);
        assert!(
            holder.join().expect("join lock holder"),
            "switch_workspace / hydrate_later_todos must not block on readers.background"
        );

        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert!(
                    !app.later.read(cx).todos_hydrated(1),
                    "stale active-workspace hydration after switching away must be discarded"
                );
                // Switching back to Workspace B now runs a fresh hydration that lands cleanly.
                app.switch_workspace(1, window, cx);
            });
        });
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            assert!(
                app.read(cx).later.read(cx).todos_hydrated(1),
                "fresh hydration on return to Workspace B must complete deterministically"
            );
            assert!(
                app.read(cx)
                    .later
                    .read(cx)
                    .items_for_popout()
                    .iter()
                    .any(|it| it.is_personal_todo() && it.text == "Async todo B")
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[::gpui::test]
    fn persist_later_todos_deferred_while_hydration_blocked_preserves_and_flushes(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use slackless_core::store::Store;
        use slackless_core::types::TeamId;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let dir = std::env::temp_dir().join(format!(
            "slackless-gui-nav-later-persist-pending-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path_a = dir.join("T0A.sqlite");
        let path_b = dir.join("T0B.sqlite");

        let session_a = {
            let mut store = Store::open(&path_a).expect("open A");
            make_live_workspace_store("T0A", "Alpha", &[("C0A1", "a-one")], &mut store)
        };
        let session_b = {
            let mut store = Store::open(&path_b).expect("open B");
            let session =
                make_live_workspace_store("T0B", "Beta", &[("C0B1", "b-one")], &mut store);
            store
                .set_local(
                    &TeamId::from("T0B"),
                    crate::later::LATER_TODOS_LOCAL_KEY,
                    r#"{"personal":[{"ts":"1700000300.000001","text":"Persisted todo B","state":0}],"todo_keys":[]}"#,
                )
                .expect("seed B persisted todo");
            session
        };

        let bridge_a = CoreBridge::with_store_file(session_a, &path_a);
        let bridge_b = CoreBridge::with_store_file(session_b, &path_b);
        let bg_lock_b = bridge_b
            .read_store_clone()
            .expect("B background WAL reader");
        let writer_b = bridge_b.store().expect("B writer store").clone();
        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            bridge_a.team_summary().expect("team A"),
            bridge_b.team_summary().expect("team B"),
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

        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = bg_lock_b.lock().expect("lock B background reader");
            held_tx.send(()).expect("signal locked");
            !matches!(
                release_rx.recv_timeout(std::time::Duration::from_secs(5)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            )
        });
        held_rx.recv().expect("wait for background lock");

        // Switch 0 -> 1 while `readers.background` is blocked, add a new personal to-do, and
        // invoke `persist_later_todos`: it must defer (marking `later_persist_pending`) without
        // wiping SQLite's persisted to-do.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.switch_workspace(1, window, cx);
                assert!(
                    !app.later.read(cx).todos_hydrated(1),
                    "hydration must still be blocked on readers.background"
                );
                app.later.update(cx, |later, cx| {
                    later.add_todo("In-flight todo B".into(), cx)
                });
                app.persist_later_todos(1, cx);
                assert!(
                    app.ws.later_persist_pending,
                    "persist_later_todos before hydration must set later_persist_pending"
                );
            });
        });

        {
            let raw = writer_b
                .lock()
                .expect("lock B writer while blocked")
                .local(&TeamId::from("T0B"), crate::later::LATER_TODOS_LOCAL_KEY)
                .expect("read B local todos while blocked")
                .expect("B persisted todos row must still exist");
            assert!(
                raw.contains("Persisted todo B"),
                "deferred persist must NOT wipe SQLite's persisted todo, got {raw}"
            );
            assert!(
                !raw.contains("In-flight todo B"),
                "deferred persist must wait for hydration before writing SQLite, got {raw}"
            );
        }

        // Release `readers.background` so hydration lands and flushes the merged to-dos.
        drop(release_tx);
        assert!(
            holder.join().expect("join lock holder"),
            "holder thread must release cleanly"
        );

        vcx.run_until_parked();
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            let app_ref = app.read(cx);
            assert!(
                app_ref.later.read(cx).todos_hydrated(1),
                "hydration must complete after releasing readers.background"
            );
            assert!(
                !app_ref.ws.later_persist_pending,
                "later_persist_pending must clear after deferred flush"
            );
            let items = app_ref.later.read(cx).items_for_popout();
            assert!(
                items
                    .iter()
                    .any(|it| it.is_personal_todo() && it.text == "Persisted todo B"),
                "hydrated persisted todo must be present in LaterView"
            );
            assert!(
                items
                    .iter()
                    .any(|it| it.is_personal_todo() && it.text == "In-flight todo B"),
                "in-flight added todo must be preserved in LaterView"
            );
        });

        let persisted = writer_b
            .lock()
            .expect("lock B writer after hydration")
            .local(&TeamId::from("T0B"), crate::later::LATER_TODOS_LOCAL_KEY)
            .expect("read B local todos after hydration")
            .expect("B todos row must exist after flush");
        assert!(
            persisted.contains("Persisted todo B") && persisted.contains("In-flight todo B"),
            "SQLite flush after hydration must contain both persisted and newly added todos, got {persisted}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[::gpui::test]
    fn switch_workspace_unconfigured_live_palette_and_recent_empty_channel_guard(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use slackless_core::store::Store;
        use slackless_core::types::TeamId;
        use std::cell::RefCell;
        use std::sync::Mutex;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut store_a = Store::open_in_memory().expect("store A");
        let session_a = make_live_workspace_store(
            "T0PALA",
            "Alpha",
            &[("C0A1", "a-one"), ("C0A2", "a-two")],
            &mut store_a,
        );
        let settings_a = crate::preferences::Settings {
            palette: Palette::Lagoon,
            ..Default::default()
        };
        store_a
            .set_local(
                &TeamId::from("T0PALA"),
                SETTINGS.name(),
                &serde_json::to_string(&settings_a).expect("serialize A settings"),
            )
            .expect("seed A SETTINGS palette");
        let shared_a: SharedStore = Arc::new(Mutex::new(store_a));

        let mut store_b = Store::open_in_memory().expect("store B");
        let session_b = make_live_workspace_store(
            "T0PALB",
            "Beta",
            &[("C0B1", "b-one"), ("C0B2", "b-two")],
            &mut store_b,
        );
        // Workspace B has NO saved `SETTINGS` and starts with a stale empty ChannelId in
        // `RECENT_PLACES` plus no synced `prefs` yet (placeholder palette == None).
        store_b
            .set_local(
                &TeamId::from("T0PALB"),
                RECENT_PLACES.name(),
                r#"["","C0B2"]"#,
            )
            .expect("seed B recent places");
        let shared_b: SharedStore = Arc::new(Mutex::new(store_b));

        let (bridge_a, _handle_a) =
            cx.update(|cx| CoreBridge::test_harness(session_a, shared_a.clone(), cx));
        let (bridge_b, _handle_b) =
            cx.update(|cx| CoreBridge::test_harness(session_b, shared_b.clone(), cx));
        let mut fx_a = bridge_a.snapshot(&HashMap::new()).expect("snapshot A");
        fx_a.set_rail_workspaces(vec![
            bridge_a.team_summary().expect("team A"),
            bridge_b.team_summary().expect("team B"),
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

        // Workspace A boots with saved `SETTINGS.palette == Palette::Lagoon`.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert_eq!(app.preferences.read(cx).settings().palette, Palette::Lagoon);
                assert_eq!(app.applied_theme.1, Palette::Lagoon);

                // A -> B (first visit, before B's Slack prefs sync).
                app.switch_workspace(1, window, cx);
                assert_eq!(
                    app.ws.explicit_palette, None,
                    "unconfigured live workspace B must have explicit_palette == None"
                );
                assert_eq!(
                    app.recent,
                    vec![ChannelId::from("C0B2")],
                    "restoring RECENT_PLACES must strip empty ChannelId(\"\")"
                );
                assert_eq!(app.channel, ChannelId::from(""));
            });
        });

        // Simulate Slack syncing Workspace B's sidebar_theme = "jade" (`Palette::Jade`), then
        // let the async snapshot reload land (picking C0B1 from empty `self.channel`).
        shared_b
            .lock()
            .expect("lock store B")
            .replace_prefs(
                &TeamId::from("T0PALB"),
                &serde_json::json!({ "sidebar_theme": "jade" }),
            )
            .expect("seed B synced prefs");
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.reload_live(window, cx));
        });
        vcx.run_until_parked();
        vcx.executor().advance_clock(RELOAD_DEBOUNCE);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert_eq!(
                    app.fixtures.palette,
                    Some(Palette::Jade),
                    "Workspace B snapshot must carry synced Palette::Jade"
                );
                assert_eq!(app.channel, ChannelId::from("C0B1"));
                assert_eq!(
                    app.recent,
                    vec![ChannelId::from("C0B2")],
                    "show_conversation from empty initial channel must not insert ChannelId(\"\") into recent"
                );
                assert_eq!(app.ws.explicit_palette, None);

                // B -> A: Workspace A restores Palette::Lagoon; B parks explicit_palette == None.
                app.switch_workspace(0, window, cx);
                assert_eq!(app.preferences.read(cx).settings().palette, Palette::Lagoon);
                assert_eq!(app.applied_theme.1, Palette::Lagoon);
                assert_eq!(app.ws.explicit_palette, Some(Palette::Lagoon));
                assert_eq!(
                    app.slots[1].parked.as_ref().and_then(|p| p.palette),
                    None,
                    "unconfigured Workspace B must park palette = None, never A's Lagoon"
                );

                // A -> B: Workspace B must apply its synced Palette::Jade.
                app.switch_workspace(1, window, cx);
                assert_eq!(app.preferences.read(cx).settings().palette, Palette::Jade);
                assert_eq!(app.applied_theme.1, Palette::Jade);
                assert_eq!(app.ws.explicit_palette, None);

                // Unrelated preference edit on B must not freeze explicit_palette.
                app.preferences.update(cx, |prefs, cx| {
                    let mut next = prefs.settings().clone();
                    next.show_workspace_rail = !next.show_workspace_rail;
                    prefs.load_settings(next, window, cx);
                });
                app.apply_preferences(window, cx);
                assert_eq!(
                    app.ws.explicit_palette, None,
                    "unrelated apply_preferences must leave explicit_palette == None"
                );

                // Full B -> A -> B round-trip keeps A on Lagoon and B on synced Jade.
                app.switch_workspace(0, window, cx);
                assert_eq!(app.preferences.read(cx).settings().palette, Palette::Lagoon);
                assert_eq!(app.applied_theme.1, Palette::Lagoon);

                app.switch_workspace(1, window, cx);
                assert_eq!(app.preferences.read(cx).settings().palette, Palette::Jade);
                assert_eq!(app.applied_theme.1, Palette::Jade);
                assert_eq!(app.ws.explicit_palette, None);

                // Explicit user palette pick on B sets explicit_palette and survives B -> A -> B.
                app.preferences.update(cx, |prefs, cx| {
                    let mut next = prefs.settings().clone();
                    next.palette = Palette::Aubergine;
                    prefs.load_settings(next, window, cx);
                });
                app.apply_preferences(window, cx);
                assert_eq!(app.ws.explicit_palette, Some(Palette::Aubergine));

                app.switch_workspace(0, window, cx);
                assert_eq!(app.preferences.read(cx).settings().palette, Palette::Lagoon);
                app.switch_workspace(1, window, cx);
                assert_eq!(
                    app.preferences.read(cx).settings().palette,
                    Palette::Aubergine
                );
                assert_eq!(app.applied_theme.1, Palette::Aubergine);
            });
        });
    }

    #[::gpui::test]
    fn open_activity_row_ignores_empty_channel_and_clears_stale_thread_highlight(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;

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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let initial_channel = app.channel.clone();
                assert!(!initial_channel.as_str().is_empty());

                app.open_activity(window, cx);
                assert_eq!(app.page, MainPage::Activity);
                assert_eq!(app.activity_split, ActivitySplit::Closed);

                // 1. Empty-channel Activity items (e.g. Invitation / Reminder) must be ignored
                //    without opening a broken split or overwriting `self.channel`.
                app.open_activity_row(ChannelId::from(""), None, Ts::from("1.0"), cx);
                assert_eq!(
                    app.activity_split,
                    ActivitySplit::Closed,
                    "empty channel must not open channel activity split"
                );
                assert_eq!(
                    app.channel, initial_channel,
                    "empty channel must leave self.channel unchanged"
                );

                app.open_activity_row(
                    ChannelId::from(""),
                    Some(Ts::from("1.0")),
                    Ts::from("1.1"),
                    cx,
                );
                assert_eq!(
                    app.activity_split,
                    ActivitySplit::Closed,
                    "empty channel must not open thread activity split"
                );
                assert_eq!(app.channel, initial_channel);

                // 2. Opening a thread Activity row with a non-empty `ts` highlights it; reopening
                //    a thread Activity row with an empty `ts` clears any stale persistent highlight.
                let root_ts = Ts::from("1700000100.000100");
                let reply_ts = Ts::from("1700000101.000200");
                app.open_activity_row(
                    initial_channel.clone(),
                    Some(root_ts.clone()),
                    reply_ts.clone(),
                    cx,
                );
                assert_eq!(app.activity_split, ActivitySplit::Thread);
                assert_eq!(
                    app.thread.read(cx).highlighted_for_test(),
                    Some(reply_ts),
                    "non-empty ts must persistently highlight the target thread message"
                );

                app.open_activity_row(initial_channel, Some(root_ts), Ts::from(""), cx);
                assert_eq!(app.activity_split, ActivitySplit::Thread);
                assert_eq!(
                    app.thread.read(cx).highlighted_for_test(),
                    None,
                    "empty ts thread activity row must clear stale persistent highlight"
                );
            });
        });
    }

    #[::gpui::test]
    fn toggle_right_pane_pauses_and_restores_profile_clock_and_closes_on_pane_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;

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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                let target_user = app
                    .fixtures
                    .people()
                    .find(|u| !u.deleted && u.tz_offset.is_some())
                    .map(|u| u.id.clone())
                    .expect("sample fixtures must include an active user with tz_offset");

                app.open_profile(target_user, cx);
                assert_eq!(app.right_pane, RightPane::Profile { over_thread: false });
                assert!(app.profile.read(cx).is_open());
                assert!(
                    app.profile.read(cx).has_clock_task_for_test(),
                    "opening Profile for a user with tz_offset must arm clock_task"
                );

                // First Cmd+.: hides Profile, cancels clock_task, preserves active user.
                app.toggle_right_pane(cx);
                assert_eq!(app.right_pane, RightPane::None);
                assert!(
                    app.profile.read(cx).is_open(),
                    "hiding Profile with Cmd+. must keep ProfilePanel user intact"
                );
                assert!(
                    !app.profile.read(cx).has_clock_task_for_test(),
                    "hiding Profile with Cmd+. must cancel clock_task"
                );
                let same_fx = app.fixtures.clone();
                app.profile.update(cx, |p, cx| p.set_fixtures(same_fx, cx));
                assert!(
                    !app.profile.read(cx).has_clock_task_for_test(),
                    "set_fixtures while Profile is paused must not restart clock_task"
                );

                // Second Cmd+.: restores RightPane::Profile and resumes clock_task.
                app.toggle_right_pane(cx);
                assert_eq!(app.right_pane, RightPane::Profile { over_thread: false });
                assert!(app.profile.read(cx).is_open());
                assert!(
                    app.profile.read(cx).has_clock_task_for_test(),
                    "restoring Profile with Cmd+. must resume clock_task"
                );

                // Transitioning from Profile to another pane (Pins) closes ProfilePanel fully.
                app.set_right_pane(RightPane::Pins, cx);
                assert_eq!(app.right_pane, RightPane::Pins);
                assert!(
                    !app.profile.read(cx).is_open(),
                    "switching from Profile to Pins must close ProfilePanel"
                );
                assert!(!app.profile.read(cx).has_clock_task_for_test());
            });
        });
    }

    #[::gpui::test]
    fn search_in_conversation_opens_menu_scopes_dm_and_escape_dismisses_cleanly(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut fx = fixtures::load();
        let ch = fx.channels[0].id.clone();
        let dm = fx
            .dms
            .iter()
            .find(|c| c.kind() == ConversationKind::Im)
            .map(|c| c.id.clone())
            .expect("sample fixtures must include a DM");
        for id in [&ch, &dm] {
            fx.counts.insert(
                id.clone(),
                slackless_core::api::ConversationCounts {
                    id: id.clone(),
                    has_unreads: true,
                    mention_count: 1,
                    ..Default::default()
                },
            );
        }

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // 1. Public channel: Cmd+F prefills `in:#<name> `, opens SearchMenu, and Escape closes
        //    it returning focus to `app.focus` without marking the channel read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.select(ch.clone(), cx);
                a.sidebar.update(cx, |s, cx| s.mark_unread(&ch, cx));
                a.search_in_conversation(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            assert!(
                a.search_menu_open,
                "Cmd+F must open SearchMenu dropdown cleanly"
            );
            assert!(
                a.search.read(cx).value().starts_with("in:#"),
                "Cmd+F in a channel must prefill in:#name, got {:?}",
                a.search.read(cx).value()
            );
            assert!(a.search.read(cx).focus_handle(cx).is_focused(window));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            assert!(
                !a.search_menu_open,
                "Escape must close SearchMenu opened by Cmd+F"
            );
            assert!(
                a.focus.is_focused(window),
                "Escape from Cmd+F search must return focus to app.focus"
            );
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&ch),
                "Escape closing Cmd+F search must NOT mark the channel read"
            );
        });

        // 2. DM (`ConversationKind::Im`): Cmd+F scopes to `in:<#dm_id> ` and opens SearchMenu;
        //    Escape dismisses without trapping focus or marking the DM read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.select(dm.clone(), cx);
                a.sidebar.update(cx, |s, cx| s.mark_unread(&dm, cx));
                a.search_in_conversation(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            let value = a.search.read(cx).value().to_string();
            assert!(a.search_menu_open, "Cmd+F in a DM must open SearchMenu");
            assert_eq!(
                value,
                format!("in:<#{dm}> "),
                "Cmd+F in a DM must scope search to the DM's channel id"
            );
            let parsed = slackless_core::store::SearchQuery::parse(&value);
            assert_eq!(
                parsed.filters.in_channels,
                vec![dm.as_str().to_owned()],
                "DM Cmd+F scope must parse cleanly into SearchFilters.in_channels"
            );
            assert!(a.search.read(cx).focus_handle(cx).is_focused(window));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            assert!(!a.search_menu_open);
            assert!(a.focus.is_focused(window));
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&dm),
                "Escape closing Cmd+F in a DM must NOT mark the DM read"
            );
        });
    }

    #[::gpui::test]
    fn cycle_pane_focus_focuses_open_profile_right_pane_on_index_three(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;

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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                let target_user = a
                    .fixtures
                    .people()
                    .find(|u| !u.deleted)
                    .map(|u| u.id.clone())
                    .expect("sample fixtures must include an active user");
                a.open_profile(target_user, cx);
                a.pane_focus = 2;
                a.cycle_pane_focus(true, window, cx);
                assert_eq!(a.pane_focus, 3);
                assert!(
                    a.profile.read(cx).focus_handle(cx).is_focused(window),
                    "F6 index 3 with RightPane::Profile open must focus ProfilePanel"
                );
            });
        });
    }
}
