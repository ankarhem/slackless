//! Per-workspace view construction (`build_workspace`) and event wiring (`subscribe_workspace`).

use super::*;

/// Build the views of `team`'s workspace from its fixtures, opened on `channel` (the rail
/// highlights its tile once it is shown: [`App::sync_rail`]).
pub(super) fn build_workspace(
    fixtures: &Arc<Fixtures>,
    team: &Team,
    archive: Option<SharedStore>,
    channel: &ChannelId,
    window: &mut Window,
    cx: &mut gpui::App,
) -> WorkspaceViews {
    let sidebar = Sidebar::new(fixtures.clone(), channel.clone(), window, cx);
    let messages = MessageList::new(fixtures.clone(), channel.clone(), window, cx);
    let thread = ThreadPanel::new(fixtures.clone(), window, cx);
    let results = SearchView::new(fixtures.clone(), archive, cx);
    let ws_id = team.id.clone();
    results.update(cx, |view, cx| view.set_workspace(ws_id, cx));
    let browser = ChannelBrowser::new(fixtures.clone(), window, cx);
    let huddle_map: HashMap<ChannelId, Vec<slackless_core::types::UserId>> =
        huddle_state::fixture_huddle(fixtures)
            .map(|h| (h.channel, h.participants))
            .into_iter()
            .collect();
    sidebar.update(cx, |sidebar, cx| sidebar.set_huddles(huddle_map, cx));
    let profile = ProfilePanel::new(fixtures.clone(), cx);
    let switcher = QuickSwitcher::new(fixtures.clone(), window, cx);
    WorkspaceViews {
        sidebar,
        messages,
        thread,
        results,
        browser,
        profile,
        switcher,
    }
}

/// The root's subscriptions to one workspace's views. Handlers always act on the shown
/// workspace's fields; parked views are not rendered, so they emit nothing.
pub(super) fn subscribe_workspace(
    views: &WorkspaceViews,
    window: &mut Window,
    cx: &mut Context<App>,
) -> Vec<Subscription> {
    let weak_suggest = cx.weak_entity();
    let weak_workflow = cx.weak_entity();
    let weak_call = cx.weak_entity();
    views.thread.update(cx, |thread, _| {
        thread.set_block_suggestions_handler(Rc::new(move |req, cx| {
            let _ = weak_suggest.update(cx, |this, cx| {
                if this.fixtures.sample {
                    let options =
                        crate::app::dialogs::sample_external_suggestions(&req.request.value);
                    this.thread.update(cx, |panel, cx| {
                        panel.set_block_suggestions(req.request.key.clone(), options, cx);
                    });
                } else if let Some(legacy) = &req.request.legacy_attachment {
                    this.bridge.send(CollabCommand::AttachmentSuggestions {
                        key: format!("thread-{}", req.request.key),
                        service_id: req.bot.clone(),
                        payload: slackless_core::api::AttachmentSuggestionPayload {
                            channel: req.channel.clone(),
                            message_ts: req.message_ts.clone(),
                            attachment_id: legacy.attachment_id.clone(),
                            callback_id: legacy.callback_id.clone(),
                            is_ephemeral: req.is_ephemeral,
                            name: req.request.action_id.clone(),
                            value: req.request.value.clone(),
                        },
                    });
                } else {
                    let team = req.team.clone().unwrap_or_else(|| this.workspace_team_id());
                    this.bridge.send(CollabCommand::BlockSuggestions {
                        key: format!("thread-{}", req.request.key),
                        bot: req.bot.clone(),
                        app_id: req.app_id.clone(),
                        team,
                        action_id: req.request.action_id.clone(),
                        block_id: req.request.block_id.clone(),
                        value: req.request.value.clone(),
                        container: slackless_core::api::ActionContainer {
                            channel: req.channel.clone(),
                            message_ts: req.message_ts.clone(),
                            attachment_id: req.request.attachment,
                            is_ephemeral: req.is_ephemeral,
                            view_id: None,
                        },
                    });
                }
            });
        }));
        thread.set_workflow_details_handler(Rc::new(move |req, window, cx| {
            let _ = weak_workflow.update(cx, |this, cx| {
                this.open_workflow_details(req, window, cx);
            });
        }));
        thread.set_call_refresh_handler(Rc::new(move |call_id, cx| {
            let _ = weak_call.update(cx, |this, _| {
                if !this.fixtures.sample {
                    this.bridge.send(CollabCommand::FetchCallInfo { call_id });
                }
            });
        }));
    });
    let subscriptions = vec![
        cx.subscribe_in(
            &views.sidebar,
            window,
            |this: &mut App, _, event: &SidebarEvent, window, cx| match event {
                SidebarEvent::SelectConversation(channel) => this.select(channel.clone(), cx),
                SidebarEvent::PrefetchConversation(channel) => {
                    this.prefetch_conversation(channel.clone(), cx);
                }
                SidebarEvent::BrowseChannels => this.open_browser(window, cx),
                SidebarEvent::CreateChannel => this.open_create_channel(window, cx),
                SidebarEvent::SwitchWorkspace(position) => {
                    this.switch_workspace_at(*position, window, cx);
                }
                SidebarEvent::ReorderWorkspace { from, to } => {
                    this.reorder_workspace(*from, *to, cx);
                }
                SidebarEvent::OpenInNewWindow(channel) => {
                    this.pop_out_conversation(channel.clone(), window, cx)
                }
                SidebarEvent::SectionPrefsChanged => {
                    let prefs = this.sidebar.read(cx).export_section_prefs();
                    if let Some(write) = this.bridge.remember(&SECTION_PREFS, &prefs) {
                        cx.background_executor().spawn(write).detach();
                    }
                }
                SidebarEvent::OpenDrafts => this.open_drafts(cx),
                SidebarEvent::OpenLater => this.open_later(cx),
                SidebarEvent::OpenSaved => this.open_saved(cx),
                SidebarEvent::OpenThreads => this.open_threads(cx),
                SidebarEvent::OpenUnreads => this.open_unreads(window, cx),
                SidebarEvent::OpenCatchUp => this.open_catchup(window, cx),
                SidebarEvent::OpenActivity => this.open_activity(window, cx),
                SidebarEvent::LeftActivity => {
                    if matches!(
                        this.page,
                        MainPage::Activity | MainPage::Files | MainPage::Later | MainPage::Tools
                    ) {
                        this.clear_activity_split(cx);
                        this.page = MainPage::Channel;
                        this.sidebar.update(cx, |s, cx| s.set_home_page(None, cx));
                        this.sync_window_title(cx);
                    }
                    cx.notify();
                }
                SidebarEvent::OpenFiles => this.open_files(cx),
                SidebarEvent::OpenTools => this.open_tools(cx),
                SidebarEvent::OpenAdmin => this.open_admin(window, cx),
                SidebarEvent::OpenCleanupChannels => this.open_inactive_channels_dialog(window, cx),
                SidebarEvent::ShowFilesSection(section) => this
                    .files_page
                    .update(cx, |page, cx| page.show_section(*section, window, cx)),
                SidebarEvent::OpenHuddles => this.open_huddles(cx),
                SidebarEvent::OpenDirectories => this.open_directory(cx),
                SidebarEvent::OpenCompose => this.open_compose("", window, cx),
                SidebarEvent::CreateSection { name } => this.create_section(name.clone(), cx),
                SidebarEvent::CreateSectionWithChannel { name, channel } => {
                    if this.fixtures.sample {
                        this.sidebar.update(cx, |sidebar, cx| {
                            sidebar.add_section_with_channel(name.clone(), channel.clone(), cx)
                        });
                    } else {
                        this.bridge.send(ChannelCommand::CreateSectionWithChannel {
                            name: name.clone(),
                            channel: channel.clone(),
                        });
                    }
                }
                SidebarEvent::RenameSection { section, name } => {
                    if this.fixtures.sample {
                        this.sidebar.update(cx, |sidebar, cx| {
                            sidebar.rename_section_local(section, name, cx)
                        });
                    } else {
                        this.bridge.send(ChannelCommand::RenameSection {
                            section: section.clone(),
                            name: name.clone(),
                        });
                    }
                }
                SidebarEvent::DeleteSection { section } => {
                    if this.fixtures.sample {
                        this.sidebar
                            .update(cx, |sidebar, cx| sidebar.delete_section_local(section, cx));
                    } else {
                        this.bridge.send(ChannelCommand::DeleteSection {
                            section: section.clone(),
                        });
                    }
                }
                SidebarEvent::MoveChannel { channel, from, to } => {
                    this.bridge.send(ChannelCommand::MoveChannel {
                        channel: channel.clone(),
                        from: from.clone(),
                        to: to.clone(),
                    });
                }
                SidebarEvent::SetStarred { channel, starred } => {
                    this.bridge.send(ChannelCommand::SetStarred {
                        channel: channel.clone(),
                        starred: *starred,
                    });
                }
                SidebarEvent::MarkRead { channel, ts } => {
                    this.mark_read(channel, ts.clone(), cx);
                }
                SidebarEvent::SetNotifyLevel { channel, level } => {
                    this.bridge.send(ChannelCommand::SetNotifyLevel {
                        channel: channel.clone(),
                        level: *level,
                    });
                }
                SidebarEvent::OpenChannelDetails(channel) => {
                    this.open_channel_details(
                        channel,
                        channel_details::DetailsTab::About,
                        window,
                        cx,
                    );
                }
                SidebarEvent::LeaveChannel(channel) => {
                    this.leave(channel.clone(), window, cx);
                }
                SidebarEvent::ToggleFocus => this.toggle_focus(window, cx),
                SidebarEvent::FocusDuration(preset) => {
                    this.set_focus(Some(*preset), cx);
                    this.apply_preferences(window, cx);
                }
                SidebarEvent::OpenUserMenu => {
                    this.user_menu_open = !this.user_menu_open;
                    if !this.user_menu_open {
                        this.user_menu.update(cx, |menu, cx| menu.closed(cx));
                    }
                    cx.notify();
                }
            },
        ),
        // Leave rail-owned full-column pages (`Files`, `To-dos`, `Agents & tools`) whenever the
        // active sidebar switches its rail destination to `Home` or `DMs`.
        cx.observe(&views.sidebar, |this: &mut App, sidebar, cx| {
            if sidebar != this.sidebar {
                return;
            }
            let nav = sidebar.read(cx).active_nav();
            let left_rail_page = match this.page {
                MainPage::Files => nav != NavItem::Files,
                MainPage::Tools => nav != NavItem::Agents,
                MainPage::Later if !this.later_from_saved => nav != NavItem::Todos,
                _ => false,
            };
            if left_rail_page {
                this.page = MainPage::Channel;
                this.sync_window_title(cx);
                cx.notify();
            }
        }),
        cx.subscribe_in(
            &views.results,
            window,
            |this: &mut App, _, event: &crate::search::SearchLinkEvent, window, cx| {
                this.open_link(event.0.clone(), window, cx);
            },
        ),
        cx.subscribe_in(
            &views.results,
            window,
            |this: &mut App, _, event: &SearchEvent, window, cx| match event {
                SearchEvent::Close => {
                    if this.page == MainPage::Search {
                        this.close_full_column_views(cx);
                        this.sync_window_title(cx);
                    }
                    cx.notify();
                }
                SearchEvent::Open {
                    channel,
                    thread_ts,
                    ts,
                } => {
                    this.select(channel.clone(), cx);
                    if let Some(root) = thread_ts
                        .as_ref()
                        .filter(|root| !root.as_str().is_empty() && *root != ts)
                    {
                        this.messages.update(cx, |list, cx| list.reveal(root, cx));
                        this.open_thread(channel.clone(), root.clone(), cx);
                        if !ts.as_str().is_empty() {
                            this.thread
                                .update(cx, |panel, cx| panel.reveal(ts.clone(), cx));
                        }
                    } else {
                        this.messages.update(cx, |list, cx| list.reveal(ts, cx));
                    }
                }
                SearchEvent::OpenInWorkspace {
                    workspace,
                    channel,
                    thread_ts,
                    ts,
                } => {
                    if let Some(root) = thread_ts
                        .as_ref()
                        .filter(|root| !root.as_str().is_empty() && *root != ts)
                    {
                        if let Some(idx) = this.workspace_index_for(workspace) {
                            if idx != this.workspace {
                                this.switch_workspace(idx, window, cx);
                            }
                            this.select(channel.clone(), cx);
                            this.messages.update(cx, |list, cx| list.reveal(root, cx));
                            this.open_thread(channel.clone(), root.clone(), cx);
                            if !ts.as_str().is_empty() {
                                this.thread
                                    .update(cx, |panel, cx| panel.reveal(ts.clone(), cx));
                            }
                        } else {
                            notify(
                                "Workspace not loaded",
                                format!(
                                    "Workspace {} is archived on disk but not currently signed in.",
                                    workspace
                                ),
                                window,
                                cx,
                            );
                        }
                    } else {
                        this.open_message_in_workspace(
                            workspace,
                            channel.clone(),
                            ts.clone(),
                            window,
                            cx,
                        );
                    }
                }
                SearchEvent::OpenChannel(channel) => {
                    this.select(channel.clone(), cx);
                }
                SearchEvent::OpenProfile(user) => {
                    this.open_profile(user.clone(), cx);
                }
                SearchEvent::OpenTranscript {
                    call_id,
                    channel,
                    highlight_segment_id,
                    highlight_query,
                } => {
                    this.open_huddle_transcript(
                        call_id.clone(),
                        channel.clone(),
                        *highlight_segment_id,
                        highlight_query.clone(),
                        window,
                        cx,
                    );
                }
                SearchEvent::OpenTranscriptInWorkspace {
                    workspace,
                    call_id,
                    channel,
                    highlight_segment_id,
                    highlight_query,
                } => {
                    if let Some(idx) = this.workspace_index_for(workspace) {
                        if idx != this.workspace {
                            this.switch_workspace(idx, window, cx);
                        }
                        this.open_huddle_transcript(
                            call_id.clone(),
                            channel.clone(),
                            *highlight_segment_id,
                            highlight_query.clone(),
                            window,
                            cx,
                        );
                    } else {
                        notify(
                            "Workspace not loaded",
                            format!(
                                "Sign in to workspace {} to open its huddle transcript.",
                                workspace
                            ),
                            window,
                            cx,
                        );
                    }
                }
                SearchEvent::RemoteMessages { query, sort, page } => {
                    this.bridge.send(CollabCommand::SearchRemoteMessages {
                        query: query.clone(),
                        sort: *sort,
                        page: *page,
                    });
                }
                SearchEvent::RemoteFiles { query, sort, page } => {
                    this.bridge.send(CollabCommand::SearchRemoteFiles {
                        query: query.clone(),
                        sort: *sort,
                        page: *page,
                    });
                }
                SearchEvent::MessageAction {
                    channel,
                    message,
                    action,
                } => {
                    let thread_ts = message
                        .thread_ts
                        .as_ref()
                        .filter(|root| !root.as_str().is_empty() && **root != message.ts)
                        .cloned();
                    this.handle_message_action(
                        MessageTarget {
                            surface: MessageSurface::Search,
                            channel: channel.clone(),
                            thread_ts,
                        },
                        (**message).clone(),
                        action.clone(),
                        window,
                        cx,
                    );
                }
            },
        ),
        cx.subscribe_in(
            &views.browser,
            window,
            |this: &mut App, _, event: &ChannelBrowserEvent, window, cx| {
                let channel = match event {
                    ChannelBrowserEvent::Join(channel) => {
                        if !this.fixtures.sample {
                            this.bridge
                                .send(ChannelCommand::JoinConversation(channel.clone()));
                        }
                        if let Some(joined) = this.fixtures.conversation(channel).cloned() {
                            this.sidebar
                                .update(cx, |sidebar, cx| sidebar.add_channel(joined, cx));
                        }
                        channel
                    }
                    ChannelBrowserEvent::Open(channel) => channel,
                };
                if let Some((ActiveModal::Browser, id)) = this.active_modal {
                    this.active_modal = None;
                    window.close_dialog_by_id(id, cx);
                }
                this.select(channel.clone(), cx);
            },
        ),
        cx.subscribe_in(
            &views.messages,
            window,
            |this: &mut App, _, event: &MessageListEvent, window, cx| match event {
                MessageListEvent::OpenThread { channel, thread_ts } => {
                    this.open_thread(channel.clone(), thread_ts.clone(), cx);
                }
                MessageListEvent::Later(request) => {
                    if request.saved {
                        let root = this
                            .messages
                            .read(cx)
                            .message_by_ts(&request.channel, &request.ts, cx)
                            .and_then(|m| m.thread_ts)
                            .or_else(|| {
                                this.fixtures
                                    .messages
                                    .get(&request.channel)
                                    .and_then(|list| list.iter().find(|m| m.ts == request.ts))
                                    .and_then(|m| m.thread_ts.clone())
                            });
                        let ws = this.workspace;
                        this.later.update(cx, |later, _| {
                            later.set_thread_root(
                                ws,
                                request.channel.clone(),
                                request.ts.clone(),
                                root,
                            );
                        });
                    }
                    this.save_for_later(request, cx);
                }
                MessageListEvent::Changed { channel, change } => {
                    this.post_change_in(channel, change, window, cx);
                    if let MessageChange::MarkUnread { ts } = change {
                        this.apply_local_mark_unread(channel, ts.clone(), cx);
                    }
                }
                MessageListEvent::OpenProfile(user) => this.open_profile(user.clone(), cx),
                MessageListEvent::OpenLink(target) => this.open_link(target.clone(), window, cx),
                MessageListEvent::OpenImage {
                    channel,
                    images,
                    index,
                } => this.open_image_viewer(channel.clone(), images.clone(), *index, window, cx),
                MessageListEvent::Forward(link) => this.open_compose(link, window, cx),
                MessageListEvent::JoinHuddle(channel) => {
                    if this.channel != *channel {
                        this.select(channel.clone(), cx);
                    }
                    this.start_huddle(window, cx);
                }
                MessageListEvent::ViewHistory { channel, ts } => {
                    this.open_revision_history(channel.clone(), ts.clone(), window, cx)
                }
                MessageListEvent::AddToList { channel, ts } => {
                    this.open_add_to_list_dialog(channel.clone(), ts.clone(), window, cx)
                }
                MessageListEvent::NeedHistorySince {
                    channel,
                    since,
                    jump,
                } => {
                    this.load_since(channel, *since, *jump, true, None, window, cx);
                }
                MessageListEvent::NeedOlder {
                    channel,
                    before,
                    detached_gen,
                } => {
                    this.load_older(channel, before.clone(), *detached_gen, cx);
                }
                MessageListEvent::NeedNewer {
                    channel,
                    after,
                    source,
                    generation,
                } => {
                    this.load_newer(channel, after.clone(), *source, *generation, cx);
                }
                MessageListEvent::CancelJump { channel } => {
                    if this
                        .pending_remote_jump
                        .as_ref()
                        .is_some_and(|pending| pending.channel == *channel)
                    {
                        this.pending_remote_jump = None;
                    }
                    this.bridge
                        .send(ChannelCommand::CancelHistoryJump(channel.clone()));
                }
                MessageListEvent::PickReaction {
                    channel,
                    ts,
                    position,
                } => {
                    let target = PickerTarget::Message {
                        channel: channel.clone(),
                        ts: ts.clone(),
                    };
                    this.open_picker(target, *position, window, cx);
                }
                MessageListEvent::PickEditEmoji(position) => {
                    this.open_picker(PickerTarget::MessageEdit, *position, window, cx);
                }
                MessageListEvent::BlockSuggestions {
                    channel,
                    message_ts,
                    bot,
                    app_id,
                    team,
                    is_ephemeral,
                    request,
                } => {
                    if this.fixtures.sample {
                        let options =
                            crate::app::dialogs::sample_external_suggestions(&request.value);
                        this.messages.update(cx, |list, cx| {
                            list.set_block_suggestions(request.key.clone(), options, cx);
                        });
                    } else if let Some(legacy) = &request.legacy_attachment {
                        this.bridge.send(CollabCommand::AttachmentSuggestions {
                            key: request.key.clone(),
                            service_id: bot.clone(),
                            payload: slackless_core::api::AttachmentSuggestionPayload {
                                channel: channel.clone(),
                                message_ts: message_ts.clone(),
                                attachment_id: legacy.attachment_id.clone(),
                                callback_id: legacy.callback_id.clone(),
                                is_ephemeral: *is_ephemeral,
                                name: request.action_id.clone(),
                                value: request.value.clone(),
                            },
                        });
                    } else {
                        let team = team.clone().unwrap_or_else(|| this.workspace_team_id());
                        this.bridge.send(CollabCommand::BlockSuggestions {
                            key: request.key.clone(),
                            bot: bot.clone(),
                            app_id: app_id.clone(),
                            team,
                            action_id: request.action_id.clone(),
                            block_id: request.block_id.clone(),
                            value: request.value.clone(),
                            container: slackless_core::api::ActionContainer {
                                channel: channel.clone(),
                                message_ts: message_ts.clone(),
                                attachment_id: request.attachment,
                                is_ephemeral: *is_ephemeral,
                                view_id: None,
                            },
                        });
                    }
                }
                MessageListEvent::WorkflowDetails(req) => {
                    this.open_workflow_details(req.clone(), window, cx);
                }
                MessageListEvent::RefreshCallInfo { call_id } => {
                    if !this.fixtures.sample {
                        this.bridge.send(CollabCommand::FetchCallInfo {
                            call_id: call_id.clone(),
                        });
                    }
                }
            },
        ),
        cx.subscribe_in(
            &views.thread,
            window,
            |this: &mut App, thread, event: &ThreadPanelEvent, window, cx| match event {
                ThreadPanelEvent::PickReaction { ts, position } => {
                    let target = PickerTarget::ThreadMessage(ts.clone());
                    this.open_picker(target, *position, window, cx);
                }
                ThreadPanelEvent::PickEmoji(position) => {
                    this.open_picker(PickerTarget::ThreadComposer, *position, window, cx);
                }
                ThreadPanelEvent::PickGif(position) => {
                    this.open_picker_tab(
                        PickerTarget::ThreadComposer,
                        *position,
                        PickerTab::Gifs,
                        window,
                        cx,
                    );
                }
                ThreadPanelEvent::PickEditEmoji(position) => {
                    this.open_picker(PickerTarget::ThreadEdit, *position, window, cx);
                }
                ThreadPanelEvent::Close => {
                    if *thread == this.thread
                        && let Some((channel, thread_ts, text)) =
                            this.thread.update(cx, |panel, cx| panel.save_draft(cx))
                    {
                        this.sync_thread_draft(channel, thread_ts, text);
                    }
                    if this.activity_split_thread_open() {
                        this.close_activity_split_in(window, cx);
                    } else {
                        this.close_thread(cx);
                        cx.notify();
                    }
                }
                ThreadPanelEvent::OpenProfile(user) => this.open_profile(user.clone(), cx),
                ThreadPanelEvent::Typing => {
                    if let Some((channel, ts)) = this.thread.read(cx).open_thread() {
                        this.bridge.send(MessagingCommand::Typing {
                            channel,
                            thread_ts: Some(ts),
                        });
                    }
                }
                ThreadPanelEvent::OpenLink(target) => this.open_link(target.clone(), window, cx),
                ThreadPanelEvent::OpenImage {
                    channel,
                    images,
                    index,
                } => this.open_image_viewer(channel.clone(), images.clone(), *index, window, cx),
                ThreadPanelEvent::Forward(link) => this.open_compose(link, window, cx),
                ThreadPanelEvent::ViewHistory { channel, ts } => {
                    this.open_revision_history(channel.clone(), ts.clone(), window, cx)
                }
                ThreadPanelEvent::AddToList { channel, ts } => {
                    this.open_add_to_list_dialog(channel.clone(), ts.clone(), window, cx)
                }
                ThreadPanelEvent::Export {
                    channel,
                    thread_ts,
                    markdown,
                } => {
                    this.export_thread_transcript(
                        channel.clone(),
                        thread_ts.clone(),
                        *markdown,
                        window,
                        cx,
                    );
                }
                ThreadPanelEvent::Summarize { channel, thread_ts } => {
                    this.open_summary_for_thread(channel.clone(), thread_ts.clone(), window, cx);
                }
                ThreadPanelEvent::SendToChannel {
                    channel,
                    thread_ts,
                    content,
                } => {
                    let msg = messaging::OutgoingMessage {
                        workspace: this.workspace,
                        channel: channel.clone(),
                        thread_ts: Some(thread_ts.clone()),
                        broadcast: true,
                        content: content.clone(),
                        files: None,
                        origin: messaging::OutgoingOrigin::External,
                    };
                    if this.submit(msg, window, cx) {
                        window.push_notification("Sent reply to channel", cx);
                    }
                }
                ThreadPanelEvent::JoinHuddle(channel) => {
                    this.start_huddle_in(channel.clone(), window, cx);
                }
                ThreadPanelEvent::Reply {
                    channel,
                    thread_ts,
                    content,
                    broadcast,
                } => {
                    this.submit(
                        messaging::OutgoingMessage {
                            workspace: this.workspace,
                            channel: channel.clone(),
                            thread_ts: Some(thread_ts.clone()),
                            broadcast: *broadcast,
                            content: content.clone(),
                            files: None,
                            origin: messaging::OutgoingOrigin::ThreadPanel,
                        },
                        window,
                        cx,
                    );
                }
                ThreadPanelEvent::ReplyWithFiles {
                    channel,
                    thread_ts,
                    content,
                    files,
                    broadcast,
                } => {
                    this.upload_files_from(
                        channel.clone(),
                        Some(thread_ts.clone()),
                        *broadcast,
                        content.clone(),
                        files.clone(),
                        messaging::OutgoingOrigin::ThreadPanel,
                        window,
                        cx,
                    );
                }
                ThreadPanelEvent::SlashCommand(invocation) => {
                    let thread = this.thread.read(cx).open_thread();
                    this.run_slash(invocation, thread, window, cx)
                }
                ThreadPanelEvent::Schedule {
                    channel,
                    thread_ts,
                    text,
                    when,
                } => {
                    this.schedule_at(
                        messaging::ScheduleSpec {
                            channel: channel.clone(),
                            thread_ts: Some(thread_ts.clone()),
                            text: text.clone(),
                            post_at: when.at(now_secs()),
                            when_label: when.label().to_lowercase(),
                        },
                        window,
                        cx,
                    );
                }
                ThreadPanelEvent::ScheduleCustom {
                    channel,
                    thread_ts,
                    text,
                } => {
                    this.open_custom_schedule(
                        channel.clone(),
                        Some(thread_ts.clone()),
                        text.clone(),
                        window,
                        cx,
                    );
                }
                ThreadPanelEvent::PopOut { channel, thread_ts } => {
                    this.pop_out_thread(channel.clone(), thread_ts.clone(), window, cx);
                }
                ThreadPanelEvent::Later(request) => {
                    if request.saved {
                        let root = this
                            .thread
                            .read(cx)
                            .open_thread()
                            .filter(|(ch, _)| *ch == request.channel)
                            .map(|(_, root_ts)| root_ts)
                            .or_else(|| {
                                this.messages
                                    .read(cx)
                                    .message_by_ts(&request.channel, &request.ts, cx)
                                    .and_then(|m| m.thread_ts)
                            });
                        let ws = this.workspace;
                        this.later.update(cx, |later, _| {
                            later.set_thread_root(
                                ws,
                                request.channel.clone(),
                                request.ts.clone(),
                                root,
                            );
                        });
                    }
                    this.save_for_later(request, cx);
                }
                ThreadPanelEvent::Changed { channel, change } => {
                    this.post_change_in(channel, change, window, cx);
                }
                ThreadPanelEvent::SetSubscribed {
                    channel,
                    thread_ts,
                    last_read,
                    subscribed,
                } => this.bridge.send(MessagingCommand::SetThreadSubscribed {
                    channel: channel.clone(),
                    thread_ts: thread_ts.clone(),
                    last_read: last_read.clone(),
                    subscribed: *subscribed,
                }),
                ThreadPanelEvent::MarkThreadRead {
                    channel,
                    thread_ts,
                    ts,
                } => {
                    this.mark_thread_unread(channel.clone(), thread_ts.clone(), ts.clone(), cx);
                }
                ThreadPanelEvent::RetryOutbox(id) => {
                    this.bridge.send(MessagingCommand::RetryOutboxItem(*id));
                }
                ThreadPanelEvent::DiscardOutbox(id) => {
                    this.bridge.send(MessagingCommand::DiscardOutboxItem(*id));
                }
                ThreadPanelEvent::SyncDraft {
                    channel,
                    thread_ts,
                    text,
                } => {
                    if *thread == this.thread {
                        this.sync_thread_draft(channel.clone(), thread_ts.clone(), text.clone());
                    }
                }
            },
        ),
        cx.subscribe_in(
            &views.profile,
            window,
            |this: &mut App, _, event: &ProfileEvent, window, cx| match event {
                // Slack's close shuts the whole pane, the thread under the profile too — unless
                // the thread lives in the Activity split rather than the right-hand flexpane.
                ProfileEvent::Close => {
                    let was_over_thread =
                        matches!(this.right_pane, RightPane::Profile { over_thread: true });
                    this.set_right_pane(RightPane::None, cx);
                    if was_over_thread || !this.activity_split_thread_open() {
                        this.close_thread(cx);
                    }
                    cx.notify();
                }
                ProfileEvent::Back => {
                    if !this.activity_split_thread_open()
                        && matches!(this.right_pane, RightPane::Profile { over_thread: true })
                        && let Some((ch, ts)) = this.thread.read(cx).open_thread()
                        && (ch == this.channel || this.page == MainPage::Unreads)
                    {
                        this.set_right_pane(RightPane::Thread, cx);
                        this.load_thread(&ch, &ts, cx);
                    } else {
                        this.set_right_pane(RightPane::None, cx);
                    }
                    cx.notify();
                }
                ProfileEvent::Message(user) => {
                    this.message_user(user, window, cx);
                }
                ProfileEvent::EditStatus => this.open_status_picker(window, cx),
                ProfileEvent::EditProfile => this.open_profile_editor(window, cx),
            },
        ),
        cx.subscribe_in(
            &views.switcher,
            window,
            |this: &mut App, _, event: &SwitcherEvent, window, cx| match event {
                SwitcherEvent::Open(channel) => {
                    if let Some((ActiveModal::Switcher, id)) = this.active_modal {
                        this.active_modal = None;
                        window.close_dialog_by_id(id, cx);
                    }
                    this.select(channel.clone(), cx);
                    this.focus.focus(window, cx);
                }
                SwitcherEvent::OpenRemoteChannel(conv) => {
                    if let Some((ActiveModal::Switcher, id)) = this.active_modal {
                        this.active_modal = None;
                        window.close_dialog_by_id(id, cx);
                    }
                    // The core's `conversations.info` (asked by `select`'s `OpenConversation`)
                    // stores the channel and its `Conversations` event lists it in the sidebar;
                    // the UI thread never writes to the core's store.
                    this.select(conv.id.clone(), cx);
                    this.focus.focus(window, cx);
                }
                SwitcherEvent::OpenUser(user) => {
                    if let Some((ActiveModal::Switcher, id)) = this.active_modal {
                        this.active_modal = None;
                        window.close_dialog_by_id(id, cx);
                    }
                    this.message_user(user, window, cx);
                    this.focus.focus(window, cx);
                }
                SwitcherEvent::Close => {
                    if let Some((ActiveModal::Switcher, id)) = this.active_modal {
                        this.active_modal = None;
                        window.close_dialog_by_id(id, cx);
                    }
                }
                SwitcherEvent::SearchRemote(query) => {
                    this.bridge.send(CollabCommand::QuickSwitchSearch {
                        query: query.clone(),
                    });
                }
                SwitcherEvent::Prefetch(channel) => {
                    this.prefetch_conversation(channel.clone(), cx);
                }
            },
        ),
    ];
    subscriptions
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Mutex;

    use gpui_kit::base::Root;
    use slackless_core::auth::Session;
    use slackless_core::store::Store;
    use slackless_core::types::{TeamId, User};

    use super::*;

    #[::gpui::test]
    fn channel_browser_join_sends_join_conversation_command_in_live_mode(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let team_id = TeamId::from("T0JOIN");
        let joined_ch = ChannelId::from("C0GEN");
        let unjoined_ch = ChannelId::from("C0BROWSE");
        let mut store = Store::open_in_memory().expect("in-memory store");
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
                    id: joined_ch.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("upsert joined channel");
        store
            .upsert_conversation(
                &team_id,
                &Conversation {
                    id: unjoined_ch.clone(),
                    name: Some("random".into()),
                    is_channel: true,
                    is_member: false,
                    ..Default::default()
                },
            )
            .expect("upsert unjoined channel");
        store
            .upsert_users(
                &team_id,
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
            team_id,
            user_id: UserId::from("U0ME"),
            workspace_url: "https://joinco.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        let (bridge, core) = cx.update(|cx| CoreBridge::test_harness(session, shared, cx));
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
        let _ = core.drain_commands();

        vcx.update(|_, cx| {
            let browser = app.read(cx).browser.clone();
            browser.update(cx, |_, cx| {
                cx.emit(ChannelBrowserEvent::Join(unjoined_ch.clone()));
            });
        });
        vcx.run_until_parked();

        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Channel(ChannelCommand::JoinConversation(ch)) if *ch == unjoined_ch
            )),
            "ChannelBrowserEvent::Join must send ChannelCommand::JoinConversation, got {cmds:?}"
        );
    }
}
