//! Live `CoreBridge` event folding, store reads, notifications, typing, and badges.

mod core;
mod huddles;
mod notifications;
mod store;
mod workspace;

use super::*;

/// Read authoritative per-channel notification levels from `slot`'s live store, if available.
fn load_slot_notify_levels(slot: &WorkspaceSlot) -> Option<HashMap<ChannelId, NotifyLevel>> {
    slot.bridge
        .as_ref()
        .and_then(|bridge| bridge.placeholder(&HashMap::new()))
        .map(|mut prefs| mem::take(&mut prefs.notify_levels))
}

/// Populate `slot.state.notify_levels` from its live store if not yet cached.
fn ensure_slot_notify_levels(slot: &mut WorkspaceSlot) {
    if slot.state.notify_levels.is_none()
        && let Some(levels) = load_slot_notify_levels(slot)
    {
        slot.state.notify_levels = Some(levels);
    }
}

/// Whether `slot`'s badge computation depends on per-channel mute state (at least one unread
/// conversation without direct mentions or DM count, which muting suppresses).
fn slot_needs_notify_levels_for_badge(slot: &WorkspaceSlot) -> bool {
    slot.state
        .counts
        .values()
        .any(|entry| entry.is_unread() && entry.effective_mentions() == 0)
}

/// What a conversation is that a live `message` opens, which neither snapshot nor store holds
/// yet: what the event names (`channel_type`), else what its id does (`D…`, a DM).
fn event_kind(channel: &ChannelId, message: &Message) -> Option<ConversationKind> {
    let named = match (message.extra.get("channel_type")).and_then(serde_json::Value::as_str) {
        Some("im") => Some(ConversationKind::Im),
        Some("mpim") => Some(ConversationKind::Mpim),
        Some("channel") => Some(ConversationKind::PublicChannel),
        Some("group") => Some(ConversationKind::PrivateChannel),
        _ => None,
    };
    named.or_else(|| {
        channel
            .as_str()
            .starts_with('D')
            .then_some(ConversationKind::Im)
    })
}

/// How someone else's unread message moves its conversation's counts, `kind` being what the
/// conversation is: a DM counts as a mention.
fn unread_arrival(kind: Option<ConversationKind>, mentioned: bool) -> Arrival {
    Arrival::Unread {
        mention: mentioned || matches!(kind, Some(ConversationKind::Im | ConversationKind::Mpim)),
        im: kind == Some(ConversationKind::Im),
    }
}

/// Inputs to the single notification policy shared by shown and background workspaces.
pub(super) struct NotificationInput<'a> {
    pub(super) self_user: &'a UserId,
    pub(super) self_usergroups: &'a HashSet<slackless_core::types::UsergroupId>,
    pub(super) channel: &'a ChannelId,
    pub(super) message: &'a Message,
    pub(super) sender: Option<&'a slackless_core::types::User>,
    pub(super) kind: Option<ConversationKind>,
    pub(super) level: Option<NotifyLevel>,
    pub(super) on_screen_active: bool,
    pub(super) paused: bool,
    pub(super) focused: bool,
    pub(super) settings: &'a crate::preferences::Settings,
    pub(super) rule_eval: &'a slackless_core::rules::RuleEvaluation,
}

/// Decision returned by [`decide_message_notification`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NotificationDecision {
    pub(super) notify: bool,
    pub(super) breakthrough: bool,
    pub(super) sender_is_vip: bool,
    pub(super) is_direct_or_mention: bool,
}

/// Single notification policy for incoming messages across both shown and background workspaces:
/// desktop toggle, self-message guard, smart rules (`BreakThroughMute` > `Suppress` >
/// `PriorityHighlight`), VIP & urgent-DM breakthrough, DND/Focus/schedule, active on-screen check,
/// per-channel mute/level, mentions/keywords, and thread-reply rules.
pub(super) fn decide_message_notification(input: &NotificationInput<'_>) -> NotificationDecision {
    let suppress = NotificationDecision {
        notify: false,
        breakthrough: false,
        sender_is_vip: false,
        is_direct_or_mention: false,
    };
    let settings = input.settings;
    if !settings.desktop_notifications || input.message.user.as_ref() == Some(input.self_user) {
        return suppress;
    }
    if input.rule_eval.is_suppressed() {
        return suppress;
    }
    let dm = matches!(
        input.kind,
        Some(ConversationKind::Im | ConversationKind::Mpim)
    );
    let sender_is_vip = input.message.user.as_ref().is_some_and(|u| {
        let handle = input.sender.map(|x| x.name.as_str()).unwrap_or("");
        let display = input
            .sender
            .map(slackless_core::types::User::display_name)
            .unwrap_or("");
        settings.is_vip(u.as_str(), handle, display)
    });
    let breakthrough = sender_is_vip
        || settings.is_urgent_dm_breakthrough(dm, &input.message.text)
        || input.rule_eval.breaks_through_mute();
    if !breakthrough && (input.paused || input.focused || !settings.notifications_allowed_now()) {
        return suppress;
    }
    if input.on_screen_active {
        return suppress;
    }
    if input.level == Some(NotifyLevel::Muted) && !breakthrough {
        return suppress;
    }
    let mentioned = helpers::mentions_me_for_notifications(
        &input.message.text,
        input.self_user,
        input.self_usergroups,
        &settings.keywords,
        settings.notify_channel_mentions,
    );
    let is_direct_or_mention =
        breakthrough || input.rule_eval.is_priority_highlight() || dm || mentioned;
    if breakthrough || input.rule_eval.is_priority_highlight() {
        return NotificationDecision {
            notify: true,
            breakthrough,
            sender_is_vip,
            is_direct_or_mention,
        };
    }
    let wanted = match (input.level, settings.notify_level) {
        (Some(NotifyLevel::Everything), _) => true,
        (Some(NotifyLevel::Mentions), _) => dm || mentioned,
        (Some(NotifyLevel::Muted), _) => false,
        (None, 0) => true,
        (None, 1) => dm || mentioned,
        (None, _) => false,
    };
    let reply = input
        .message
        .thread_ts
        .as_ref()
        .is_some_and(|ts| *ts != input.message.ts);
    let broadcast = helpers::is_thread_broadcast(input.message.subtype.as_ref());
    let notify = if reply && !broadcast && !dm && !mentioned {
        let channel_allows_threads = match (input.level, settings.notify_level) {
            (Some(NotifyLevel::Muted), _) => false,
            (Some(NotifyLevel::Everything | NotifyLevel::Mentions), _) => true,
            (None, 0 | 1) => true,
            (None, _) => false,
        };
        let channel_followed = settings
            .follow_all_threads_channels
            .iter()
            .any(|id| id == input.channel.as_str());
        let is_own_thread = input.message.parent_user_id.as_ref() == Some(input.self_user);
        settings.thread_replies
            && ((wanted && is_own_thread) || (channel_allows_threads && channel_followed))
    } else {
        wanted
    };
    NotificationDecision {
        notify,
        breakthrough,
        sender_is_vip,
        is_direct_or_mention,
    }
}

impl App {
    /// Rebuild the menu bar when its moving parts change: the workspaces (File > Workspace,
    /// Sign Out) and the History menu's places, labelled as Slack's.
    pub(super) fn update_menus(&mut self, cx: &mut Context<Self>) {
        /// Slack's History menu lists this many places.
        const PLACES: usize = 15;
        let update_label: SharedString = match &self.update_state {
            crate::updater::UpdateState::Checking => "Checking for Updates\u{2026}".into(),
            _ => "Check for Updates\u{2026}".into(),
        };
        let download_update_label: Option<SharedString> = match &self.update_state {
            crate::updater::UpdateState::Downloading(ver) => {
                Some(format!("Downloading Update ({ver})\u{2026}").into())
            }
            crate::updater::UpdateState::Available(rel) => {
                Some(format!("Download Update ({})\u{2026}", rel.version).into())
            }
            _ => self
                .available_update
                .as_ref()
                .map(|rel| format!("Download Update ({})\u{2026}", rel.version).into()),
        };
        let bar = MenuBar {
            workspaces: (self.fixtures.rail_workspaces().iter())
                .map(|team| team.name.clone().into())
                .collect(),
            recent: (self.recent_entries().into_iter().take(PLACES))
                .map(|(id, label, icon)| {
                    let label = match icon {
                        IconName::Hash => format!("#{label}").into(),
                        IconName::Lock => format!("#{label} (Private)").into(),
                        _ => label,
                    };
                    (label, id)
                })
                .collect(),
            update_label,
            download_update_label,
        };
        if self.menu_bar.as_ref() != Some(&bar) {
            menu_bar::set(&bar, cx);
            self.menu_bar = Some(bar);
        }
    }

    /// Persist `workspace`'s standalone personal to-dos and moved-to-todo keys to SQLite
    /// `local_state` off the UI thread (`P2-3`).
    pub(super) fn persist_later_todos(&mut self, workspace: usize, cx: &mut Context<Self>) {
        if !self.later.read(cx).todos_hydrated(workspace) {
            if let Some(state) = self.workspace_state_mut(workspace) {
                state.later_persist_pending = true;
            }
            return;
        }
        if let Some(state) = self.workspace_state_mut(workspace) {
            state.later_persist_pending = false;
        }
        let Some(bridge) = self.workspace_bridge(workspace) else {
            return;
        };
        let (Some(store), Some(team)) = (bridge.store().cloned(), bridge.team_id().cloned()) else {
            return;
        };
        let json = self.later.read(cx).export_local_todos(workspace);
        cx.background_executor()
            .spawn(async move {
                let Ok(mut store) = store.lock() else {
                    return;
                };
                if let Err(e) = store.set_local(&team, crate::later::LATER_TODOS_LOCAL_KEY, &json) {
                    tracing::warn!(error = %e, "could not persist local later to-dos");
                }
            })
            .detach();
    }

    /// Mutable access to `workspace`'s [`WorkspaceState`] whether active (`self.ws`) or parked.
    fn workspace_state_mut(&mut self, workspace: usize) -> Option<&mut WorkspaceState> {
        if workspace == self.workspace {
            Some(&mut self.ws)
        } else {
            self.slots.get_mut(workspace).map(|slot| &mut slot.state)
        }
    }

    /// Hydrate `workspace`'s persisted personal to-dos and moved-to-todo keys from SQLite
    /// `local_state` once per workspace off the UI thread (`P2-3`), avoiding `readers.background`
    /// lock inversion against concurrent `snapshot_async` reads.
    pub(super) fn hydrate_later_todos(&mut self, workspace: usize, cx: &mut Context<Self>) {
        if self.later.read(cx).todos_hydrated(workspace) {
            return;
        }
        let Some((team_id, read)) = self.workspace_bridge(workspace).and_then(|bridge| {
            let team_id = bridge.team_id()?.clone();
            let read = bridge.read_local_raw_async(crate::later::LATER_TODOS_LOCAL_KEY)?;
            Some((team_id, read))
        }) else {
            self.later
                .update(cx, |later, _| later.mark_todos_hydrated(workspace));
            if let Some(state) = self.workspace_state_mut(workspace) {
                state.later_persist_pending = false;
            }
            return;
        };
        let Some(state) = self.workspace_state_mut(workspace) else {
            return;
        };
        if state.later_hydration_in_flight.is_some() {
            return;
        }
        state.later_hydration_gen = state.later_hydration_gen.wrapping_add(1);
        let generation = state.later_hydration_gen;
        state.later_hydration_in_flight = Some(generation);

        let is_active = workspace == self.workspace;
        let epoch = self.workspace_epoch;
        cx.spawn(async move |this, cx| {
            let raw = cx.background_executor().spawn(read).await;
            let _ = this.update(cx, |app, cx| {
                let slot_matches = app
                    .workspace_bridge(workspace)
                    .and_then(CoreBridge::team_id)
                    .is_some_and(|tid| *tid == team_id);
                if !slot_matches {
                    return;
                }
                if let Some(state) = app.workspace_state_mut(workspace)
                    && state.later_hydration_in_flight == Some(generation)
                {
                    state.later_hydration_in_flight = None;
                }
                if is_active && (app.workspace != workspace || app.workspace_epoch != epoch) {
                    return;
                }
                if app.later.read(cx).todos_hydrated(workspace) {
                    return;
                }
                app.later.update(cx, |later, cx| {
                    later.mark_todos_hydrated(workspace);
                    if let Some(json) = raw {
                        later.import_local_todos(workspace, &json, cx);
                    }
                });
                let persist_pending = app
                    .workspace_state_mut(workspace)
                    .is_some_and(|state| mem::take(&mut state.later_persist_pending));
                if persist_pending {
                    app.persist_later_todos(workspace, cx);
                }
                if app.workspace == workspace {
                    app.sync_later_count(cx);
                }
            });
        })
        .detach();
    }

    /// Put the shown workspace's Later items on its message views' and FilesPage's saved markers.
    pub(super) fn sync_saved(&mut self, cx: &mut Context<Self>) {
        self.hydrate_later_todos(self.workspace, cx);
        let (saved, saved_files) = {
            let later = self.later.read(cx);
            let saved: HashSet<Ts> = later
                .saved_in(self.workspace)
                .into_iter()
                .map(|(_, ts)| ts)
                .collect();
            let saved_files = later.saved_files_in(self.workspace);
            (saved, saved_files)
        };
        self.messages
            .update(cx, |list, cx| list.replace_saved(saved.clone(), cx));
        self.thread
            .update(cx, |thread, cx| thread.replace_saved(saved.clone(), cx));
        self.threads
            .update(cx, |threads, cx| threads.replace_saved(saved.clone(), cx));
        self.unreads
            .update(cx, |unreads, cx| unreads.replace_saved(saved, cx));
        self.files_page
            .update(cx, |fp, cx| fp.replace_saved_files(saved_files, cx));
    }

    pub(super) fn sync_later_count(&mut self, cx: &mut Context<Self>) {
        let count = self.later.read(cx).in_progress_count();
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_later_count(count, cx));
    }

    /// A message view saved, unsaved or set a reminder on a message of the shown workspace.
    pub(super) fn save_for_later(&mut self, request: &SaveRequest, cx: &mut Context<Self>) {
        let label = self.label(&request.channel);
        let workspace = self.workspace;
        self.later.update(cx, |later, cx| {
            later.save(request.clone(), workspace, label, cx)
        });
        self.sync_saved(cx);
        if request.saved {
            self.bridge.send(MessagingCommand::SaveItem {
                channel: request.channel.clone(),
                ts: request.ts.clone(),
                date_due: request.due,
            });
        } else {
            self.bridge.send(MessagingCommand::DeleteSavedItem {
                channel: request.channel.clone(),
                ts: request.ts.clone(),
            });
        }
    }

    /// Map live `saved.list` rows into [`LaterItem`]s using `fixtures` (falling back to the
    /// workspace's channel/user names when a message body was not returned by `messages.list`,
    /// and populating saved-file metadata when `item.ts` is empty).
    pub(super) fn apply_saved_loaded(
        &mut self,
        workspace: usize,
        items: &[slackless_core::api::SavedItem],
        cx: &mut Context<Self>,
    ) {
        self.hydrate_later_todos(workspace, cx);
        let Some(fixtures) = self.workspace_fixtures(workspace) else {
            return;
        };
        let mut live_thread_roots: Vec<(ChannelId, Ts, Ts)> = Vec::new();
        let mapped: Vec<crate::later::LaterItem> = items
            .iter()
            .map(|item| {
                let state = match item.state {
                    slackless_core::api::SavedItemState::InProgress => {
                        crate::later::LaterState::InProgress
                    }
                    slackless_core::api::SavedItemState::Archived => {
                        crate::later::LaterState::Archived
                    }
                    slackless_core::api::SavedItemState::Completed => {
                        crate::later::LaterState::Completed
                    }
                };
                if item.ts.as_str().is_empty() {
                    let file_meta = item.file.clone().or_else(|| {
                        fixtures
                            .messages
                            .values()
                            .flatten()
                            .flat_map(|m| m.files.iter())
                            .find(|f| f.id.as_str() == item.channel.as_str())
                            .cloned()
                    });
                    let title = file_meta
                        .as_ref()
                        .and_then(|f| {
                            f.title
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or(f.name.as_deref().filter(|s| !s.is_empty()))
                        })
                        .unwrap_or("Saved file")
                        .to_owned();
                    let owner = file_meta
                        .as_ref()
                        .and_then(|f| f.user.as_ref())
                        .map(|u| fixtures.user_name(u))
                        .filter(|name| !name.is_empty());
                    let label = match owner {
                        Some(owner) => format!("File · {owner}"),
                        None => "File".to_owned(),
                    };
                    let text = file_meta
                        .as_ref()
                        .and_then(|f| {
                            f.pretty_type
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    f.name
                                        .as_deref()
                                        .filter(|n| !n.is_empty() && *n != title.as_str())
                                })
                                .or(f.filetype.as_deref().filter(|s| !s.is_empty()))
                                .map(str::to_owned)
                        })
                        .unwrap_or_default();
                    return crate::later::LaterItem {
                        workspace,
                        channel: item.channel.clone(),
                        ts: item.ts.clone(),
                        label,
                        author: title,
                        text,
                        state,
                        due: item.date_due,
                        fired: false,
                        is_todo: false,
                        file: file_meta,
                    };
                }
                let label = fixtures
                    .conversation(&item.channel)
                    .map(|c| fixtures.conversation_label(c))
                    .unwrap_or_else(|| item.channel.to_string());
                let (author, text) = match &item.message {
                    Some(msg) => {
                        if let Some(root) = msg.thread_ts.as_ref().filter(|root| {
                            !root.as_str().is_empty() && **root != item.ts && **root != msg.ts
                        }) {
                            live_thread_roots.push((
                                item.channel.clone(),
                                item.ts.clone(),
                                root.clone(),
                            ));
                        }
                        let author = msg
                            .user
                            .as_ref()
                            .map(|u| fixtures.user_name(u).to_owned())
                            .or_else(|| msg.username.clone())
                            .or_else(|| msg.bot_profile.as_ref().map(|b| b.name.clone()))
                            .unwrap_or_else(|| "Message".to_owned());
                        (author, fixtures.preview(msg))
                    }
                    None => ("Saved message".to_owned(), String::new()),
                };
                crate::later::LaterItem {
                    workspace,
                    channel: item.channel.clone(),
                    ts: item.ts.clone(),
                    label,
                    author,
                    text,
                    state,
                    due: item.date_due,
                    fired: false,
                    is_todo: false,
                    file: None,
                }
            })
            .collect();
        self.later.update(cx, |later, cx| {
            for (channel, ts, root) in live_thread_roots {
                later.set_thread_root(workspace, channel, ts, Some(root));
            }
            later.replace_live(workspace, mapped, cx);
        });
        if workspace == self.workspace {
            self.sync_saved(cx);
        }
    }

    /// Post every Later reminder that came due: system notification plus in-app toast.
    pub(super) fn fire_reminders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let due = self
            .later
            .update(cx, |later, cx| later.take_due(now_secs(), cx));
        if due.is_empty() || !self.preferences.read(cx).settings().notify_reminders {
            return;
        }
        for item in due {
            let title = format!("Reminder: {} in {}", item.author, item.label);
            let tag = if item.is_file() {
                format!("later:{}:{}:file", item.workspace, item.channel)
            } else {
                format!("later:{}:{}:{}", item.workspace, item.channel, item.ts)
            };
            self.post_notification_for_workspace(
                item.workspace,
                &tag,
                &title,
                &item.text,
                window,
                cx,
            );
        }
    }

    /// Remember the window's frame once it has settled after a move or resize, so the next
    /// launch reopens it there, like Slack (live mode; a no-op offline or in full screen).
    pub(super) fn save_window_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        const SETTLE: Duration = Duration::from_millis(500);
        self.window_state_save = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update_in(cx, |app, window, cx| {
                if let Some(state) = window.native_window_state() {
                    app.remember_all_workspaces(&WINDOW_STATE, state.as_slice(), cx);
                }
            });
        });
    }

    /// Compute Slack's window title (Window menu, Mission Control):
    /// "<conversation> (Channel|DM) - <workspace> - N new items - <app>", or the page's name
    /// in place of the conversation while a full-page view Slack titles that way is shown.
    fn compute_window_title(&self) -> String {
        let mut parts = Vec::with_capacity(4);
        let page = match self.page {
            MainPage::Activity => Some("Activity"),
            MainPage::Files => Some("Files"),
            MainPage::Threads => Some("Threads"),
            MainPage::Unreads => Some("Unread Messages"),
            MainPage::Huddles => Some("Huddles"),
            MainPage::Drafts => Some("Drafts & sent"),
            MainPage::Later => Some(if self.later_from_saved {
                "Saved"
            } else {
                "To-dos"
            }),
            MainPage::Compose => Some("New message"),
            MainPage::Search => Some("Search Results"),
            MainPage::Tools => Some("Agents & tools"),
            MainPage::Directory => Some("Home"),
            MainPage::CatchUp => Some("Catch up"),
            MainPage::Channel => None,
        };
        if let Some(page) = page {
            parts.push(page.to_owned());
        } else if let Some(conversation) = self.fixtures.conversation(&self.channel) {
            let kind = match conversation.kind() {
                ConversationKind::Im | ConversationKind::Mpim => "DM",
                ConversationKind::PublicChannel | ConversationKind::PrivateChannel => "Channel",
            };
            let label = self.fixtures.conversation_label(conversation);
            let name = label.strip_prefix("# ").unwrap_or(&label);
            parts.push(format!("{name} ({kind})"));
        }
        let team = self.team();
        if !team.name.is_empty() {
            parts.push(team.name.clone());
        }
        match self.badge {
            Some(1) => parts.push("1 new item".to_owned()),
            Some(n) if n > 1 => parts.push(format!("{n} new items")),
            _ => {}
        }
        parts.push("slackless".to_owned());
        parts.join(" - ")
    }

    /// Update the OS window title immediately when a `&mut Window` is already in scope.
    pub(super) fn sync_window_title_in(&mut self, window: &mut Window) {
        let title = self.compute_window_title();
        if title != self.window_title {
            window.set_window_title(&title);
            self.window_title = title;
        }
    }

    /// Update the OS window title from state-change paths without a `&mut Window` (defers the
    /// window handle update until after the current entity update finishes, avoiding re-entrancy).
    pub(super) fn sync_window_title(&mut self, cx: &mut Context<Self>) {
        let title = self.compute_window_title();
        if title != self.window_title {
            self.window_title = title.clone();
            let handle = self.window_handle;
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| {
                    window.set_window_title(&title);
                });
            });
        }
    }

    /// The rail badge of the workspace in slot `ix`: the shown sidebar's; else its live counts;
    /// else (sample) its parked sidebar's.
    pub(super) fn workspace_badge(&self, ix: usize, cx: &gpui::App) -> WorkspaceBadge {
        let sidebar_badge = |sidebar: &Entity<Sidebar>| {
            let sidebar = sidebar.read(cx);
            WorkspaceBadge {
                mentions: sidebar.badge_count(),
                has_unreads: sidebar.has_any_unreads(),
            }
        };
        if ix == self.workspace {
            return sidebar_badge(&self.sidebar);
        }
        let Some(slot) = self.slots.get(ix) else {
            return WorkspaceBadge::default();
        };
        if !slot.state.counts.is_empty()
            || (slot.activity_unread > 0
                && !slot.parked.as_ref().is_some_and(|p| p.fixtures.sample))
        {
            // Rare read-only fallback when `workspace_badge(&self, ...)` runs before `sync_badge`
            // has cached `slot.state.notify_levels` (e.g. `cross_workspace_summary_text`).
            let loaded_levels =
                if slot.state.notify_levels.is_none() && slot_needs_notify_levels_for_badge(slot) {
                    load_slot_notify_levels(slot)
                } else {
                    None
                };
            return helpers::workspace_badge_from_counts_with(
                &slot.state.counts,
                slot.activity_unread,
                |id, entry| {
                    slot.state.dm_channels.contains(id)
                        || slot
                            .parked
                            .as_ref()
                            .and_then(|parked| parked.fixtures.conversation(id))
                            .is_some_and(|conv| {
                                matches!(conv.kind(), ConversationKind::Im | ConversationKind::Mpim)
                            })
                        || helpers::is_dm_count(entry)
                },
                |id| {
                    let level = match slot.state.notify_levels.as_ref().or(loaded_levels.as_ref()) {
                        Some(levels) => levels.get(id),
                        None => slot
                            .parked
                            .as_ref()
                            .and_then(|parked| parked.fixtures.notify_levels.get(id)),
                    };
                    level == Some(&NotifyLevel::Muted)
                },
            );
        }
        (slot.parked.as_ref())
            .map_or_else(WorkspaceBadge::default, |p| sidebar_badge(&p.views.sidebar))
    }

    /// Hand the total unread count (across every workspace) to the dock badge, and push
    /// per-workspace badges to the workspace switcher rail (`F-CORE-006`).
    pub(super) fn sync_badge(&mut self, cx: &mut Context<Self>) {
        // Eagerly cache authoritative notification levels once per background slot that needs
        // mute filtering, avoiding uncached SQLite locks & JSON parses in `workspace_badge`.
        for &ix in &self.rail {
            if ix != self.workspace
                && let Some(slot) = self.slots.get_mut(ix)
                && slot_needs_notify_levels_for_badge(slot)
            {
                ensure_slot_notify_levels(slot);
            }
        }
        let mut badges = Vec::with_capacity(self.rail.len());
        let mut status_workspaces = Vec::with_capacity(self.rail.len());
        let mut total_dock: u32 = 0;
        let mut any_unreads = false;
        for &ix in &self.rail {
            let badge = self.workspace_badge(ix, cx);
            total_dock = total_dock.saturating_add(badge.mentions);
            any_unreads |= badge.has_unreads;
            let name = self.slots[ix].team.name.clone();
            status_workspaces.push((name, badge.mentions, badge.has_unreads));
            badges.push(badge);
        }
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_workspace_badges(badges, cx));
        let (show_dock_badge, badge_on_unreads, show_menu_bar_icon) = {
            let settings = self.preferences.read(cx).settings();
            (
                settings.show_dock_badge,
                settings.badge_on_unreads,
                settings.show_menu_bar_icon,
            )
        };
        let prev_badge = self.badge;
        self.badge = Some(if show_dock_badge { total_dock } else { 0 });
        if self.badge != prev_badge {
            self.sync_window_title(cx);
        }
        let next_label = if !show_dock_badge {
            None
        } else if total_dock > 0 {
            Some(total_dock.to_string())
        } else if badge_on_unreads && any_unreads {
            Some("\u{2022}".to_owned())
        } else {
            None
        };
        if self.badge_label.as_ref() != Some(&next_label) {
            self.badge_label = Some(next_label.clone());
            self.os.set_badge(next_label.as_deref());
        }
        let status_bar_state = StatusBarState {
            visible: show_menu_bar_icon,
            unread_mentions: total_dock,
            has_unreads: any_unreads,
            dnd_active: self.ws.self_state.paused(),
            workspaces: status_workspaces,
        };
        if self.last_status_bar.as_ref() != Some(&status_bar_state) {
            self.last_status_bar = Some(status_bar_state.clone());
            self.os
                .update_status_bar(Some(include_bytes!("../../../icon.png")), &status_bar_state);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use gpui_kit::base::Root;
    use slackless_core::SharedStore;
    use slackless_core::api::{SavedItem, SavedItemState};
    use slackless_core::auth::Session;
    use slackless_core::store::Store;
    use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};

    use super::{App, CoreBridge};

    #[gpui_kit::gpui::test]
    fn apply_saved_loaded_preserves_thread_roots_for_replies_only(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut store = Store::open_in_memory().expect("in-memory store");
        let team_id = TeamId::from("T0SAVED");
        let ch = ChannelId::from("C0SAVED");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "Saved".into(),
                    domain: "saved".into(),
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
            workspace_url: "https://saved.slack.com".into(),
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
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        let root_ts = Ts::from("1700070000.000100");
        let reply_ts = Ts::from("1700070001.000200");
        let items = vec![
            SavedItem {
                channel: ch.clone(),
                ts: reply_ts.clone(),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: None,
                message: Some(Message {
                    ts: reply_ts.clone(),
                    thread_ts: Some(root_ts.clone()),
                    text: "Saved thread reply".into(),
                    ..Default::default()
                }),
                file: None,
            },
            SavedItem {
                channel: ch.clone(),
                ts: root_ts.clone(),
                state: SavedItemState::InProgress,
                date_due: None,
                date_created: None,
                message: Some(Message {
                    ts: root_ts.clone(),
                    thread_ts: Some(root_ts.clone()),
                    text: "Saved thread root".into(),
                    ..Default::default()
                }),
                file: None,
            },
        ];

        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.apply_saved_loaded(0, &items, cx);
                let later = a.later.read(cx);
                assert_eq!(
                    later.thread_root_for(0, &ch, &reply_ts),
                    Some(root_ts.clone()),
                    "apply_saved_loaded must record thread_ts for saved replies"
                );
                assert_eq!(
                    later.thread_root_for(0, &ch, &root_ts),
                    None,
                    "apply_saved_loaded must not record self-root when thread_ts == ts"
                );
            });
        });
    }

    #[test]
    fn decide_message_notification_channel_mentions_broadcast_replies_and_follow_threads_policy() {
        use slackless_core::NotifyLevel;
        use slackless_core::rules::RuleEvaluation;
        use slackless_core::types::{ConversationKind, MessageSubtype, UsergroupId};
        use std::collections::HashSet;

        use super::{NotificationInput, decide_message_notification};

        let me = UserId::from("U0ME");
        let peer = UserId::from("U0PEER");
        let other = UserId::from("U0OTHER");
        let ch = ChannelId::from("C0ENG");
        let ugs: HashSet<UsergroupId> = [UsergroupId::from("S0ENG")].into_iter().collect();
        let eval = RuleEvaluation::default();

        let mut base_settings = crate::preferences::Settings {
            desktop_notifications: true,
            schedule_enabled: false,
            ..Default::default()
        };
        base_settings.keywords.clear();

        let decide =
            |msg: &Message, level: Option<NotifyLevel>, settings: &crate::preferences::Settings| {
                decide_message_notification(&NotificationInput {
                    self_user: &me,
                    self_usergroups: &ugs,
                    channel: &ch,
                    message: msg,
                    sender: None,
                    kind: Some(ConversationKind::PublicChannel),
                    level,
                    on_screen_active: false,
                    paused: false,
                    focused: false,
                    settings,
                    rule_eval: &eval,
                })
            };

        // 1. `notify_channel_mentions = false` suppresses `<!here>`, `<!channel>`, `<!everyone>`
        //    under Mentions while direct `<@self>` and member usergroup still notify.
        let mut s = base_settings.clone();
        s.notify_level = 1; // Mentions
        s.notify_channel_mentions = false;
        for text in [
            "<!here> standup now",
            "<!channel> release cut",
            "<!everyone> company update",
        ] {
            let msg = Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(peer.clone()),
                text: text.to_owned(),
                ..Default::default()
            };
            assert!(
                !decide(&msg, None, &s).notify,
                "notify_channel_mentions=false must suppress {text}"
            );
        }
        let direct = Message {
            ts: Ts::from("1700000101.000100"),
            user: Some(peer.clone()),
            text: "hey <@U0ME> please check".to_owned(),
            ..Default::default()
        };
        assert!(
            decide(&direct, None, &s).notify,
            "direct <@self> must still notify when notify_channel_mentions=false"
        );
        let subteam = Message {
            ts: Ts::from("1700000102.000100"),
            user: Some(peer.clone()),
            text: "cc <!subteam^S0ENG|@eng>".to_owned(),
            ..Default::default()
        };
        assert!(
            decide(&subteam, None, &s).notify,
            "member usergroup mention must still notify when notify_channel_mentions=false"
        );

        // 2. Both ThreadBroadcast and ReplyBroadcast follow channel-level rules rather than
        //    thread-reply-only suppression (notifying on Everything even for another user's
        //    thread with thread_replies=false, while respecting Mentions / Muted / Nothing).
        for subtype in [
            MessageSubtype::ThreadBroadcast,
            MessageSubtype::ReplyBroadcast,
        ] {
            let bcast = Message {
                ts: Ts::from("1700000200.000100"),
                thread_ts: Some(Ts::from("1700000100.000100")),
                parent_user_id: Some(other.clone()),
                subtype: Some(subtype.clone()),
                user: Some(peer.clone()),
                text: "broadcasting to channel".to_owned(),
                ..Default::default()
            };

            let mut all_no_threads = base_settings.clone();
            all_no_threads.notify_level = 0; // All
            all_no_threads.thread_replies = false;
            assert!(
                decide(&bcast, None, &all_no_threads).notify,
                "{subtype:?} must follow channel Everything policy even when not own thread and thread_replies=false"
            );

            let mut mentions_only = base_settings.clone();
            mentions_only.notify_level = 1; // Mentions
            assert!(
                !decide(&bcast, None, &mentions_only).notify,
                "{subtype:?} without mention must respect channel Mentions policy"
            );

            let mut bcast_mention = bcast.clone();
            bcast_mention.text = "broadcasting <@U0ME>".to_owned();
            assert!(
                decide(&bcast_mention, None, &mentions_only).notify,
                "{subtype:?} with direct mention must notify under Mentions policy"
            );

            assert!(
                !decide(&bcast, Some(NotifyLevel::Muted), &all_no_threads).notify,
                "{subtype:?} must respect Muted channel"
            );

            let mut global_nothing = base_settings.clone();
            global_nothing.notify_level = 2; // Nothing
            assert!(
                !decide(&bcast, None, &global_nothing).notify,
                "{subtype:?} must respect global Nothing policy"
            );
        }

        // 3. `follow_all_threads_channels` must respect global Nothing, channel Muted, and
        //    `thread_replies = false`, while notifying under All/Mentions with `thread_replies = true`.
        let other_reply = Message {
            ts: Ts::from("1700000300.000100"),
            thread_ts: Some(Ts::from("1700000100.000100")),
            parent_user_id: Some(other.clone()),
            user: Some(peer.clone()),
            text: "thread reply on someone else's thread".to_owned(),
            ..Default::default()
        };

        let mut followed = base_settings.clone();
        followed.follow_all_threads_channels = vec![ch.as_str().to_owned()];
        followed.thread_replies = true;

        followed.notify_level = 2; // Nothing
        assert!(
            !decide(&other_reply, None, &followed).notify,
            "follow_all_threads_channels must not bypass global Nothing (notify_level=2)"
        );

        followed.notify_level = 0; // All
        assert!(
            !decide(&other_reply, Some(NotifyLevel::Muted), &followed).notify,
            "follow_all_threads_channels must not bypass Muted channel"
        );

        followed.thread_replies = false;
        assert!(
            !decide(&other_reply, None, &followed).notify,
            "follow_all_threads_channels must respect thread_replies=false"
        );

        followed.thread_replies = true;
        followed.notify_level = 1; // Mentions (Slack default)
        assert!(
            decide(&other_reply, None, &followed).notify,
            "follow_all_threads_channels must notify under Mentions when thread_replies=true"
        );
    }

    #[gpui_kit::gpui::test]
    fn fire_reminders_respects_notify_reminders_and_dnd_and_quiet_hours_for_os_and_toasts(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::later::SaveRequest;
        use gpui_kit::component::WindowExt as _;
        use std::sync::PoisonError;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        let recorder = crate::app::helpers::TestRecordingPlatform::default();
        let notified = recorder.notified.clone();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.os = Rc::new(recorder);
                a.recent_notified_tags.clear();
                let ch = ChannelId::from("C0ENG");
                let past_due = crate::drafts::now_secs().saturating_sub(10);

                // 1. `notify_reminders = false`: consumes due reminder (marks fired) without
                //    posting OS notification or in-app toast; re-enabling does NOT fire it later.
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.desktop_notifications = true;
                    s.schedule_enabled = false;
                    s.mute_sounds = true;
                    s.notify_reminders = false;
                    prefs.load_settings(s, window, cx);
                });
                a.later.update(cx, |later, cx| {
                    later.save(
                        SaveRequest {
                            channel: ch.clone(),
                            ts: Ts::from("1700080001.000100"),
                            author: "Alice".into(),
                            text: "Suppressed reminder".into(),
                            saved: true,
                            due: Some(past_due),
                        },
                        0,
                        "#engineering".into(),
                        cx,
                    );
                });
                let toasts_before = window.notifications(cx).len();
                a.fire_reminders(window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    0,
                    "notify_reminders=false must suppress OS notification"
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before,
                    "notify_reminders=false must suppress in-app toast"
                );
                // Re-enabling notify_reminders must not re-fire the already-consumed reminder.
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.notify_reminders = true;
                    prefs.load_settings(s, window, cx);
                });
                a.fire_reminders(window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    0,
                    "consumed reminder must not fire retroactively after re-enabling notify_reminders"
                );
                assert_eq!(window.notifications(cx).len(), toasts_before);

                // 2. DND suppresses both OS notification and in-app toast for due reminders.
                a.ws.self_state.paused_until = Some(i64::MAX);
                a.later.update(cx, |later, cx| {
                    later.save(
                        SaveRequest {
                            channel: ch.clone(),
                            ts: Ts::from("1700080002.000100"),
                            author: "Bob".into(),
                            text: "DND reminder".into(),
                            saved: true,
                            due: Some(past_due),
                        },
                        0,
                        "#engineering".into(),
                        cx,
                    );
                });
                a.fire_reminders(window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    0,
                    "DND must suppress reminder OS notification"
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before,
                    "DND must suppress reminder in-app toast"
                );
                a.ws.self_state.paused_until = None;

                // 3. Quiet hours suppress both OS notification and in-app toast for due reminders.
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.schedule_enabled = true;
                    s.schedule_days = 2; // Custom days
                    s.schedule_custom_days = [false; 7];
                    prefs.load_settings(s, window, cx);
                });
                a.later.update(cx, |later, cx| {
                    later.save(
                        SaveRequest {
                            channel: ch.clone(),
                            ts: Ts::from("1700080003.000100"),
                            author: "Cara".into(),
                            text: "Quiet hours reminder".into(),
                            saved: true,
                            due: Some(past_due),
                        },
                        0,
                        "#engineering".into(),
                        cx,
                    );
                });
                a.fire_reminders(window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    0,
                    "quiet hours must suppress reminder OS notification"
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before,
                    "quiet hours must suppress reminder in-app toast"
                );

                // 4. When allowed, due reminder posts BOTH OS notification and in-app toast.
                a.preferences.update(cx, |prefs, cx| {
                    let mut s = prefs.settings().clone();
                    s.schedule_enabled = false;
                    prefs.load_settings(s, window, cx);
                });
                a.later.update(cx, |later, cx| {
                    later.save(
                        SaveRequest {
                            channel: ch,
                            ts: Ts::from("1700080004.000100"),
                            author: "Dana".into(),
                            text: "Allowed reminder".into(),
                            saved: true,
                            due: Some(past_due),
                        },
                        0,
                        "#engineering".into(),
                        cx,
                    );
                });
                a.fire_reminders(window, cx);
                assert_eq!(
                    notified.lock().unwrap_or_else(PoisonError::into_inner).len(),
                    1,
                    "allowed reminder must deliver OS notification"
                );
                assert_eq!(
                    window.notifications(cx).len(),
                    toasts_before + 1,
                    "allowed reminder must show in-app toast"
                );
            });
        });
    }
}
