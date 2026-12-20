//! Root `App` initialization (`App::new` / `App::new_multi`), subscriptions, and startup hydration.

use gpui_kit::gpui::EntityInputHandler as _;

use super::*;

type ThemeKey = (SlackTheme, Palette, bool, bool, bool);

/// Whether closing the main window should hide the app instead of quitting it.
///
/// On macOS this always returns `true` (matching official Slack: clicking the red close button or
/// pressing `Cmd+W` hides the app until reopened via the Dock, Spotlight, or menu bar, while
/// `Cmd+Q` quits). On other platforms it hides only when the OS has a tray/status bar and
/// `close_to_tray` is enabled.
pub(crate) fn should_hide_main_window_on_close(
    is_mac: bool,
    supports_status_bar: bool,
    close_to_tray: bool,
) -> bool {
    is_mac || (supports_status_bar && close_to_tray)
}

/// Shared feature views created once per window (shared across workspace switches).
struct FeatureViews {
    search: Entity<InputState>,
    search_menu: Entity<SearchMenu>,
    composer: Entity<Composer>,
    preferences: Entity<Preferences>,
    status_picker: Entity<StatusPicker>,
    user_menu: Entity<UserMenu>,
    emoji_picker: Entity<EmojiPicker>,
    drafts: Entity<DraftsView>,
    later: Entity<LaterView>,
    threads: Entity<ThreadsView>,
    unreads: Entity<UnreadsView>,
    catchup: Entity<CatchUpView>,
    activity: Entity<ActivityFeed>,
    files_page: Entity<FilesPage>,
    huddles: Entity<HuddlesView>,
    directory: Entity<DirectoryView>,
    tools_page: Entity<crate::tools_page::ToolsPage>,
    compose: Entity<NewMessageView>,
    details: Entity<ChannelDetails>,
    canvas_search: Entity<TextareaState>,
    list_search: Entity<TextareaState>,
}

pub(super) fn bind_app_keybindings(cx: &mut gpui_kit::gpui::App) {
    use crate::shortcuts::bind;
    crate::actions::bind_menu_keys(cx);
    let bindings = [
        bind("secondary-k", QuickSwitch, None, cx),
        bind("secondary-j", JumpToUnread, None, cx),
        bind("secondary-shift-h", OpenHome, None, cx),
        bind("secondary-[", NavigateBack, None, cx),
        bind("secondary-]", NavigateForward, None, cx),
        bind("secondary-,", OpenPreferences, None, cx),
        bind("secondary-/", ShowShortcuts, None, cx),
        bind("secondary-n", NewMessage, None, cx),
        bind("secondary-shift-k", OpenDms, None, cx),
        // Slack's Activity shortcut: Cmd+Shift+A is Slack's All Unreads, which
        // its own menu labels "All Unreads"; Activity keeps Cmd+Shift+M.
        bind("secondary-shift-m", OpenActivity, None, cx),
        bind("secondary-shift-a", OpenUnreads, None, cx),
        bind("secondary-shift-b", OpenCatchUp, None, cx),
        bind("secondary-shift-t", OpenThreads, None, cx),
        bind("secondary-shift-d", OpenDrafts, None, cx),
        bind("secondary-shift-e", OpenPeople, None, cx),
        bind("secondary-shift-j", OpenDownloads, None, cx),
        bind("secondary-shift-l", OpenChannelBrowser, None, cx),
        bind("secondary-shift-y", SetStatus, None, cx),
        bind("secondary-g", FocusSearch, None, cx),
        bind("secondary-f", SearchConversation, None, cx),
        bind("secondary-shift-s", ToggleWorkspaceRail, None, cx),
        bind("secondary-.", ToggleRightPane, None, cx),
        bind("secondary-shift-backspace", UnsendLastMessage, None, cx),
        KeyBinding::new("ctrl-tab", NextNavTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevNavTab, None),
        KeyBinding::new("ctrl-down", NextSection, None),
        KeyBinding::new("ctrl-up", PrevSection, None),
        KeyBinding::new("f6", FocusNextPane, None),
        KeyBinding::new("shift-f6", FocusPrevPane, None),
        // Slack's View menu shows Cmd++; Cmd+= (no Shift) zooms in too.
        bind("secondary-+", ZoomIn, None, cx),
        bind("secondary-=", ZoomIn, None, cx),
        bind("secondary--", ZoomOut, None, cx),
        bind("secondary-0", ActualSize, None, cx),
        bind("secondary-}", NextWorkspace, None, cx),
        bind("secondary-{", PreviousWorkspace, None, cx),
        KeyBinding::new("alt-up", PreviousConversation, None),
        KeyBinding::new("alt-down", NextConversation, None),
        KeyBinding::new("alt-shift-up", PreviousUnread, None),
        KeyBinding::new("alt-shift-down", NextUnread, None),
        // Only fire while focus is on the app shell itself, never inside an input,
        // popup menu, dialog or popover: GPUI resolves keybindings before text
        // insertion, so an unscoped single-key binding would swallow those letters
        // (and Backspace / Right / Escape) in the composer and every text field.
        KeyBinding::new("shift-escape", MarkAllRead, None),
        bind("secondary-shift-space", ToggleHuddleMute, None, cx),
        #[cfg(target_os = "macos")]
        KeyBinding::new("ctrl-shift-u", CrossWorkspaceSummary, None),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("alt-shift-u", CrossWorkspaceSummary, None),
        KeyBinding::new("ctrl-shift-r", ReplayFocusedMessage, None),
    ];
    cx.bind_keys(bindings);
    const OUTSIDE_INPUT: Option<&str> =
        Some("App && !Input && !PopupMenu && !Dialog && !Popover && !Select");
    cx.bind_keys([
        KeyBinding::new("escape", MarkConversationRead, OUTSIDE_INPUT),
        // Slack's one-key actions on the focused message (the transcript's last
        // hovered row). Scoped to `OUTSIDE_INPUT` so focused fields still receive
        // their own letters, arrows, backspace and escape; [`App::focus_message`]
        // re-checks the rest (which message, whose message, no overlay open).
        KeyBinding::new("e", FocusEditMessage, OUTSIDE_INPUT),
        KeyBinding::new("backspace", FocusDeleteMessage, OUTSIDE_INPUT),
        KeyBinding::new("t", FocusReplyInThread, OUTSIDE_INPUT),
        KeyBinding::new("right", FocusReplyInThread, OUTSIDE_INPUT),
        KeyBinding::new("f", FocusForwardMessage, OUTSIDE_INPUT),
        KeyBinding::new("p", FocusTogglePin, OUTSIDE_INPUT),
        KeyBinding::new("a", FocusSaveMessage, OUTSIDE_INPUT),
        KeyBinding::new("u", FocusMarkMessageUnread, OUTSIDE_INPUT),
        KeyBinding::new("m", FocusRemindMe, OUTSIDE_INPUT),
        KeyBinding::new("r", FocusReact, OUTSIDE_INPUT),
        KeyBinding::new("up", BrowseUp, OUTSIDE_INPUT),
        KeyBinding::new("down", BrowseDown, OUTSIDE_INPUT),
        KeyBinding::new("enter", BrowseOpen, OUTSIDE_INPUT),
        KeyBinding::new("left", ExitThread, OUTSIDE_INPUT),
        KeyBinding::new("home", JumpToOldest, OUTSIDE_INPUT),
        KeyBinding::new("end", JumpToNewest, OUTSIDE_INPUT),
    ]);
    let workspace_keys = [
        "secondary-1",
        "secondary-2",
        "secondary-3",
        "secondary-4",
        "secondary-5",
        "secondary-6",
        "secondary-7",
        "secondary-8",
        "secondary-9",
    ];
    let workspace_bindings: Vec<KeyBinding> = workspace_keys
        .into_iter()
        .enumerate()
        .map(|(ix, keys)| bind(keys, SwitchWorkspace(ix), None, cx))
        .collect();
    cx.bind_keys(workspace_bindings);
    let tab_keys = if cx.platform_info().is_mac() {
        [
            "ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4", "ctrl-5", "ctrl-6", "ctrl-7", "ctrl-8",
            "ctrl-9",
        ]
    } else {
        [
            "alt-1", "alt-2", "alt-3", "alt-4", "alt-5", "alt-6", "alt-7", "alt-8", "alt-9",
        ]
    };
    cx.bind_keys(
        (tab_keys.into_iter().enumerate())
            .map(|(ix, keys)| KeyBinding::new(keys, SelectConversationTab(ix), None)),
    );
}

fn restore_initial_preferences(
    fixtures: &Arc<Fixtures>,
    bridge: &CoreBridge,
    local: &HashMap<String, String>,
    window: &mut Window,
    cx: &mut Context<App>,
) -> (
    Entity<Preferences>,
    ThemeKey,
    Option<AppearanceMode>,
    Option<crate::preferences::Settings>,
    Option<Palette>,
) {
    let preferences = Preferences::new(window, cx);
    preferences.update(cx, |prefs, cx| prefs.set_fixtures(fixtures.clone(), cx));
    // Read per-workspace color theme from `WORKSPACE_PALETTE` (falling back to legacy
    // `SETTINGS.palette` on pre-split stores), and migrate legacy stores immediately so
    // subsequent cross-workspace `SETTINGS` writes never lose workspace 0's palette.
    let explicit_palette = crate::bridge::read_workspace_palette(local);
    if let Some(palette) = explicit_palette
        && crate::bridge::WORKSPACE_PALETTE.read(local).is_none()
        && let Some(write) = bridge.remember(&crate::bridge::WORKSPACE_PALETTE, &palette)
    {
        cx.background_executor().spawn(write).detach();
    }
    // Restore persisted Preferences settings first, then overlay the zoom/font/color_mode
    // values `main` installed before the first frame.
    let mut restored_settings = SETTINGS.read(local);
    let has_local_quick_pref = SETTINGS
        .raw(local)
        .is_some_and(|raw| raw.contains("\"show_quick_reactions\""));
    if !has_local_quick_pref {
        let mut base = restored_settings.unwrap_or_default();
        if let Some(palette) = explicit_palette.or(fixtures.palette) {
            base.palette = palette;
        }
        base.show_quick_reactions = !fixtures.quick_reactions.is_empty();
        if !fixtures.quick_reactions.is_empty() {
            let mut emojis = crate::actions::DEFAULT_QUICK_REACTIONS.map(String::from);
            for (ix, name) in fixtures.quick_reactions.iter().take(3).enumerate() {
                emojis[ix] = name.clone();
            }
            base.quick_reaction_emojis = emojis;
        }
        restored_settings = Some(base);
    } else if let Some(base) = restored_settings.as_mut() {
        base.palette = explicit_palette
            .or(fixtures.palette)
            .unwrap_or(Palette::Default);
    }
    // The Names choice is Slack's: show what its settings resolve to for this workspace.
    if !fixtures.sample
        && let Some(settings) = restored_settings.as_mut()
    {
        settings.names = usize::from(!fixtures.real_names);
    }
    if let Some(settings) = restored_settings.clone() {
        crate::preferences::set_display_prefs(&settings, cx);
        crate::composer::set_outgoing_guard_prefs(
            settings.strip_tracking_params,
            settings.warn_before_sending_secrets,
            cx,
        );
        preferences.update(cx, |prefs, cx| prefs.load_settings(settings, window, cx));
    } else {
        {
            let s = preferences.read(cx).settings();
            crate::composer::set_outgoing_guard_prefs(
                s.strip_tracking_params,
                s.warn_before_sending_secrets,
                cx,
            );
        }
    }
    // `open_url`'s link policy holds from the first click, not from the first Preferences change.
    let settings = preferences.read(cx).settings();
    crate::zoom::set_strip_tracking_params(settings.strip_tracking_params);
    crate::zoom::set_protocol_allowlist(&settings.protocol_allowlist);
    let factor = cx.global::<crate::zoom::Zoom>().factor();
    let zoom = (crate::zoom::FACTORS.iter())
        .position(|level| *level == factor)
        .unwrap_or(crate::zoom::ACTUAL_SIZE);
    preferences.update(cx, |prefs, cx| prefs.set_zoom(zoom, cx));
    // Live: the remembered Color Mode over Slack's color theme (or persisted palette),
    // as `main` installed it before the first frame.
    let color_mode = bridge
        .store()
        .map(|_| COLOR_MODE.read(local).unwrap_or(AppearanceMode::System));
    let applied_theme = match color_mode {
        Some(mode) => {
            let palette = explicit_palette
                .or(fixtures.palette)
                .unwrap_or(Palette::Default);
            let font = theme::font(cx);
            preferences.update(cx, |prefs, cx| {
                prefs.set_appearance(mode, palette, font, cx)
            });
            if let Some(ref mut s) = restored_settings {
                s.mode = mode;
                s.palette = palette;
                s.font = font;
                s.zoom = zoom;
            }
            let darker = restored_settings
                .as_ref()
                .is_some_and(|s| s.darker_sidebars);
            let gradient = restored_settings.as_ref().is_none_or(|s| s.window_gradient);
            (
                mode.resolve(window.appearance()),
                palette,
                darker,
                gradient,
                false,
            )
        }
        None => (SlackTheme::Dark, Palette::Default, false, true, false),
    };
    let saved_settings = if bridge.store().is_some() {
        Some(restored_settings.unwrap_or_else(|| preferences.read(cx).settings().clone()))
    } else {
        None
    };
    (
        preferences,
        applied_theme,
        color_mode,
        saved_settings,
        explicit_palette,
    )
}

fn wire_window_and_input_subscriptions(
    window: &mut Window,
    cx: &mut Context<App>,
) -> Vec<Subscription> {
    let main_window = window.window_handle();
    let this = cx.weak_entity();
    vec![
        cx.observe_window_bounds(window, |this, window, cx| {
            this.save_window_state(window, cx);
        }),
        cx.observe_window_activation(window, |this, window, cx| {
            this.window_active = window.is_window_active();
            if this.window_active {
                this.note_presence_activity(slackless_core::rtm::TickleReason::Focus);
                let (no_bg_mark_read, mark_read) = {
                    let settings = this.preferences.read(cx).settings();
                    (settings.no_bg_mark_read, settings.mark_read)
                };
                if no_bg_mark_read && mark_read != 2 {
                    if this.page == MainPage::Threads {
                        this.auto_mark_threads_view_read(cx);
                    } else {
                        this.maybe_mark_open_read(cx);
                    }
                }
            }
        }),
        // Single ordered keystroke interceptor for the main window. Consolidating overlays,
        // search, Activity, and Unreads into one callback guarantees that dismissing a
        // topmost overlay (e.g. closing the emoji picker or blurring search) stops right here:
        // GPUI invokes every registered `intercept_keystrokes` closure regardless of
        // `cx.stop_propagation()`, so separate interceptors would otherwise see the newly
        // cleared state and dismiss an underlying pane on the same Escape press.
        cx.intercept_keystrokes(move |event, window, cx| {
            if window.window_handle() != main_window
                || event.input_preference == InputPreference::CharacterInput
            {
                return;
            }
            let has_dialog = window.has_active_dialog(cx);
            let is_escape = event.keystroke.key.as_str() == "escape";
            let is_plain_escape = is_escape && !event.keystroke.modifiers.modified();
            let _ = this.update(cx, |app, cx| {
                // 1. Image viewer lightbox (ahead of focused fields like search).
                if !has_dialog && let Some(viewer) = app.image_viewer.clone() {
                    match viewer
                        .update(cx, |v, cx| v.handle_keystroke(&event.keystroke, window, cx))
                    {
                        crate::image_viewer::ViewerKeyOutcome::Close => {
                            app.close_image_viewer(window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        crate::image_viewer::ViewerKeyOutcome::Handled => {
                            cx.stop_propagation();
                            return;
                        }
                        crate::image_viewer::ViewerKeyOutcome::Ignored => {}
                    }
                }
                // 2. Profile menu: Escape closes the whole menu, submenu included.
                if is_escape && !has_dialog && app.user_menu_open {
                    app.user_menu_open = false;
                    app.user_menu.update(cx, |menu, cx| menu.closed(cx));
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                // 3. Emoji / GIF picker: Escape unmarks any active IME composition in its
                //    search field or closes the picker without leaking into mark-read.
                if is_plain_escape && !has_dialog && app.picker.is_some() {
                    if app.emoji_picker.read(cx).is_composing(cx) {
                        app.emoji_picker
                            .update(cx, |picker, cx| picker.unmark_search(window, cx));
                    } else {
                        app.close_picker(window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                // 4. Title-bar search field: IME-safe Escape/Enter, dropdown row navigation,
                //    and blur-to-shell on Escape so focus is never trapped in the pill.
                if app.search.read(cx).focus_handle(cx).is_focused(window) {
                    if is_plain_escape && !has_dialog {
                        if app.search.read(cx).is_composing() {
                            app.search.update(cx, |s, cx| s.unmark_text(window, cx));
                            cx.stop_propagation();
                            return;
                        }
                        if app.search_menu_open {
                            app.close_search_menu(window, cx);
                        } else {
                            app.focus.focus(window, cx);
                        }
                        cx.stop_propagation();
                        return;
                    }
                    if event.keystroke.key.as_str() == "enter"
                        && !event.keystroke.modifiers.modified()
                        && app.search.read(cx).is_composing()
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if app.search_menu_open
                        && app
                            .search_menu
                            .update(cx, |menu, cx| menu.handle_key(&event.keystroke, cx))
                    {
                        cx.stop_propagation();
                        return;
                    }
                }
                // 5. Member / link hover cards: Escape closes them.
                if is_escape
                    && !has_dialog
                    && (app.profile_hover.card.is_some() || app.link_hover.card.is_some())
                {
                    app.close_hover_card(cx);
                    app.close_link_hover_card(cx);
                    cx.stop_propagation();
                    return;
                }
                // 6. Activity page: Escape dismisses open search/popover/bulk-select, or closes
                //    the Activity split pane when no overlay or unrelated input is active.
                if is_escape && app.page == MainPage::Activity {
                    let activity_focus = app.activity.read(cx).focus_handle(cx);
                    let focus_in_activity = activity_focus.contains_focused(window, cx)
                        || window
                            .focused(cx)
                            .is_none_or(|focused| focused == app.focus);
                    if focus_in_activity {
                        if app
                            .activity
                            .update(cx, |feed, cx| feed.handle_escape(window, cx))
                        {
                            cx.stop_propagation();
                            return;
                        }
                        if app.activity_split.is_open()
                            && !has_dialog
                            && !app.search_menu_open
                            && app.picker.is_none()
                            && app.remind_menu.is_none()
                            && app.image_viewer.is_none()
                            && !app.user_menu_open
                        {
                            app.close_activity_split_in(window, cx);
                            cx.stop_propagation();
                            return;
                        }
                    }
                }
                // 7. All Unreads view: arrow navigation, fold, and Esc mark-group-read when
                //    no field, dialog, overlay, or right pane holds focus.
                if !event.keystroke.modifiers.modified()
                    && app.page == MainPage::Unreads
                    && !has_dialog
                    && !app.search_menu_open
                    && app.picker.is_none()
                    && app.remind_menu.is_none()
                    && app.image_viewer.is_none()
                    && !app.user_menu_open
                    && app.right_pane == RightPane::None
                    && window
                        .focused(cx)
                        .is_none_or(|focused| focused == app.focus)
                    && app
                        .unreads
                        .update(cx, |view, cx| view.handle_key(&event.keystroke.key, cx))
                {
                    cx.stop_propagation();
                }
            });
        }),
        cx.observe_window_appearance(window, |this: &mut App, window, cx| {
            this.apply_preferences(window, cx);
        }),
    ]
}

fn wire_feature_view_subscriptions(
    views: &FeatureViews,
    window: &mut Window,
    cx: &mut Context<App>,
) -> Vec<Subscription> {
    vec![
        cx.subscribe_in(
            &views.search,
            window,
            |this: &mut App, search, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    if search.read(cx).is_composing() {
                        return;
                    }
                    let query = search.read(cx).value().trim().to_owned();
                    this.run_message_search(query, cx);
                }
                // The pill's text changed while the dropdown is open: refilter it.
                InputEvent::Change if this.search_menu_open => {
                    let value = search.read(cx).value().to_string();
                    this.search_menu
                        .update(cx, |menu, cx| menu.set_query(&value, cx));
                }
                // Focus moved away from the pill (a dialog, another pane): fold
                // it, leaving whatever took the focus alone.
                InputEvent::Blur if this.search_menu_open => {
                    this.fold_search_menu(window, cx);
                }
                _ => {}
            },
        ),
        cx.subscribe_in(
            &views.search_menu,
            window,
            |this: &mut App, _, event: &SearchMenuEvent, window, cx| match event {
                SearchMenuEvent::Open(channel) => {
                    this.close_search_menu(window, cx);
                    this.select(channel.clone(), cx);
                    this.focus.focus(window, cx);
                }
                // The Threads row of "Unreads & drafts": the sidebar's own path.
                SearchMenuEvent::OpenThreads => {
                    this.close_search_menu(window, cx);
                    this.open_threads(cx);
                    this.focus.focus(window, cx);
                }
                // The field stays focused: the query can be refined and re-run.
                SearchMenuEvent::Search(query) => {
                    this.fold_search_menu(window, cx);
                    this.run_message_search(query.clone(), cx);
                }
                SearchMenuEvent::SetHistoryShown(on) => {
                    if let Some(write) = this.bridge.remember(&SEARCH_HISTORY_SHOWN, on) {
                        cx.background_executor().spawn(write).detach();
                    }
                }
                SearchMenuEvent::SetFiltersShown(on) => {
                    if let Some(write) = this.bridge.remember(&SEARCH_FILTERS_SHOWN, on) {
                        cx.background_executor().spawn(write).detach();
                    }
                }
                SearchMenuEvent::Dismiss => this.close_search_menu(window, cx),
            },
        ),
        cx.subscribe_in(
            &views.composer,
            window,
            |this: &mut App, _, event: &ComposerEvent, window, cx| match event {
                ComposerEvent::Submit(content) => this.send(content.clone(), window, cx),
                ComposerEvent::SubmitWithFiles { content, files } => {
                    let channel = this.channel.clone();
                    this.upload_files(channel, None, content.clone(), files.clone(), window, cx);
                }
                ComposerEvent::OpenEmojiPicker(position) => {
                    this.open_picker(PickerTarget::Composer, *position, window, cx);
                }
                ComposerEvent::OpenGifPicker(position) => {
                    this.open_picker_tab(
                        PickerTarget::Composer,
                        *position,
                        PickerTab::Gifs,
                        window,
                        cx,
                    );
                }
                ComposerEvent::EditLast => this
                    .messages
                    .update(cx, |list, cx| list.edit_last_own(window, cx)),
                ComposerEvent::SlashCommand(invocation) => {
                    this.run_slash(invocation, None, window, cx);
                }
                ComposerEvent::Schedule { text, when } => {
                    let channel = this.channel.clone();
                    this.schedule_at(
                        messaging::ScheduleSpec {
                            channel,
                            thread_ts: None,
                            text: text.clone(),
                            post_at: when.at(now_secs()),
                            when_label: when.label().to_lowercase(),
                        },
                        window,
                        cx,
                    );
                }
                ComposerEvent::ScheduleCustom(text) => {
                    let channel = this.channel.clone();
                    this.open_custom_schedule(channel, None, text.clone(), window, cx);
                }
                ComposerEvent::Typing => this.bridge.send(MessagingCommand::Typing {
                    channel: this.channel.clone(),
                    thread_ts: None,
                }),
                ComposerEvent::Cancel => {}
            },
        ),
        cx.subscribe_in(
            &views.emoji_picker,
            window,
            |this: &mut App, _, event: &EmojiPickerEvent, window, cx| match event {
                EmojiPickerEvent::Pick(choice) => this.pick_emoji(choice, window, cx),
                EmojiPickerEvent::PickGif(gif) => this.pick_gif(gif, window, cx),
                EmojiPickerEvent::RunGiphy(query) => this.run_giphy(query, window, cx),
                EmojiPickerEvent::SearchGifs(query) => {
                    if !this.fixtures.sample {
                        this.bridge.send(CollabCommand::SearchGifs {
                            query: query.clone(),
                        });
                    }
                }
                EmojiPickerEvent::ToneChanged(tone) => {
                    let skin_tone = usize::from(tone.saturating_sub(1)).min(5);
                    this.preferences.update(cx, |prefs, cx| {
                        let mut next = prefs.settings().clone();
                        if next.skin_tone != skin_tone {
                            next.skin_tone = skin_tone;
                            prefs.load_settings(next, window, cx);
                        }
                    });
                    if let Some(ref mut saved) = this.saved_settings {
                        saved.skin_tone = skin_tone;
                        let snapshot = saved.clone();
                        this.remember_settings_all_workspaces(&snapshot, cx);
                    }
                    this.remember_all_workspaces(&EMOJI_TONE, tone, cx);
                    if !this.fixtures.sample {
                        this.bridge.send(WorkspaceCommand::SetUserPref {
                            name: "preferred_skin_tone".to_owned(),
                            value: dialogs::skin_tone_wire_value(skin_tone),
                        });
                    }
                }
            },
        ),
        cx.subscribe_in(
            &views.preferences,
            window,
            |this: &mut App, _, event: &PreferencesEvent, window, cx| match event {
                PreferencesEvent::Changed => this.apply_preferences(window, cx),
                PreferencesEvent::CompactStorage => this.compact_storage(window, cx),
                PreferencesEvent::ClearMediaCache => {
                    this.clear_media_caches("Media cache cleared", window, cx);
                }
                PreferencesEvent::ExportNetLog => {
                    let json = slackless_core::api::net_log_export_json();
                    let configured = this.preferences.read(cx).settings().download_dir.clone();
                    let dir = if !configured.is_empty() {
                        std::path::PathBuf::from(configured)
                    } else {
                        slackless_platform::paths::downloads_dir()
                            .unwrap_or_else(std::env::temp_dir)
                    };
                    let path = dir.join("slackless-net-log.json");
                    window
                        .spawn(cx, async move |cx| {
                            let write_path = path.clone();
                            let result = cx
                                .background_executor()
                                .spawn(async move { std::fs::write(&write_path, json) })
                                .await;
                            let _ = cx.update(|window, cx| match result {
                                Ok(()) => notify(
                                    "Net log exported",
                                    format!("Saved to {}", path.display()),
                                    window,
                                    cx,
                                ),
                                Err(err) => {
                                    notify("Net log export failed", err.to_string(), window, cx)
                                }
                            });
                        })
                        .detach();
                }
                PreferencesEvent::TestSpeaker(output_device) => {
                    if this.fixtures.sample {
                        #[cfg(not(test))]
                        {
                            let dev = output_device.clone();
                            std::thread::spawn(move || {
                                let _ =
                                    slackless_core::huddle::play_speaker_test_tone(dev.as_deref());
                            });
                        }
                        #[cfg(test)]
                        {
                            let _ = output_device;
                        }
                    } else {
                        this.bridge.send(HuddleCommand::TestSpeaker {
                            output_device: output_device.clone(),
                        });
                    }
                }
                PreferencesEvent::CheckForUpdates => this.check_for_updates(true, cx),
                PreferencesEvent::InstallUpdate => this.install_available_update(cx),
                PreferencesEvent::OpenStorageDialog => {
                    // The dialog opens in the main window: raise it above Preferences.
                    window.activate_window();
                    this.open_storage_dialog(window, cx);
                }
                PreferencesEvent::StartWorkspaceBackfill => {
                    this.start_workspace_backfill(window, cx);
                }
                PreferencesEvent::PauseBackfill => this.pause_backfill(),
                PreferencesEvent::ResumeBackfill => this.resume_backfill(),
            },
        ),
        cx.subscribe_in(
            &views.status_picker,
            window,
            |this: &mut App, _, event: &StatusEvent, window, cx| {
                match event {
                    StatusEvent::Save(status) => this.set_own_status(status.clone(), cx),
                    StatusEvent::Schedule(sched) => {
                        this.ws.self_state.scheduled_statuses.push(sched.clone());
                        this.deliver_self(this.workspace, Vec::new(), cx);
                        let when = crate::messages::clock(sched.starts_at, None);
                        notify(
                            "Status scheduled",
                            format!("Will set \"{}\" at {when}.", sched.text),
                            window,
                            cx,
                        );
                    }
                    StatusEvent::RemoveScheduled(target) => {
                        if let Some(pos) = this
                            .ws
                            .self_state
                            .scheduled_statuses
                            .iter()
                            .position(|s| s == target)
                        {
                            this.ws.self_state.scheduled_statuses.remove(pos);
                            this.deliver_self(this.workspace, Vec::new(), cx);
                            notify(
                                "Scheduled status removed",
                                "Cancelled upcoming scheduled status.",
                                window,
                                cx,
                            );
                        }
                        return;
                    }
                    StatusEvent::Cancel => {}
                }
                window.close_dialog(cx);
            },
        ),
        cx.subscribe_in(
            &views.user_menu,
            window,
            |this: &mut App, _, event: &UserMenuEvent, window, cx| {
                this.user_menu_event(event, window, cx);
            },
        ),
        cx.subscribe_in(
            &views.drafts,
            window,
            |this: &mut App, _, event: &DraftsEvent, window, cx| match event {
                DraftsEvent::Close => {
                    if this.page == MainPage::Drafts {
                        this.close_full_column_views(cx);
                        this.sync_window_title(cx);
                    }
                    cx.notify();
                }
                DraftsEvent::Open {
                    workspace,
                    channel,
                    thread_ts,
                } => {
                    this.switch_workspace(*workspace, window, cx);
                    this.select(channel.clone(), cx);
                    if let Some(root) = thread_ts.as_ref().filter(|t| !t.as_str().is_empty()) {
                        this.messages.update(cx, |list, cx| list.reveal(root, cx));
                        this.open_thread(channel.clone(), root.clone(), cx);
                    }
                }
                DraftsEvent::SendNow(entry) => this.deliver(entry.clone(), window, cx),
                DraftsEvent::EditScheduled(entry) => {
                    this.edit_scheduled_message(entry.clone(), window, cx);
                }
                DraftsEvent::RescheduleScheduled(entry) => {
                    this.reschedule_scheduled_message(entry.clone(), window, cx);
                }
                DraftsEvent::CancelScheduled(entry) => {
                    this.cancel_scheduled(entry);
                }
                DraftsEvent::Deleted { workspace, channel } => {
                    let count = this.drafts.read(cx).draft_count_for(this.workspace);
                    this.sidebar
                        .update(cx, |sidebar, cx| sidebar.set_draft_count(count, cx));
                    if *workspace == this.workspace && *channel == this.channel {
                        this.composer
                            .update(cx, |composer, cx| composer.load_draft("", cx));
                    }
                    this.persist_drafts_for(*workspace, cx);
                    if let Some(bridge) = this.workspace_bridge(*workspace) {
                        bridge.send(MessagingCommand::SyncDraft {
                            channel: channel.clone(),
                            text: String::new(),
                        });
                    }
                }
            },
        ),
        cx.subscribe_in(
            &views.later,
            window,
            |this: &mut App, _, event: &LaterEvent, window, cx| match event {
                LaterEvent::PopOut => this.pop_out_later(window, cx),
                LaterEvent::Close => {
                    if this.page == MainPage::Later {
                        this.close_full_column_views(cx);
                        this.sync_window_title(cx);
                    }
                    cx.notify();
                }
                LaterEvent::Open {
                    workspace,
                    channel,
                    ts,
                } => {
                    if channel.as_str() == crate::later::PERSONAL_TODO_CHANNEL {
                        return;
                    }
                    this.switch_workspace(*workspace, window, cx);
                    if ts.as_str().is_empty() {
                        let file_id = channel.as_str().to_owned();
                        let file = this
                            .later
                            .read(cx)
                            .file_for(*workspace, &file_id)
                            .or_else(|| this.files_page.read(cx).file_by_id(&file_id))
                            .or_else(|| {
                                this.ws
                                    .files
                                    .entries
                                    .values()
                                    .filter_map(|loaded| loaded.as_ref().ok())
                                    .flatten()
                                    .find(|f| f.id.as_str() == file_id)
                                    .cloned()
                            })
                            .or_else(|| {
                                this.fixtures
                                    .messages
                                    .values()
                                    .flatten()
                                    .flat_map(|m| m.files.iter())
                                    .find(|f| f.id.as_str() == file_id)
                                    .cloned()
                            });
                        if file
                            .as_ref()
                            .is_some_and(|f| f.filetype.as_deref() == Some("quip"))
                        {
                            this.open_live_canvas(file_id, cx);
                        } else if file
                            .as_ref()
                            .is_some_and(|f| f.filetype.as_deref() == Some("list"))
                        {
                            this.open_live_list(file_id, cx);
                        } else if let Some(ref f) = file
                            && crate::files::is_pdf(f)
                            && crate::files::download_url(f).is_some()
                        {
                            this.open_pdf_viewer(f, "Saved".to_owned(), window, cx);
                        } else if let Some(url) = file.as_ref().and_then(|f| {
                            f.permalink
                                .clone()
                                .or_else(|| f.url_private_download.clone())
                                .or_else(|| f.url_private.clone())
                        }) {
                            cx.open_url(&url);
                        } else {
                            notify(
                                "File unavailable",
                                "Could not open this saved file — no link or preview is available.",
                                window,
                                cx,
                            );
                        }
                        return;
                    }
                    if this.fixtures.conversation(channel).is_some() {
                        let thread_root = this
                            .later
                            .read(cx)
                            .thread_root_for(*workspace, channel, ts)
                            .or_else(|| {
                                this.fixtures
                                    .messages
                                    .get(channel)
                                    .into_iter()
                                    .flatten()
                                    .find(|m| m.ts == *ts)
                                    .and_then(|m| m.thread_ts.as_ref())
                                    .filter(|root| !root.as_str().is_empty() && *root != ts)
                                    .cloned()
                            })
                            .or_else(|| {
                                this.fixtures
                                    .threads
                                    .iter()
                                    .find(|((ch, _), replies)| {
                                        ch == channel && replies.iter().any(|m| m.ts == *ts)
                                    })
                                    .map(|((_, root), _)| root.clone())
                                    .filter(|root| !root.as_str().is_empty() && root != ts)
                            });
                        this.select(channel.clone(), cx);
                        if let Some(root) = thread_root {
                            this.messages.update(cx, |list, cx| list.reveal(&root, cx));
                            this.open_thread(channel.clone(), root, cx);
                            this.thread
                                .update(cx, |panel, cx| panel.reveal(ts.clone(), cx));
                        } else {
                            this.messages.update(cx, |list, cx| list.reveal(ts, cx));
                        }
                    }
                }
                LaterEvent::Unsaved {
                    workspace,
                    channel,
                    ts,
                } => {
                    if channel.as_str() == crate::later::PERSONAL_TODO_CHANNEL {
                        this.persist_later_todos(*workspace, cx);
                        return;
                    }
                    if *workspace == this.workspace {
                        if !ts.as_str().is_empty() {
                            this.messages
                                .update(cx, |list, cx| list.set_saved(ts, false, cx));
                            this.thread
                                .update(cx, |thread, cx| thread.set_saved(ts, false, cx));
                            this.threads
                                .update(cx, |threads, cx| threads.set_saved(ts, false, cx));
                        }
                        this.sync_saved(cx);
                        this.bridge.send(MessagingCommand::DeleteSavedItem {
                            channel: channel.clone(),
                            ts: ts.clone(),
                        });
                    } else if let Some(bridge) = this.workspace_bridge(*workspace) {
                        bridge.send(MessagingCommand::DeleteSavedItem {
                            channel: channel.clone(),
                            ts: ts.clone(),
                        });
                    }
                    this.persist_later_todos(*workspace, cx);
                }
                LaterEvent::Update {
                    workspace,
                    channel,
                    ts,
                    mark,
                    date_due,
                } => {
                    if channel.as_str() == crate::later::PERSONAL_TODO_CHANNEL {
                        this.persist_later_todos(*workspace, cx);
                        return;
                    }
                    let cmd = MessagingCommand::UpdateSavedItem {
                        channel: channel.clone(),
                        ts: ts.clone(),
                        mark: *mark,
                        date_due: *date_due,
                    };
                    if let Some(bridge) = this.workspace_bridge(*workspace) {
                        bridge.send(cmd);
                    }
                    if *workspace == this.workspace {
                        this.sync_saved(cx);
                    }
                }
                LaterEvent::ClearCompleted { workspace } => {
                    if let Some(bridge) = this.workspace_bridge(*workspace) {
                        bridge.send(MessagingCommand::ClearCompletedSaved);
                    }
                    if *workspace == this.workspace {
                        this.sync_saved(cx);
                    }
                    this.persist_later_todos(*workspace, cx);
                }
                LaterEvent::Changed => {
                    this.sync_later_count(cx);
                    this.sync_saved(cx);
                    this.persist_later_todos(this.workspace, cx);
                }
            },
        ),
        cx.subscribe_in(
            &views.threads,
            window,
            |this: &mut App, _, event: &ThreadsEvent, window, cx| match event {
                ThreadsEvent::Open { channel, thread_ts } => {
                    this.select(channel.clone(), cx);
                    this.open_thread(channel.clone(), thread_ts.clone(), cx);
                }
                ThreadsEvent::OpenListItem { list_id, record_id } => {
                    if this.fixtures.sample || list_id == "fixture" {
                        crate::lists::select_fixture_record(record_id, cx);
                        this.close_full_column_views(cx);
                        this.select_tab(ConversationTab::List, cx);
                    } else {
                        if let Some(Ok(data)) = this.ws.lists.get(list_id) {
                            crate::lists::select_list_record(list_id, record_id, data, cx);
                        }
                        this.open_live_list(list_id.clone(), cx);
                    }
                }
                ThreadsEvent::OpenLink(target) => {
                    this.open_link(target.clone(), window, cx);
                }
                ThreadsEvent::ExpandThread { channel, thread_ts } => {
                    this.bridge.send(MessagingCommand::OpenThread {
                        channel: channel.clone(),
                        thread_ts: thread_ts.clone(),
                    });
                    if let Some(read) = this.bridge.thread(channel.clone(), thread_ts.clone()) {
                        let epoch = this.workspace_epoch;
                        let (ch, ts) = (channel.clone(), thread_ts.clone());
                        cx.spawn(async move |this, cx| {
                            let msgs = cx.background_executor().spawn(read).await;
                            let _ = this.update(cx, |app, cx| {
                                if app.workspace_epoch != epoch {
                                    return;
                                }
                                app.resolve_named_users(&msgs);
                                let replies: Vec<_> =
                                    msgs.into_iter().filter(|m| m.ts != ts).collect();
                                app.threads.update(cx, |view, cx| {
                                    view.set_card_replies(&ch, &ts, replies, cx);
                                });
                            });
                        })
                        .detach();
                    }
                }
                ThreadsEvent::Reply {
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
                            origin: messaging::OutgoingOrigin::ThreadsView,
                        },
                        window,
                        cx,
                    );
                }
                ThreadsEvent::ReplyWithFiles {
                    channel,
                    thread_ts,
                    content,
                    files,
                } => {
                    let broadcast = this
                        .threads
                        .update(cx, |view, _| view.take_pending_upload_broadcast());
                    this.upload_files_from(
                        channel.clone(),
                        Some(thread_ts.clone()),
                        broadcast,
                        content.clone(),
                        files.clone(),
                        messaging::OutgoingOrigin::ThreadsView,
                        window,
                        cx,
                    );
                }
                ThreadsEvent::MessageAction {
                    channel,
                    thread_ts,
                    message,
                    action,
                } => {
                    this.handle_message_action(
                        MessageTarget {
                            surface: MessageSurface::Threads,
                            channel: channel.clone(),
                            thread_ts: Some(thread_ts.clone()),
                        },
                        message.as_ref().clone(),
                        action.clone(),
                        window,
                        cx,
                    );
                }
                ThreadsEvent::EditMessage {
                    channel,
                    ts,
                    content,
                } => {
                    this.post_change_in(
                        channel,
                        &MessageChange::Edit {
                            ts: ts.clone(),
                            content: content.clone(),
                        },
                        window,
                        cx,
                    );
                }
                ThreadsEvent::MarkRead {
                    channel,
                    thread_ts,
                    ts,
                } => {
                    this.mark_thread_read(channel.clone(), thread_ts.clone(), ts.clone(), true, cx);
                }
                ThreadsEvent::MarkAllRead(targets) => {
                    for (channel, thread_ts, ts) in targets {
                        this.mark_thread_read(
                            channel.clone(),
                            thread_ts.clone(),
                            ts.clone(),
                            true,
                            cx,
                        );
                    }
                    this.sidebar
                        .update(cx, |s, cx| s.set_thread_counts(false, 0, cx));
                    this.sync_badge(cx);
                }
                ThreadsEvent::PickEmoji(position) => {
                    this.open_picker(PickerTarget::ThreadsComposer, *position, window, cx);
                }
                ThreadsEvent::PickGif(position) => {
                    this.open_picker_tab(
                        PickerTarget::ThreadsComposer,
                        *position,
                        PickerTab::Gifs,
                        window,
                        cx,
                    );
                }
                ThreadsEvent::SlashCommand(invocation) => {
                    let thread = this.threads.read(cx).active_thread();
                    this.run_slash(invocation, thread, window, cx)
                }
            },
        ),
        cx.subscribe_in(
            &views.unreads,
            window,
            |this: &mut App, _, event: &UnreadsEvent, window, cx| match event {
                UnreadsEvent::OpenConversation(channel) => {
                    this.select(channel.clone(), cx);
                }
                UnreadsEvent::OpenThread { channel, thread_ts } => {
                    this.open_thread(channel.clone(), thread_ts.clone(), cx);
                }
                UnreadsEvent::OpenLink(target) => {
                    this.open_link(target.clone(), window, cx);
                }
                UnreadsEvent::MarkRead { channel, ts } => {
                    this.mark_read(channel, ts.clone(), cx);
                }
                UnreadsEvent::Reply { channel, text } => {
                    let msg = messaging::OutgoingMessage {
                        workspace: this.workspace,
                        channel: channel.clone(),
                        thread_ts: None,
                        broadcast: false,
                        content: composer::content_of(text, &this.fixtures),
                        files: None,
                        origin: messaging::OutgoingOrigin::UnreadsReply,
                    };
                    if this.submit(msg, window, cx) {
                        actions::notify("Reply sent", this.label(channel), window, cx);
                    }
                }
                UnreadsEvent::MessageAction {
                    channel,
                    message,
                    action,
                } => {
                    this.handle_message_action(
                        MessageTarget {
                            surface: MessageSurface::Unreads,
                            channel: channel.clone(),
                            thread_ts: None,
                        },
                        message.as_ref().clone(),
                        action.clone(),
                        window,
                        cx,
                    );
                }
                UnreadsEvent::MarkAllRead => this.request_mark_all_read(window, cx),
            },
        ),
        cx.subscribe_in(
            &views.activity,
            window,
            |this: &mut App, _, event: &ActivityEvent, window, cx| match event {
                ActivityEvent::Open {
                    channel,
                    thread_ts,
                    ts,
                } => {
                    this.open_activity_row(channel.clone(), thread_ts.clone(), ts.clone(), cx);
                }
                ActivityEvent::Mark { entries, read } => {
                    this.bridge.send(MessagingCommand::MarkActivity {
                        entries: entries.clone(),
                        read: *read,
                    });
                }
                ActivityEvent::Archive { entries } => {
                    this.bridge.send(MessagingCommand::ArchiveActivity {
                        entries: entries.clone(),
                    });
                }
                ActivityEvent::Retry | ActivityEvent::Refresh => this.fetch_activity(cx),
                ActivityEvent::LoadMore { cursor } => {
                    this.fetch_activity_more(cursor.clone(), cx);
                }
                ActivityEvent::ToggleSetting(toggle) => {
                    if !this.fixtures.sample {
                        use crate::activity::ActivitySettingToggle;
                        // Feed refetch runs in `apply_snapshot` once the pref write commits to
                        // SQLite and emits `Event::SidebarChanged`, avoiding a race against Slack's
                        // `activity.feed` read.
                        match *toggle {
                            ActivitySettingToggle::Dms(show) => {
                                this.bridge.send(WorkspaceCommand::SetUserPref {
                                    name: "activity_dms_opt_out".to_owned(),
                                    value: (!show).to_string(),
                                });
                            }
                            ActivitySettingToggle::AllNewPostsChannels(show) => {
                                this.bridge
                                    .send(WorkspaceCommand::SetGlobalNotificationPref {
                                        name: "global_channels_in_activity".to_owned(),
                                        value: show.to_string(),
                                        sync: false,
                                    });
                            }
                            ActivitySettingToggle::Reminders(show) => {
                                this.bridge
                                    .send(WorkspaceCommand::SetGlobalNotificationPref {
                                        name: "global_reminders_in_activity".to_owned(),
                                        value: show.to_string(),
                                        sync: false,
                                    });
                            }
                        }
                    }
                }
                ActivityEvent::OpenNotificationSettings => {
                    this.open_preferences(
                        Some(crate::preferences::Section::Notifications),
                        window,
                        cx,
                    );
                }
                ActivityEvent::ViewsChanged => {
                    let views = this.activity.read(cx).added_views().to_vec();
                    if let Some(write) = this.bridge.remember(&ACTIVITY_VIEWS, &views) {
                        cx.background_executor().spawn(write).detach();
                    }
                }
                ActivityEvent::SaveForLater {
                    channel,
                    ts,
                    author,
                    text,
                } => {
                    let saved = !this
                        .later
                        .read(cx)
                        .saved_in(this.workspace)
                        .iter()
                        .any(|(_, s_ts)| s_ts == ts);
                    let request = SaveRequest {
                        channel: channel.clone(),
                        ts: ts.clone(),
                        author: author.clone(),
                        text: text.clone(),
                        saved,
                        due: None,
                    };
                    this.save_for_later(&request, cx);
                    actions::notify_saved_toggled(saved, String::new(), window, cx);
                }
                ActivityEvent::CopyLink {
                    channel,
                    thread_ts,
                    ts,
                } => {
                    if let Some(root_ts) = thread_ts {
                        let team = this.fixtures.own_team().unwrap_or_else(|| this.team());
                        let link = actions::thread_permalink(team, channel, root_ts, ts);
                        actions::copy_url(&link, window, cx);
                    } else {
                        actions::copy_link(&this.fixtures, channel, ts, window, cx);
                    }
                }
                ActivityEvent::OpenInNewWindow { channel } => {
                    this.pop_out_conversation(channel.clone(), window, cx);
                }
            },
        ),
        cx.observe(&views.activity, |this: &mut App, _, cx| {
            // The rail tile and the dock badge follow the feed's unread rows; skip redraws and
            // badge sync on scroll/hover/popover notifications when the count did not change.
            let unread = this.activity.read(cx).unread_count();
            if this.sidebar.read(cx).activity_unread() == unread {
                return;
            }
            this.sidebar
                .update(cx, |sidebar, cx| sidebar.set_activity_unread(unread, cx));
            this.sync_badge(cx);
            cx.notify();
        }),
        cx.subscribe_in(
            &views.files_page,
            window,
            |this: &mut App, _, event: &FilesPageEvent, window, cx| match event {
                FilesPageEvent::Load(filter) => {
                    this.bridge.send(CollabCommand::LoadFiles(filter.clone()));
                }
                FilesPageEvent::LoadExtras => {
                    this.bridge.send(CollabCommand::LoadFilesExtras);
                }
                FilesPageEvent::SaveFile { file_id, name } => {
                    let file = this.files_page.read(cx).file_by_id(file_id);
                    let owner_label = file
                        .as_ref()
                        .and_then(|f| f.user.as_ref())
                        .map(|u| format!("File · {}", this.fixtures.user_name(u)))
                        .unwrap_or_else(|| "File".to_owned());
                    let ws = this.workspace;
                    this.later.update(cx, |later, cx| {
                        later.add_saved_file(
                            ws,
                            file_id.clone(),
                            name.clone(),
                            owner_label,
                            file,
                            cx,
                        );
                    });
                    this.sync_saved(cx);
                    this.bridge.send(MessagingCommand::SaveFile {
                        file_id: file_id.clone(),
                        date_due: None,
                    });
                    notify("Saved for later", name.clone(), window, cx);
                }
                FilesPageEvent::UnsaveFile { file_id, name } => {
                    let ws = this.workspace;
                    this.later.update(cx, |later, cx| {
                        later.remove_saved_file(ws, file_id, cx);
                    });
                    this.sync_saved(cx);
                    this.bridge.send(MessagingCommand::DeleteSavedItem {
                        channel: ChannelId::from(file_id.clone()),
                        ts: Ts::from(""),
                    });
                    notify("Removed from saved", name.clone(), window, cx);
                }
                FilesPageEvent::DeleteFile { file_id, name } => {
                    this.confirm_delete_file(file_id.clone(), name.clone(), window, cx);
                }
                FilesPageEvent::ToggleFavorite {
                    file_id,
                    collection_id,
                    starred,
                } => {
                    this.bridge.send(CollabCommand::SetFileFavorite {
                        file_id: file_id.clone(),
                        collection_id: collection_id.clone(),
                        starred: *starred,
                    });
                }
                FilesPageEvent::CreateCollection { name } => {
                    this.bridge.send(CollabCommand::CreateFileCollection {
                        name: name.clone(),
                        emoji: None,
                    });
                    notify("Collection created", name.clone(), window, cx);
                }
                FilesPageEvent::DeleteCollection { collection_id } => {
                    this.bridge.send(CollabCommand::DeleteFileCollection {
                        collection_id: collection_id.clone(),
                    });
                    notify("Collection deleted", "Removed file collection.", window, cx);
                }
                FilesPageEvent::RestoreFile { file_id, title } => {
                    this.bridge.send(CollabCommand::RestoreDeletedFile {
                        file_id: file_id.clone(),
                    });
                    notify("Restoring", title.clone(), window, cx);
                }
                FilesPageEvent::OpenCanvas { file_id } => {
                    this.open_live_canvas(file_id.clone(), cx);
                }
                FilesPageEvent::OpenList { file_id } => {
                    this.open_live_list(file_id.clone(), cx);
                }
                FilesPageEvent::OpenPdf { file } => {
                    this.open_pdf_viewer(file, "Files".to_owned(), window, cx);
                }
                FilesPageEvent::CreateCanvas { title } => {
                    this.bridge.send(CollabCommand::CreateCanvas {
                        title: title.clone(),
                        markdown: format!("# {title}\n\n"),
                        channel: None,
                    });
                    notify("Creating canvas", title.clone(), window, cx);
                }
                FilesPageEvent::CreateList { name } => {
                    this.bridge.send(CollabCommand::CreateList {
                        name: name.clone(),
                        description: None,
                        channel: None,
                    });
                    notify("Creating list", name.clone(), window, cx);
                }
                FilesPageEvent::PopOut => {
                    this.pop_out_files(window, cx);
                }
            },
        ),
        cx.subscribe(
            &views.canvas_search,
            |this: &mut App, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.canvas_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ),
        cx.subscribe(
            &views.list_search,
            |this: &mut App, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.list_query = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ),
        cx.subscribe_in(
            &views.huddles,
            window,
            |this: &mut App, _, event: &HuddlesEvent, window, cx| match event {
                HuddlesEvent::Open(channel) => {
                    this.select(channel.clone(), cx);
                    cx.notify();
                }
                HuddlesEvent::Join(channel) => {
                    this.select(channel.clone(), cx);
                    this.start_huddle(window, cx);
                    cx.notify();
                }
                HuddlesEvent::NewHuddle => {
                    if this.page == MainPage::Huddles {
                        this.page = MainPage::Channel;
                        this.sidebar.update(cx, |s, cx| s.set_home_page(None, cx));
                    }
                    this.start_huddle(window, cx);
                    cx.notify();
                }
                HuddlesEvent::OpenThread(channel, ts) => {
                    this.select(channel.clone(), cx);
                    this.open_thread(channel.clone(), ts.clone(), cx);
                    cx.notify();
                }
                HuddlesEvent::OpenTranscript(call_id, channel) => {
                    this.open_huddle_transcript(
                        call_id.clone(),
                        channel.clone(),
                        None,
                        None,
                        window,
                        cx,
                    );
                }
                HuddlesEvent::Close => {
                    if this.page == MainPage::Huddles {
                        this.page = MainPage::Channel;
                        this.sidebar.update(cx, |s, cx| s.set_home_page(None, cx));
                    }
                    cx.notify();
                }
            },
        ),
        cx.subscribe_in(
            &views.catchup,
            window,
            |this: &mut App, _, event: &CatchUpEvent, window, cx| match event {
                CatchUpEvent::Close => {
                    if this.page == MainPage::CatchUp {
                        this.page = MainPage::Channel;
                        this.sidebar.update(cx, |s, cx| s.set_home_page(None, cx));
                    }
                    cx.notify();
                }
                CatchUpEvent::OpenChannel {
                    workspace,
                    channel,
                    ts,
                } => {
                    this.open_catchup_channel(workspace, channel.clone(), ts.clone(), window, cx);
                }
                CatchUpEvent::OpenThread {
                    workspace,
                    channel,
                    thread_ts,
                } => {
                    this.open_catchup_thread(
                        workspace,
                        channel.clone(),
                        thread_ts.clone(),
                        window,
                        cx,
                    );
                }
                CatchUpEvent::OpenHuddleTranscript {
                    workspace,
                    call_id,
                    channel,
                } => {
                    this.open_catchup_huddle(
                        workspace,
                        call_id.clone(),
                        channel.clone(),
                        window,
                        cx,
                    );
                }
                CatchUpEvent::WindowChanged
                | CatchUpEvent::ScopeChanged
                | CatchUpEvent::Refresh => {
                    this.refresh_catchup(cx);
                }
                CatchUpEvent::MarkCaughtUp => {
                    this.mark_catchup_visited(window, cx);
                }
                CatchUpEvent::Summarize => {
                    this.open_summary_for_catchup(window, cx);
                }
            },
        ),
        cx.subscribe_in(
            &views.directory,
            window,
            |this: &mut App, _, event: &DirectoryEvent, _window, cx| match event {
                DirectoryEvent::OpenProfile(user) => this.open_profile(user.clone(), cx),
                DirectoryEvent::Join(channel) => {
                    if !this.fixtures.sample {
                        this.bridge
                            .send(ChannelCommand::JoinConversation(channel.clone()));
                    }
                    if let Some(joined) = this.fixtures.conversation(channel).cloned() {
                        this.sidebar
                            .update(cx, |sidebar, cx| sidebar.add_channel(joined, cx));
                    }
                }
                DirectoryEvent::Open(channel) => this.select(channel.clone(), cx),
                DirectoryEvent::Close => {
                    if this.page == MainPage::Directory {
                        this.close_full_column_views(cx);
                        this.sync_window_title(cx);
                    }
                    cx.notify();
                }
            },
        ),
        cx.subscribe_in(
            &views.tools_page,
            window,
            |this: &mut App, _, event: &crate::tools_page::ToolsPageEvent, window, cx| match event {
                crate::tools_page::ToolsPageEvent::OpenAppDm(user) => {
                    let dm = this
                        .fixtures
                        .dms
                        .iter()
                        .find(|c| c.user.as_ref() == Some(user))
                        .map(|c| c.id.clone());
                    if let Some(dm) = dm {
                        this.select(dm, cx);
                    } else if this.bridge.store().is_some() {
                        this.bridge.send(ChannelCommand::OpenDm {
                            users: vec![user.clone()],
                        });
                    } else {
                        this.open_profile(user.clone(), cx);
                    }
                }
                crate::tools_page::ToolsPageEvent::OpenChannel(channel) => {
                    this.select(channel.clone(), cx);
                }
                crate::tools_page::ToolsPageEvent::InsertCommand(cmd) => {
                    if this.page == MainPage::Tools {
                        this.page = MainPage::Channel;
                    }
                    this.sidebar.update(cx, |s, cx| s.leave_pages(cx));
                    this.composer.update(cx, |composer, cx| {
                        composer.load_draft(cmd, cx);
                        composer.focus_input(window, cx);
                    });
                    cx.notify();
                }
                crate::tools_page::ToolsPageEvent::RefreshConnectInvites => {
                    if this.fixtures.sample {
                        this.tools_page
                            .update(cx, |tp, cx| tp.set_connect_invites(Ok(Vec::new()), cx));
                    } else {
                        this.bridge.send(ChannelCommand::ListConnectInvites);
                    }
                }
                crate::tools_page::ToolsPageEvent::AcceptConnectInvite {
                    invite_id,
                    suggested_name,
                    is_private,
                } => {
                    this.open_accept_connect_invite_dialog(
                        invite_id.clone(),
                        suggested_name.clone(),
                        *is_private,
                        window,
                        cx,
                    );
                }
                crate::tools_page::ToolsPageEvent::RevokeConnectInvite(invite_id) => {
                    if this.fixtures.sample {
                        notify(
                            "Invitation revoked",
                            "Revoked Slack Connect invitation (demo mode).",
                            window,
                            cx,
                        );
                    } else {
                        this.bridge.send(ChannelCommand::RevokeSharedInvite {
                            invite_id: invite_id.clone(),
                        });
                    }
                }
                crate::tools_page::ToolsPageEvent::Close => {
                    if this.page == MainPage::Tools {
                        this.page = MainPage::Channel;
                    }
                    this.sidebar.update(cx, |s, cx| s.leave_pages(cx));
                    cx.notify();
                }
            },
        ),
        cx.subscribe_in(
            &views.details,
            window,
            |this: &mut App, _, event: &ChannelDetailsEvent, window, cx| {
                this.details_event(event, window, cx);
            },
        ),
        cx.subscribe_in(
            &views.compose,
            window,
            |this: &mut App, _, event: &NewMessageEvent, window, cx| match event {
                NewMessageEvent::Send { channel, content } => {
                    this.select(channel.clone(), cx);
                    this.send(content.clone(), window, cx);
                }
                NewMessageEvent::SendWithFiles {
                    channel,
                    content,
                    files,
                } => {
                    this.select(channel.clone(), cx);
                    this.upload_files(
                        channel.clone(),
                        None,
                        content.clone(),
                        files.clone(),
                        window,
                        cx,
                    );
                }
                NewMessageEvent::OpenDm {
                    users,
                    content,
                    files,
                } => {
                    // If one person was picked and an IM already exists, deliver directly.
                    if let [user] = users.as_slice()
                        && let Some(dm) = this
                            .fixtures
                            .dms
                            .iter()
                            .find(|dm| {
                                dm.kind() == ConversationKind::Im && dm.user.as_ref() == Some(user)
                            })
                            .map(|dm| dm.id.clone())
                    {
                        this.select(dm.clone(), cx);
                        if !files.is_empty() {
                            this.upload_files(dm, None, content.clone(), files.clone(), window, cx);
                        } else if let Some(content) = content {
                            this.send(content.clone(), window, cx);
                        }
                        return;
                    }
                    if this.bridge.store().is_some() {
                        this.pending_dm = Some(messaging::PendingDm {
                            users: users.clone(),
                            content: content.clone(),
                            files: files.clone(),
                        });
                        this.bridge.send(ChannelCommand::OpenDm {
                            users: users.clone(),
                        });
                    } else {
                        notify(
                            "Needs a live workspace",
                            "Sign in to start a new DM or group conversation.",
                            window,
                            cx,
                        );
                    }
                }
                NewMessageEvent::PickEmoji(position) => {
                    this.open_picker(PickerTarget::ComposeView, *position, window, cx);
                }
                NewMessageEvent::PickGif(position) => {
                    this.open_picker_tab(
                        PickerTarget::ComposeView,
                        *position,
                        PickerTab::Gifs,
                        window,
                        cx,
                    );
                }
                NewMessageEvent::SlashCommand { target, invocation } => {
                    if let Some(ch) = target {
                        this.select(ch.clone(), cx);
                    }
                    this.run_slash(invocation, None, window, cx);
                }
                NewMessageEvent::Close => {
                    if this.page == MainPage::Compose {
                        this.page = MainPage::Channel;
                    }
                    cx.notify();
                }
            },
        ),
    ]
}

impl App {
    pub(super) fn route_notification_target(
        &mut self,
        target: helpers::NotificationTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            helpers::NotificationTarget::HuddleInvite {
                workspace, channel, ..
            } => {
                if let Some(ws_ix) = workspace {
                    if !self.rail.contains(&ws_ix) {
                        return;
                    }
                    if ws_ix != self.workspace {
                        self.switch_workspace(ws_ix, window, cx);
                        if self.workspace != ws_ix {
                            return;
                        }
                    }
                    self.select(channel, cx);
                } else {
                    if self.fixtures.conversation(&channel).is_none()
                        && !self.ws.counts.contains_key(&channel)
                        && !self.ws.active_huddles.contains_key(&channel)
                    {
                        let owner = self.slots.iter().enumerate().find_map(|(ix, slot)| {
                            if ix == self.workspace || !self.rail.contains(&ix) {
                                return None;
                            }
                            let in_parked = slot
                                .parked
                                .as_ref()
                                .is_some_and(|p| p.fixtures.conversation(&channel).is_some());
                            let in_counts = slot.state.counts.contains_key(&channel);
                            let in_huddles = slot.state.active_huddles.contains_key(&channel);
                            (in_parked || in_counts || in_huddles).then_some(ix)
                        });
                        if let Some(ws_ix) = owner {
                            self.switch_workspace(ws_ix, window, cx);
                            if self.workspace != ws_ix {
                                return;
                            }
                        }
                    }
                    if self.fixtures.conversation(&channel).is_some()
                        || self.ws.counts.contains_key(&channel)
                        || self.ws.active_huddles.contains_key(&channel)
                    {
                        self.select(channel, cx);
                    }
                }
            }
            helpers::NotificationTarget::Message {
                workspace,
                channel,
                ts,
                thread_ts,
            } => {
                if let Some(ws_ix) = workspace {
                    if !self.rail.contains(&ws_ix) {
                        return;
                    }
                    if ws_ix != self.workspace {
                        self.switch_workspace(ws_ix, window, cx);
                        if self.workspace != ws_ix {
                            return;
                        }
                    }
                } else if self.fixtures.conversation(&channel).is_none()
                    && !self.ws.counts.contains_key(&channel)
                {
                    // Foreground notification tags omit workspace index; if the user switched
                    // workspaces before clicking, locate the workspace that actually owns `channel`
                    // rather than opening a foreign channel ID in the active workspace. A newly
                    // arrived DM/group DM may be in `counts` before its snapshot reload lands.
                    let owner = self.slots.iter().enumerate().find_map(|(ix, slot)| {
                        if ix == self.workspace || !self.rail.contains(&ix) {
                            return None;
                        }
                        let in_parked = slot
                            .parked
                            .as_ref()
                            .is_some_and(|p| p.fixtures.conversation(&channel).is_some());
                        let in_counts = slot.state.counts.contains_key(&channel);
                        (in_parked || in_counts).then_some(ix)
                    });
                    if let Some(ws_ix) = owner {
                        self.switch_workspace(ws_ix, window, cx);
                        if self.workspace != ws_ix {
                            return;
                        }
                    } else if self.slots.len() > 1 {
                        return;
                    }
                }
                self.select(channel.clone(), cx);
                if let Some(root) =
                    thread_ts.filter(|root| !root.as_str().is_empty() && *root != ts)
                {
                    self.messages.update(cx, |list, cx| list.reveal(&root, cx));
                    self.open_thread(channel, root, cx);
                    self.thread.update(cx, |panel, cx| panel.reveal(ts, cx));
                } else {
                    self.messages.update(cx, |list, cx| list.reveal(&ts, cx));
                }
            }
            helpers::NotificationTarget::Later {
                workspace,
                channel,
                ts,
            } => {
                if let Some(ws_ix) = workspace {
                    if !self.rail.contains(&ws_ix) {
                        return;
                    }
                    if ws_ix != self.workspace {
                        self.switch_workspace(ws_ix, window, cx);
                        if self.workspace != ws_ix {
                            return;
                        }
                    }
                } else if ts.as_str() == "file" {
                    let file_id = channel.as_str();
                    let owner = {
                        let later = self.later.read(cx);
                        if later.saved_files_in(self.workspace).contains(file_id) {
                            None
                        } else {
                            (0..self.slots.len()).find(|&ix| {
                                ix != self.workspace
                                    && self.rail.contains(&ix)
                                    && later.saved_files_in(ix).contains(file_id)
                            })
                        }
                    };
                    if let Some(ws_ix) = owner {
                        self.switch_workspace(ws_ix, window, cx);
                        if self.workspace != ws_ix {
                            return;
                        }
                    }
                } else if channel.as_str() != crate::later::PERSONAL_TODO_CHANNEL
                    && self.fixtures.conversation(&channel).is_none()
                    && !self.ws.counts.contains_key(&channel)
                {
                    let owner = self.slots.iter().enumerate().find_map(|(ix, slot)| {
                        if ix == self.workspace || !self.rail.contains(&ix) {
                            return None;
                        }
                        let in_parked = slot
                            .parked
                            .as_ref()
                            .is_some_and(|p| p.fixtures.conversation(&channel).is_some());
                        let in_counts = slot.state.counts.contains_key(&channel);
                        (in_parked || in_counts).then_some(ix)
                    });
                    if let Some(ws_ix) = owner {
                        self.switch_workspace(ws_ix, window, cx);
                        if self.workspace != ws_ix {
                            return;
                        }
                    } else if self.slots.len() > 1 {
                        return;
                    }
                }
                if channel.as_str() == crate::later::PERSONAL_TODO_CHANNEL || ts.as_str() == "file"
                {
                    self.open_later(cx);
                    return;
                }
                let thread_root = self
                    .later
                    .read(cx)
                    .thread_root_for(self.workspace, &channel, &ts)
                    .or_else(|| {
                        self.fixtures
                            .messages
                            .get(&channel)
                            .into_iter()
                            .flatten()
                            .find(|m| m.ts == ts)
                            .and_then(|m| m.thread_ts.as_ref())
                            .filter(|root| !root.as_str().is_empty() && **root != ts)
                            .cloned()
                    })
                    .or_else(|| {
                        self.fixtures
                            .threads
                            .iter()
                            .find(|((ch, _), replies)| {
                                *ch == channel && replies.iter().any(|m| m.ts == ts)
                            })
                            .map(|((_, root), _)| root.clone())
                            .filter(|root| !root.as_str().is_empty() && *root != ts)
                    });
                self.select(channel.clone(), cx);
                if let Some(root) = thread_root {
                    self.messages.update(cx, |list, cx| list.reveal(&root, cx));
                    self.open_thread(channel, root, cx);
                    self.thread.update(cx, |panel, cx| panel.reveal(ts, cx));
                } else {
                    self.messages.update(cx, |list, cx| list.reveal(&ts, cx));
                }
            }
        }
    }
}

fn install_os_and_lifecycle_hooks(app: &Entity<App>, window: &mut Window, cx: &mut gpui::App) {
    // Route member-hover-card trigger reports (mention pills, author names) to this root.
    hover_card::init(app, window, cx);
    // Clicking a macOS notification banner activates the window, opens its conversation,
    // and scrolls to + highlights the triggering message.
    let notif_app = app.downgrade();
    let notif_window = window.window_handle();
    cx.on_system_notification_response(move |response, cx| {
        if is_catchup_notification_tag(&response.tag) {
            cx.activate(true);
            let _ = notif_window.update(cx, |_, window, cx| {
                window.activate_window();
                let _ = notif_app.update(cx, |app, cx| {
                    app.open_catchup(window, cx);
                });
            });
            return;
        }
        let Some(target) = parse_notification_target(&response.tag) else {
            return;
        };
        cx.activate(true);
        let _ = notif_window.update(cx, |_, window, cx| {
            window.activate_window();
            let _ = notif_app.update(cx, |app, cx| {
                app.route_notification_target(target, window, cx);
            });
        });
    });
    // Match official Slack: on macOS closing the main window hides the app (so Dock / Spotlight /
    // menu bar reopen it without dropping the WebSocket or active huddle, while Cmd+Q quits). On
    // Linux/Windows, hide only when a system tray is supported and `close_to_tray` is enabled;
    // otherwise leave any active huddle and quit cleanly so no 0-window process is left behind.
    let close_app = app.downgrade();
    window.on_window_should_close(cx, move |_window, cx| {
        let hide_on_close = close_app.upgrade().is_some_and(|a| {
            let app = a.read(cx);
            should_hide_main_window_on_close(
                cx.platform_info().is_mac(),
                app.os.supports_status_bar(),
                app.preferences.read(cx).settings().close_to_tray,
            )
        });
        if hide_on_close {
            cx.hide();
            false
        } else {
            if let Some(a) = close_app.upgrade() {
                a.update(cx, |app, cx| {
                    if app.huddle_session.is_some() {
                        app.leave_huddle(cx);
                    }
                });
            }
            cx.quit();
            true
        }
    });
    // Graceful app quit cleanup: whenever Slackless quits (Cmd+Q, Menu Quit, Status Bar Quit,
    // Dock Quit, OS logout, or SIGTERM/SIGINT), immediately send `Command::Shutdown` to EVERY
    // live core bridge up-front, then join their threads in parallel (huddle owner prioritized)
    // inside GPUI's quit budget so later workspaces never miss Chime `LEAVE`.
    let quit_app = app.downgrade();
    let quit_sub = cx.on_app_quit(move |cx| {
        let mut join_tasks: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
        if let Some(a) = quit_app.upgrade() {
            let app = a.read(cx);
            let owner = app.huddle_owner;
            // Phase 1: signal ALL bridges synchronously before joining any thread.
            app.bridge.send_shutdown();
            for parked in app.slots.iter().filter_map(|slot| slot.bridge.as_ref()) {
                parked.send_shutdown();
            }
            // Phase 2: collect join handles, prioritizing the huddle-owning workspace first.
            if owner == Some(app.workspace)
                && let Some(t) = app.bridge.join_shutdown_task()
            {
                join_tasks.push(t);
            }
            for (ix, slot) in app.slots.iter().enumerate() {
                if owner == Some(ix)
                    && let Some(t) = slot
                        .bridge
                        .as_ref()
                        .and_then(CoreBridge::join_shutdown_task)
                {
                    join_tasks.push(t);
                }
            }
            if owner != Some(app.workspace)
                && let Some(t) = app.bridge.join_shutdown_task()
            {
                join_tasks.push(t);
            }
            for (ix, slot) in app.slots.iter().enumerate() {
                if owner != Some(ix)
                    && let Some(t) = slot
                        .bridge
                        .as_ref()
                        .and_then(CoreBridge::join_shutdown_task)
                {
                    join_tasks.push(t);
                }
            }
        }
        let bg = cx.background_executor().clone();
        async move {
            if join_tasks.is_empty() {
                return;
            }
            let (done_tx, done_rx) = futures::channel::oneshot::channel::<()>();
            let _ = std::thread::Builder::new()
                .name("slackless-shutdown".into())
                .spawn(move || {
                    let handles: Vec<_> = join_tasks
                        .into_iter()
                        .filter_map(|task| std::thread::Builder::new().spawn(task).ok())
                        .collect();
                    for h in handles {
                        let _ = h.join();
                    }
                    let _ = done_tx.send(());
                });
            // Stay inside GPUI's 200ms `SHUTDOWN_TIMEOUT` so `app_will_quit` resolves cleanly
            // without timing out while `slackless-shutdown` flushes Chime `LEAVE`.
            let timeout = bg.timer(Duration::from_millis(160));
            futures::pin_mut!(done_rx);
            futures::pin_mut!(timeout);
            let _ = futures::future::select(done_rx, timeout).await;
        }
    });
    app.update(cx, |app, _| {
        app._subscriptions.push(quit_sub);
    });
    // Event-driven OS monitors (`F-SHELL-168`, mouse Back/Forward, screen lock). Skipped
    // under `#[cfg(test)]` because these install process-global callbacks whose senders would
    // be dropped across parallel `#[gpui::test]` threads, waking another test's scheduler.
    #[cfg(not(test))]
    {
        use futures::StreamExt as _;
        let (status_tx, mut status_rx) = futures::channel::mpsc::unbounded::<StatusBarAction>();
        platform::install_status_bar_action_monitor(move |action| {
            let _ = status_tx.unbounded_send(action);
        });
        let status_app = app.downgrade();
        let status_window = window.window_handle();
        cx.spawn(async move |cx| {
            while let Some(action) = status_rx.next().await {
                match action {
                    StatusBarAction::ShowWindow => {
                        let _ = status_window.update(cx, |_, window, cx| {
                            cx.activate(true);
                            window.activate_window();
                        });
                    }
                    StatusBarAction::SwitchWorkspace(ix) => {
                        let _ = status_window.update(cx, |_, window, cx| {
                            cx.activate(true);
                            window.activate_window();
                            let _ = status_app.update(cx, |app, cx| {
                                app.switch_workspace_at(ix, window, cx);
                            });
                        });
                    }
                    StatusBarAction::ToggleDnd => {
                        let _ = status_window.update(cx, |_, _, cx| {
                            let _ = status_app.update(cx, |app, cx| {
                                let until = (!app.ws.self_state.paused())
                                    .then(|| crate::messages::now_secs() + 3_600);
                                app.set_manual_dnd(until, cx);
                            });
                        });
                    }
                    StatusBarAction::Quit => {
                        cx.update(|cx| cx.quit());
                        break;
                    }
                }
            }
        })
        .detach();

        // Catch macOS swipe-based mouse Back/Forward events that GPUI drops (`phase == None`).
        let (nav_tx, mut nav_rx) = futures::channel::mpsc::unbounded::<MouseNavDirection>();
        platform::install_mouse_nav_monitor(move |dir| {
            let _ = nav_tx.unbounded_send(dir);
        });
        let nav_app = app.downgrade();
        let nav_window = window.window_handle();
        cx.spawn(async move |cx| {
            while let Some(dir) = nav_rx.next().await {
                let _ = nav_window.update(cx, |_, window, cx| {
                    let _ = nav_app.update(cx, |app, cx| match dir {
                        MouseNavDirection::Back => app.go_back(window, cx),
                        MouseNavDirection::Forward => app.go_forward(window, cx),
                    });
                });
            }
        })
        .detach();

        // Auto-leave active native huddle when the macOS screen locks (`F-COLLAB-059`).
        let (lock_tx, mut lock_rx) = futures::channel::mpsc::unbounded::<()>();
        platform::install_screen_lock_monitor(move || {
            let _ = lock_tx.unbounded_send(());
        });
        let lock_app = app.downgrade();
        cx.spawn(async move |cx| {
            while lock_rx.next().await.is_some() {
                let _ = lock_app.update(cx, |app, cx| {
                    if app.huddle_session.is_some()
                        && app.preferences.read(cx).settings().huddle_leave_on_lock
                    {
                        app.leave_huddle(cx);
                    }
                });
            }
        })
        .detach();

        // Wake RTM connections immediately when macOS wakes from system or display sleep so
        // high backoff waits or half-open sockets recover promptly after opening the lid.
        let (wake_tx, mut wake_rx) = futures::channel::mpsc::unbounded::<()>();
        platform::install_system_wake_monitor(move || {
            let _ = wake_tx.unbounded_send(());
        });
        let wake_app = app.downgrade();
        cx.spawn(async move |cx| {
            while wake_rx.next().await.is_some() {
                let _ = wake_app.update(cx, |app, _cx| {
                    app.bridge.send(WorkspaceCommand::SystemWake);
                    for slot in &app.slots {
                        if let Some(bridge) = &slot.bridge {
                            bridge.send(WorkspaceCommand::SystemWake);
                        }
                    }
                });
            }
        })
        .detach();
    }
}

fn hydrate_initial_channel(app: &Entity<App>, window: &mut Window, cx: &mut gpui::App) {
    app.update(cx, |app, cx| {
        // Hydrate every persisted preference (composer, search, timezone, media policy, nav) and
        // push non-default privacy flags (`stealth_mode`, `huddle_save_transcripts`) to ALL core
        // bridges BEFORE frame-0 `mark_read` so Stealth Mode never leaks a read receipt on launch.
        let (stealth_mode, save_huddle_transcripts) = {
            let s = app.preferences.read(cx).settings();
            (s.stealth_mode, s.huddle_save_transcripts)
        };
        if stealth_mode {
            app.bridge.send(WorkspaceCommand::SetStealthMode(true));
            for slot in &app.slots {
                if let Some(bridge) = &slot.bridge {
                    bridge.send(WorkspaceCommand::SetStealthMode(true));
                }
            }
        }
        if !save_huddle_transcripts {
            app.bridge
                .send(WorkspaceCommand::SetSaveHuddleTranscripts(false));
            for slot in &app.slots {
                if let Some(bridge) = &slot.bridge {
                    bridge.send(WorkspaceCommand::SetSaveHuddleTranscripts(false));
                }
            }
        }
        app.apply_preferences(window, cx);
        app.push_self_state(cx);
        app.sync_saved(cx);
        app.sync_later_count(cx);
        app.sync_badge(cx);
        let channel = app.channel.clone();
        // Cold-launch frame-0 preload: read the initial channel's newest viewport page
        // synchronously (80 msgs on the read-only WAL connection, <1ms) so frame 0 renders
        // immediately without a redundant second SQLite read right after.
        let (initial_history, floor_state) = app.bridge.history_sync_with_floor(&channel);
        if !initial_history.is_empty() {
            app.resolve_named_users(&initial_history);
            let newest = initial_history.last().map(|m| m.ts.clone());
            let (mark_read_mode, no_bg_mark_read) = {
                let settings = app.preferences.read(cx).settings();
                (settings.mark_read, settings.no_bg_mark_read)
            };
            let drop_below = floor_state.as_ref().map(|s| &s.floor);
            app.messages.update(cx, |list, cx| {
                list.set_conversation(channel.clone(), cx);
                list.set_history_with_floor(channel.clone(), initial_history, drop_below, cx);
                if mark_read_mode == 0 {
                    list.scroll_to_unread_once(cx);
                }
            });
            let allow_mark = mark_read_mode != 2 && (!no_bg_mark_read || app.window_active);
            if allow_mark && let Some(newest) = newest {
                app.mark_read(&channel, newest, cx);
            }
            if let Some(state) = floor_state
                && !state.tail_verified
                && !app.is_connection_offline()
                && app.bridge.is_live()
                && app.ws.initial_history_requested.insert(channel.clone())
            {
                app.bridge
                    .send(ChannelCommand::FetchLatestHistory(channel.clone()));
            }
        } else {
            app.load_history(&channel, cx);
        }
        app.load_draft(cx);
        app.sync_composer_placeholder(cx);
        app.update_menus(cx);
        app.sync_window_title_in(window);
    });
    // Startup + once-daily automatic update check (`F-SHELL-163`) on stamped CalVer `.app`
    // releases only — skipped on local dev builds (`0.1.0` / `-dev`) and unbundled runs.
    if !app.read(cx).fixtures.sample
        && crate::updater::current_app_bundle().is_some()
        && !crate::updater::is_dev_build()
    {
        const DAILY_UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
        let upd_app = app.downgrade();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            loop {
                let alive = upd_app
                    .update(cx, |app, cx| {
                        app.check_for_updates(false, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                cx.background_executor()
                    .timer(DAILY_UPDATE_CHECK_INTERVAL)
                    .await;
            }
        })
        .detach();
    }
}

impl App {
    #[cfg(test)]
    pub fn new(
        fixtures: Arc<Fixtures>,
        bridge: CoreBridge,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Entity<App> {
        Self::new_multi(fixtures, vec![bridge], window, cx)
    }

    pub fn new_multi(
        fixtures: Arc<Fixtures>,
        mut bridges: Vec<CoreBridge>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Entity<App> {
        if bridges.is_empty() {
            bridges.push(CoreBridge::offline());
        }
        let app = cx.new(|cx| {
            let mut bridge = bridges.remove(0);
            // Slot 0 is shown (its bridge is `bridge`); every other workspace keeps its own
            // bridge in its slot. A snapshot without teams still gets one slot.
            let mut background = bridges.into_iter();
            let teams = if fixtures.rail_workspaces().is_empty() {
                vec![Team::default()]
            } else {
                fixtures.rail_workspaces().to_vec()
            };
            let mut slots: Vec<WorkspaceSlot> = (teams.into_iter().enumerate())
                .map(|(ix, team)| {
                    let bridge = if ix == 0 { None } else { background.next() };
                    let saved_self = bridge
                        .as_ref()
                        .and_then(|bridge| bridge.read_local(&crate::bridge::SELF_STATE));
                    WorkspaceSlot {
                        team,
                        bridge,
                        parked: None,
                        state: WorkspaceState::default().with_self(saved_self),
                        activity_unread: 0,
                    }
                })
                .collect();
            let rail = (0..slots.len()).collect();
            // Read all workspace `local_state` keys once (1 SQLite query instead of ~10).
            let local = bridge.all_local();
            // Like Slack, reopen the conversation that was open last; a fresh store falls back
            // to the sidebar's first conversation until the user picks one.
            let restored = LAST_CONVERSATION
                .read(&local)
                .filter(|channel| fixtures.conversation(channel).is_some());
            let chosen = restored.is_some();
            let channel = restored.unwrap_or_else(|| first_conversation(&fixtures));
            let archive = bridge
                .read_store_clone()
                .or_else(|| fixture_archive(&fixtures));
            let views = build_workspace(&fixtures, &slots[0].team, archive, &channel, window, cx);
            let workspace_subscriptions = subscribe_workspace(&views, window, cx);
            let WorkspaceViews {
                sidebar,
                messages,
                thread,
                results,
                browser,
                profile,
                switcher,
            } = views;
            let composer = Composer::new("Message".into(), fixtures.clone(), window, cx);
            let search = cx.new(|cx| InputState::new(window, cx).placeholder(SEARCH_PLACEHOLDER));
            let search_menu = SearchMenu::new(fixtures.clone(), search.clone(), cx);
            // The search panel's remembered state, restored at launch like Slack's: the
            // recent searches, both toggles and the recently visited conversations.
            if let Some(history) = SEARCH_HISTORY.read(&local) {
                search_menu.update(cx, |menu, cx| menu.set_history(history, cx));
            }
            if let Some(on) = SEARCH_HISTORY_SHOWN.read(&local) {
                search_menu.update(cx, |menu, cx| menu.set_history_shown(on, cx));
            }
            if let Some(on) = SEARCH_FILTERS_SHOWN.read(&local) {
                search_menu.update(cx, |menu, cx| menu.set_filters_shown(on, cx));
            }
            let restored_recent = RECENT_PLACES
                .read(&local)
                .unwrap_or_default()
                .into_iter()
                .filter(|channel| fixtures.conversation(channel).is_some())
                .collect();
            let (preferences, applied_theme, color_mode, saved_settings, explicit_palette) =
                restore_initial_preferences(&fixtures, &bridge, &local, window, cx);
            let status_picker = StatusPicker::new(fixtures.clone(), window, cx);
            let user_menu = UserMenu::new(fixtures.clone(), cx);
            let emoji_picker = EmojiPicker::new(fixtures.clone(), window, cx);
            let persisted_freq = FREQUENT_EMOJI.read(&local);
            let persisted_tone = EMOJI_TONE.read(&local);
            if persisted_freq.is_some() || persisted_tone.is_some() {
                emoji_picker.update(cx, |picker, cx| {
                    picker.restore(persisted_freq, persisted_tone, cx);
                });
            }
            let drafts = DraftsView::new(cx);
            if let Some(saved_drafts) = DRAFTS.read(&local) {
                let entries: Vec<Entry> = saved_drafts
                    .into_iter()
                    .map(|d| Entry {
                        id: None,
                        workspace: 0,
                        channel: d.channel,
                        thread_ts: None,
                        label: d.label,
                        text: d.text,
                        at: d.at,
                    })
                    .collect();
                drafts.update(cx, |view, cx| view.load_drafts(entries, cx));
            }
            let later = LaterView::new(cx);
            later.update(cx, |later, cx| {
                later.mark_todos_hydrated(0);
                if let Some(raw) = local.get(crate::later::LATER_TODOS_LOCAL_KEY) {
                    later.import_local_todos(0, raw, cx);
                }
            });
            let threads = ThreadsView::new(fixtures.clone(), window, cx);
            let unreads = UnreadsView::new(fixtures.clone(), cx);
            let catchup = CatchUpView::new(cx);
            let activity = ActivityFeed::new(fixtures.clone(), cx);
            if let Some(saved_views) = ACTIVITY_VIEWS.read(&local) {
                activity.update(cx, |view, cx| view.restore_added_views(saved_views, cx));
            }
            let files_page = FilesPage::new(fixtures.clone(), window, cx);
            let huddles = HuddlesView::new(fixtures.clone(), cx);
            let directory = DirectoryView::new(fixtures.clone(), window, cx);
            let tools_page = crate::tools_page::ToolsPage::new(fixtures.clone(), window, cx);
            let compose = NewMessageView::new(fixtures.clone(), window, cx);
            let details = ChannelDetails::new(fixtures.clone(), window, cx);
            let canvas_search = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Find in canvas…")
                    .auto_grow(1, 1)
            });
            let list_search = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("Filter list items…")
                    .auto_grow(1, 1)
            });
            let app_home_kit = cx.new(|_| crate::blockkit::BlockKitState::default());
            let modal_stack =
                dialogs::modal::AppModalStack::new(fixtures.clone(), cx.weak_entity(), cx);
            if fixtures.sample {
                later.update(cx, |later, cx| later.seed(0, &fixtures, cx));
            }

            bind_app_keybindings(cx);
            let focus = cx.focus_handle();
            focus.focus(window, cx);

            let feature_views = FeatureViews {
                search,
                search_menu,
                composer,
                preferences,
                status_picker,
                user_menu,
                emoji_picker,
                drafts,
                later,
                threads,
                unreads,
                catchup,
                activity,
                files_page,
                huddles,
                directory,
                tools_page,
                compose,
                details,
                canvas_search,
                list_search,
            };

            let mut subscriptions = wire_window_and_input_subscriptions(window, cx);
            subscriptions.push(bridge.subscribe_in(
                window,
                cx,
                |this: &mut App, event, window, cx| {
                    this.on_workspace_event(0, event, window, cx);
                },
            ));
            subscriptions.push(bridge.subscribe_huddle_media_in(
                window,
                cx,
                |this: &mut App, event, window, cx| {
                    this.on_huddle_media_event(0, event, window, cx);
                },
            ));
            subscriptions.extend(wire_feature_view_subscriptions(&feature_views, window, cx));
            // Subscribe to every background workspace's EventHub (and dedicated HuddleMediaHub)
            // so unread/mention badges, team metadata, and active huddle media stay live across
            // workspace switches. Each names its workspace by slot, which a reorder never moves.
            for (ws_ix, slot) in slots.iter_mut().enumerate() {
                if let Some(bg_bridge) = slot.bridge.as_mut() {
                    subscriptions.push(bg_bridge.subscribe_in(
                        window,
                        cx,
                        move |this: &mut App, event, window, cx| {
                            this.on_workspace_event(ws_ix, event, window, cx);
                        },
                    ));
                    subscriptions.push(bg_bridge.subscribe_huddle_media_in(
                        window,
                        cx,
                        move |this: &mut App, event, window, cx| {
                            this.on_huddle_media_event(ws_ix, event, window, cx);
                        },
                    ));
                }
            }
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(REMINDER_POLL).await;
                    if this
                        .update_in(cx, |app, window, cx| {
                            app.fire_reminders(window, cx);
                            app.check_daily_catchup_reminder(window, cx);
                            app.expire_focus(window, cx);
                            app.poll_calendar_status(window, cx);
                            app.poll_idle_presence();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();

            // A first live launch has no conversations yet; hydrate brings them (reload_live).
            if !channel.as_str().is_empty() {
                bridge.send(ChannelCommand::OpenConversation(channel.clone()));
            }
            demo(&results, window, cx);
            // The fixture-derived feed lights the rail tile before any live fetch lands.
            let unread = feature_views.activity.read(cx).unread_count();
            let draft_count = feature_views.drafts.read(cx).draft_count_for(0);
            let saved_section_prefs = bridge.section_prefs();
            sidebar.update(cx, |sidebar, cx| {
                sidebar.set_activity_unread(unread, cx);
                sidebar.set_draft_count(draft_count, cx);
                if let Some(prefs) = saved_section_prefs {
                    sidebar.restore_section_prefs(prefs, cx);
                }
            });

            let initial_outbox = bridge.outbox_sync();
            if !initial_outbox.is_empty() {
                thread.update(cx, |panel, cx| panel.set_outbox(initial_outbox.clone(), cx));
            }
            let (cached_member_counts, cached_app_counts) =
                CHANNEL_COUNTS_CACHE.read(&local).unwrap_or_default();
            let cached_bots = fixtures.bots.clone();
            let FeatureViews {
                search,
                search_menu,
                composer,
                preferences,
                status_picker,
                user_menu,
                emoji_picker,
                drafts,
                later,
                threads,
                unreads,
                catchup,
                activity,
                files_page,
                huddles,
                directory,
                tools_page,
                compose,
                details,
                canvas_search,
                list_search,
            } = feature_views;
            let app_handle = cx.entity();
            let top_bar = TopBarView::new(&app_handle, &search, &preferences, cx);
            let workspace_switcher = WorkspaceSwitcherView::new(sidebar.clone(), cx);
            let tab_rail = TabRailView::new(sidebar.clone(), cx);
            let channel_chrome = ChannelChromeView::new(&app_handle, sidebar.clone(), cx);
            subscriptions.push(cx.observe_self(|this, cx| this.sync_chrome_sidebar(cx)));
            App {
                fixtures,
                bridge,
                slots,
                rail,
                workspace: 0,
                workspace_epoch: 0,
                ws: WorkspaceState {
                    chosen,
                    bots: cached_bots,
                    member_counts: cached_member_counts,
                    app_counts: cached_app_counts,
                    outbox: initial_outbox,
                    explicit_palette,
                    ..Default::default()
                }
                .with_self(crate::bridge::SELF_STATE.read(&local)),
                channel,
                sidebar,
                top_bar,
                workspace_switcher,
                tab_rail,
                channel_chrome,
                messages,
                composer,
                thread,
                search,
                search_menu,
                search_menu_open: false,
                results,
                browser,
                page: MainPage::Channel,
                activity_split: ActivitySplit::Closed,
                later_from_saved: false,
                right_pane: RightPane::None,
                tab: ConversationTab::Messages,
                huddle_session: None,
                huddle_owner: None,
                huddle_state: None,
                _huddle_state_sub: None,
                huddle_dock: None,
                huddle_popout: WindowSlot::Closed,
                huddle_floating_panel: WindowSlot::Closed,
                huddle_leaving_call: None,
                _huddle_dock_sub: None,
                huddle_invite: None,
                huddle_invite_owner: None,
                huddle_invite_ring_task: None,
                huddle_invite_expire_task: None,
                _huddle_invite_sub: None,
                huddle_alone_music_task: None,
                preferences,
                prefs_window: WindowSlot::Closed,
                applied_theme,
                pane_focus: 2,
                color_mode,
                saved_settings,
                profile,
                calendar_sync_ticks: 0,
                idle_presence: crate::status::IdlePresenceTracker::default(),
                status_picker,
                user_menu,
                user_menu_open: false,
                switcher,
                active_modal: None,
                emoji_picker,
                picker: None,
                profile_hover: hover_card::Lifecycle::default(),
                link_hover: hover_card::LinkLifecycle::default(),
                remind_menu: None,
                image_viewer: None,
                _viewer_sub: None,
                drafts,
                in_flight_schedules: Vec::new(),
                later,
                threads,
                unreads,
                catchup,
                catchup_generation: 0,
                unreads_fetched: HashSet::new(),
                unreads_refresh: LiveRefresh::default(),
                activity,
                files_page,
                huddles,
                directory,
                tools_page,
                compose,
                details,
                pending_dm: None,
                last_right_pane: None,
                canvas_search,
                canvas_query: String::new(),
                list_search,
                list_query: String::new(),
                list_sort: None,
                app_home_kit,
                modal_stack,
                workflow_details: None,
                fixture_bookmarks: HashMap::new(),
                #[cfg(test)]
                os: Rc::new(platform::noop()),
                #[cfg(not(test))]
                os: Rc::new(platform::current()),
                badge: None,
                badge_label: None,
                last_status_bar: None,
                window_active: window.is_window_active(),
                recent_notified_tags: Vec::new(),
                window_handle: window.window_handle(),
                window_title: String::new(),
                window_title_page: MainPage::Channel,
                window_state_save: gpui::Task::ready(()),
                history_generation: 0,
                pending_remote_jump: None,
                thread_generation: 0,
                reload_generation: 0,
                reload_task: gpui::Task::ready(()),
                prefetch_channel: None,
                prefetch_task: gpui::Task::ready(()),
                open_members: None,
                members_hover: (false, false),
                channel_people: None,
                connect_orgs: Vec::new(),
                back: Vec::new(),
                forward: Vec::new(),
                recent: restored_recent,
                menu_bar: None,
                typing: HashMap::new(),
                typing_expiry: gpui::Task::ready(()),
                sound: None,
                sound_fetch: gpui::Task::ready(()),
                sound_choice: None,
                pause_on_status: None,
                focus,
                main_selection_pane: crate::messages::SelectionPaneId::default(),
                side_selection_pane: crate::messages::SelectionPaneId::new(),
                update_state: crate::updater::UpdateState::Idle,
                available_update: None,
                update_dismissed: None,
                workspace_subscriptions,
                _subscriptions: subscriptions,
            }
        });
        let dispatch_app = app.downgrade();
        let provider_app = app.downgrade();
        let has_tr_app = app.downgrade();
        crate::media::install_transcription_dispatcher(
            move |file_id, local_path, provider, cx| {
                let _ = dispatch_app.update(cx, |app, _| {
                    app.bridge.send(CollabCommand::TranscribeMediaFile {
                        file_id,
                        local_path,
                        provider,
                    });
                });
            },
            move |cx| {
                provider_app
                    .upgrade()
                    .map(|a| {
                        a.read(cx)
                            .preferences
                            .read(cx)
                            .settings()
                            .transcription_provider()
                    })
                    .unwrap_or(slackless_core::huddle::TranscriptionProvider::SlackBuiltIn)
            },
            move |file_id, cx| {
                has_tr_app
                    .upgrade()
                    .is_some_and(|a| a.read(cx).fixtures.file_transcript(file_id).is_some())
            },
            cx,
        );
        install_os_and_lifecycle_hooks(&app, window, cx);
        hydrate_initial_channel(&app, window, cx);
        app
    }
}

#[cfg(test)]
mod close_behavior_tests {
    use super::should_hide_main_window_on_close;

    #[test]
    fn macos_always_hides_main_window_while_non_mac_respects_tray_capability_and_setting() {
        assert!(should_hide_main_window_on_close(true, true, true));
        assert!(should_hide_main_window_on_close(true, true, false));
        assert!(should_hide_main_window_on_close(true, false, false));

        assert!(should_hide_main_window_on_close(false, true, true));
        assert!(!should_hide_main_window_on_close(false, true, false));
        assert!(!should_hide_main_window_on_close(false, false, true));
        assert!(!should_hide_main_window_on_close(false, false, false));
    }

    #[gpui_kit::gpui::test]
    fn directory_join_sends_join_conversation_command_in_live_mode(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::sync::Mutex;

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{TeamId, User};

        use super::*;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let team_id = TeamId::from("T0DIR");
        let joined_ch = ChannelId::from("C0GEN");
        let unjoined_ch = ChannelId::from("C0DIRJOIN");
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_team(
                &team_id,
                &Team {
                    id: team_id.clone(),
                    name: "Dir Co".into(),
                    domain: "dirco".into(),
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
                    name: Some("updates".into()),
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
            workspace_url: "https://dirco.slack.com".into(),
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
            let directory = app.read(cx).directory.clone();
            directory.update(cx, |_, cx| {
                cx.emit(DirectoryEvent::Join(unjoined_ch.clone()));
            });
        });
        vcx.run_until_parked();

        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Channel(ChannelCommand::JoinConversation(ch)) if *ch == unjoined_ch
            )),
            "DirectoryEvent::Join must send ChannelCommand::JoinConversation, got {cmds:?}"
        );
    }

    #[gpui_kit::gpui::test]
    fn closing_later_drafts_and_search_resets_rail_highlight_and_window_title(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;

        use super::*;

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

        // 1. LaterEvent::Close must reset rail highlight (Todos -> Home) and window title.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.open_later(cx));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Later);
            assert_eq!(a.sidebar.read(cx).active_nav(), NavItem::Todos);
            assert!(a.window_title.starts_with("To-dos"));
            let later = a.later.clone();
            later.update(cx, |_, cx| cx.emit(LaterEvent::Close));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert_eq!(
                a.sidebar.read(cx).active_nav(),
                NavItem::Home,
                "LaterEvent::Close must reset sidebar rail highlight to Home"
            );
            assert!(
                !a.window_title.starts_with("To-dos"),
                "LaterEvent::Close must restore conversation window title, got {:?}",
                a.window_title
            );
        });

        // 2. DraftsEvent::Close must reset page and window title.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_drafts(cx);
                app.sync_window_title_in(window);
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Drafts);
            assert!(a.window_title.starts_with("Drafts & sent"));
            let drafts = a.drafts.clone();
            drafts.update(cx, |_, cx| cx.emit(DraftsEvent::Close));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert!(
                !a.window_title.starts_with("Drafts & sent"),
                "DraftsEvent::Close must restore conversation window title, got {:?}",
                a.window_title
            );
        });

        // 3. SearchEvent::Close must reset page and window title.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.run_message_search("deploy".into(), cx));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Search);
            assert!(a.window_title.starts_with("Search Results"));
            let results = a.results.clone();
            results.update(cx, |_, cx| cx.emit(SearchEvent::Close));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert!(
                !a.window_title.starts_with("Search Results"),
                "SearchEvent::Close must restore conversation window title, got {:?}",
                a.window_title
            );
        });

        // 4. DirectoryEvent::Close must reset page, sidebar home highlight, and window title.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_directory(cx);
                app.sync_window_title_in(window);
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Directory);
            assert!(
                a.window_title.starts_with("Home - "),
                "Directory page should title window as Home, got {:?}",
                a.window_title
            );
            let directory = a.directory.clone();
            directory.update(cx, |_, cx| cx.emit(DirectoryEvent::Close));
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert_eq!(
                a.sidebar.read(cx).active_nav(),
                NavItem::Home,
                "DirectoryEvent::Close must reset sidebar rail highlight to Home"
            );
            assert!(
                !a.window_title.starts_with("Home - "),
                "DirectoryEvent::Close must restore conversation window title, got {:?}",
                a.window_title
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn route_notification_target_opens_thread_replies_and_unvisited_later_workspace(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;

        use super::*;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let fx = fixtures::load();
        let ws0_ch = fx
            .channels
            .first()
            .map(|c| c.id.clone())
            .expect("ws0 channel");
        let ws1_fx = fixtures::workspace(1);
        let ws1_ch = ws1_fx
            .channels
            .first()
            .map(|c| c.id.clone())
            .expect("ws1 channel");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                // 1. Foreground thread reply tag `msg:<ch>:<ts>:<thread_ts>` opens the thread panel.
                let fg_tag = format!("msg:{ws0_ch}:1700.002:1700.001");
                let fg_target = parse_notification_target(&fg_tag).expect("fg thread tag");
                a.route_notification_target(fg_target, window, cx);
                assert_eq!(a.workspace, 0);
                assert_eq!(a.channel, ws0_ch);
                assert_eq!(a.right_pane, RightPane::Thread);
                assert_eq!(
                    a.thread.read(cx).open_thread(),
                    Some((ws0_ch.clone(), Ts::from("1700.001"))),
                    "msg thread tag must open thread panel on root ts"
                );

                // 2. Unvisited background workspace `later:<ws>:<ch>:<ts>` switches directly
                //    even when `slot.parked` is None.
                assert!(
                    a.slots[1].parked.is_none(),
                    "precondition: workspace 1 has not been visited yet"
                );
                let later_tag = format!("later:1:{ws1_ch}:1700.003");
                let later_target = parse_notification_target(&later_tag).expect("later tag");
                a.route_notification_target(later_target, window, cx);
                assert_eq!(
                    a.workspace, 1,
                    "workspace-scoped Later tag must switch directly to unvisited workspace 1"
                );
                assert_eq!(
                    a.channel, ws1_ch,
                    "workspace-scoped Later tag must select target channel in workspace 1"
                );

                // 3. Switch back to workspace 0, then click a `bg:1:<ch>:<ts>:<thread_ts>` tag.
                a.switch_workspace(0, window, cx);
                assert_eq!(a.workspace, 0);
                let bg_tag = format!("bg:1:{ws1_ch}:1700.002:1700.001");
                let bg_target = parse_notification_target(&bg_tag).expect("bg thread tag");
                a.route_notification_target(bg_target, window, cx);
                assert_eq!(a.workspace, 1);
                assert_eq!(a.channel, ws1_ch);
                assert_eq!(a.right_pane, RightPane::Thread);
                assert_eq!(
                    a.thread.read(cx).open_thread(),
                    Some((ws1_ch.clone(), Ts::from("1700.001"))),
                    "bg thread tag must switch workspace and open thread panel on root ts"
                );

                // 4. Saved-file Later reminder tag `later:<ws>:<file_id>:file` switches to the
                //    target workspace and opens Later rather than selecting the file ID as a channel.
                a.switch_workspace(0, window, cx);
                assert_eq!(a.workspace, 0);
                let file_target =
                    parse_notification_target("later:1:F0123:file").expect("later file tag");
                a.route_notification_target(file_target, window, cx);
                assert_eq!(
                    a.workspace, 1,
                    "saved-file Later tag must switch to target workspace"
                );
                assert_eq!(
                    a.page,
                    MainPage::Later,
                    "saved-file Later tag must open Later view"
                );
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn unreads_keys_and_viewer_keys_respect_dialogs_overlays_and_secondary_windows(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;

        use super::*;

        struct SecondaryWindow;
        impl Render for SecondaryWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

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

        // 1. unreads_keys must NOT mark a channel read on Escape when a dialog or right pane is open.
        let unreads_before = vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_unreads(window, cx));
            let unread = app.read(cx).sidebar.read(cx).unread_ids();
            assert!(
                !unread.is_empty(),
                "fixture workspace must have at least one unread channel"
            );
            window.open_dialog(cx, |dialog, _, _| dialog.title("Blocking dialog"));
            unread
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert_eq!(
                app.read(cx).sidebar.read(cx).unread_ids(),
                unreads_before,
                "unreads_keys must not swallow Escape over an active dialog"
            );
            if window.has_active_dialog(cx) {
                window.close_dialog(cx);
            }
            app.update(cx, |app, cx| {
                app.set_right_pane(RightPane::Pins, cx);
                app.focus.focus(window, cx);
            });
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(
                app.read(cx).sidebar.read(cx).unread_ids(),
                unreads_before,
                "unreads_keys must not mark unread group read while a right pane is open"
            );
            app.update(cx, |app, cx| app.set_right_pane(RightPane::None, cx));
        });

        // 2. viewer_keys must NOT hijack Escape when a modal dialog is stacked above the viewer.
        let test_images = Rc::new(vec![ViewerImage {
            source: gpui::ImageSource::from(SharedString::from("https://example.test/photo.png")),
            name: "photo.png".to_owned(),
            user: None,
            taken_at: None,
            download: None,
            media: crate::image_viewer::ViewerMedia::Image,
        }]);
        vcx.update(|window, cx| {
            let ch = app.read(cx).channel.clone();
            app.update(cx, |app, cx| {
                app.open_image_viewer(ch, test_images.clone(), 0, window, cx);
            });
            assert!(app.read(cx).image_viewer.is_some());
            window.open_dialog(cx, |dialog, _, _| dialog.title("Stacked modal"));
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                app.read(cx).image_viewer.is_some(),
                "viewer_keys must not close ImageViewer while a modal dialog is active"
            );
            if window.has_active_dialog(cx) {
                window.close_dialog(cx);
            }
            app.update(cx, |app, _| {
                app.user_menu_open = true;
            });
        });

        // 3. Escape in a secondary window must NOT close main window's ImageViewer, UserMenu,
        //    or Activity split pane.
        let _ = vcx;
        let (_secondary, secondary_vcx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| SecondaryWindow);
            Root::new(view, window, cx)
        });
        secondary_vcx.simulate_keystrokes("escape");
        secondary_vcx.run_until_parked();
        secondary_vcx.read(|cx| {
            let a = app.read(cx);
            assert!(
                a.image_viewer.is_some(),
                "viewer_keys must ignore Escape from secondary windows"
            );
            assert!(
                a.user_menu_open,
                "menu_keys must ignore Escape from secondary windows"
            );
        });

        // Clear overlays and open Activity split so activity_keys would close it unless scoped
        // to `main_window`.
        secondary_vcx.update(|_, cx| {
            app.update(cx, |app, _| {
                app.image_viewer = None;
                app.user_menu_open = false;
                app.page = MainPage::Activity;
                app.activity_split = ActivitySplit::Channel;
            });
        });
        secondary_vcx.simulate_keystrokes("escape");
        secondary_vcx.run_until_parked();
        secondary_vcx.read(|cx| {
            assert_eq!(
                app.read(cx).activity_split,
                ActivitySplit::Channel,
                "activity_keys must ignore Escape from secondary windows"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn later_open_thread_reply_and_search_link_event_route_cleanly(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;

        use super::*;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let fx = fixtures::load();
        let (thread_ch, thread_root, reply_ts) = fx
            .threads
            .iter()
            .find_map(|((ch, root), replies)| {
                replies
                    .iter()
                    .find(|m| m.ts != *root)
                    .map(|m| (ch.clone(), root.clone(), m.ts.clone()))
            })
            .expect("fixture workspace must contain a thread reply");
        let alt_ch = fx
            .channels
            .iter()
            .find(|c| c.id != thread_ch)
            .map(|c| c.id.clone())
            .expect("fixture workspace must have at least two channels");
        let peer_user = fx
            .people()
            .find(|u| u.id != fx.self_user)
            .map(|u| u.id.clone())
            .expect("fixture workspace must have a peer user");

        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // 1. LaterEvent::Open on a saved thread reply opens the thread panel on (channel, root).
        vcx.update(|_, cx| {
            let later = app.read(cx).later.clone();
            later.update(cx, |v, cx| {
                v.set_thread_root(
                    0,
                    thread_ch.clone(),
                    reply_ts.clone(),
                    Some(thread_root.clone()),
                );
                cx.emit(LaterEvent::Open {
                    workspace: 0,
                    channel: thread_ch.clone(),
                    ts: reply_ts.clone(),
                });
            });
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.channel, thread_ch);
            assert_eq!(
                a.thread.read(cx).open_thread(),
                Some((thread_ch.clone(), thread_root.clone())),
                "LaterEvent::Open on a saved thread reply must open its thread panel"
            );
        });

        // 2. SearchLinkEvent routes Channel & Profile links into App::open_link.
        vcx.update(|_, cx| {
            let results = app.read(cx).results.clone();
            results.update(cx, |_, cx| {
                cx.emit(crate::search::SearchLinkEvent(LinkTarget::Channel(
                    alt_ch.clone(),
                )));
                cx.emit(crate::search::SearchLinkEvent(LinkTarget::Profile(
                    peer_user.clone(),
                )));
            });
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(
                a.channel, alt_ch,
                "SearchLinkEvent(Channel) must select the mentioned channel"
            );
            assert!(
                matches!(a.right_pane, RightPane::Profile { .. }),
                "SearchLinkEvent(Profile) must open the profile right pane, got {:?}",
                a.right_pane
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn escape_closes_emoji_picker_and_focused_search_without_marking_read(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;
        use slackless_core::api::{ThreadSubscription, ThreadsView as SlackThreads};

        use super::*;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut fx = fixtures::load();
        let initial_ch = fx.channels[0].id.clone();
        fx.counts.insert(
            initial_ch.clone(),
            slackless_core::api::ConversationCounts {
                id: initial_ch.clone(),
                has_unreads: true,
                mention_count: 1,
                ..Default::default()
            },
        );
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // 1. MainPage::Channel: mark the open channel unread, open the emoji picker (focusing
        //    its internal search InputState), and press Escape. Picker must close and channel
        //    must remain unread.
        let ch = vcx.update(|window, cx| {
            let ch = initial_ch.clone();
            app.update(cx, |a, cx| {
                a.select(ch.clone(), cx);
                a.sidebar.update(cx, |s, cx| s.mark_unread(&ch, cx));
                a.open_picker(
                    PickerTarget::Composer,
                    point(px(100.), px(100.)),
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
            ch
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert!(app.read(cx).picker.is_some());
            assert!(app.read(cx).sidebar.read(cx).unread_ids().contains(&ch));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert!(
                a.picker.is_none(),
                "Escape on MainPage::Channel must close the emoji picker"
            );
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&ch),
                "Escape closing emoji picker must NOT mark the open channel read"
            );
        });

        // 2. MainPage::Threads: seed an unread thread, open the emoji picker, and press Escape.
        //    Picker must close and ThreadsView must keep its unread thread.
        vcx.update(|window, cx| {
            let ch_for_thread = ch.clone();
            app.update(cx, |a, cx| {
                a.open_threads(cx);
                a.threads.update(cx, |view, cx| {
                    view.set_remote(
                        SlackThreads {
                            threads: vec![ThreadSubscription {
                                root: Message {
                                    channel: Some(ch_for_thread),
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
                a.open_picker(
                    PickerTarget::ThreadsComposer,
                    point(px(100.), px(100.)),
                    window,
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Threads);
            assert!(a.picker.is_some());
            assert!(a.threads.read(cx).has_unreads());
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert!(
                a.picker.is_none(),
                "Escape on MainPage::Threads must close the emoji picker"
            );
            assert!(
                a.threads.read(cx).has_unreads(),
                "Escape closing emoji picker on MainPage::Threads must NOT mark threads read"
            );
        });

        // 3. Focused search input with search_menu_open == false: Escape returns focus to
        //    `app.focus` without marking the open channel read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.open_home(cx);
                a.sidebar.update(cx, |s, cx| s.mark_unread(&ch, cx));
                a.search_menu_open = false;
                a.search.read(cx).focus_handle(cx).focus(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                app.read(cx)
                    .search
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            assert!(
                !a.search.read(cx).focus_handle(cx).is_focused(window),
                "Escape must blur search field even when search_menu_open is false"
            );
            assert!(
                a.focus.is_focused(window),
                "Escape from search field must return focus to app.focus"
            );
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&ch),
                "Escape blurring search field must NOT mark the open channel read"
            );
        });
    }

    #[gpui::test]
    fn ime_escape_and_enter_guard_search_and_emoji_picker(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;

        use gpui_kit::base::Root;

        use super::*;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let mut fx = fixtures::load();
        let initial_ch = fx.channels[0].id.clone();
        fx.counts.insert(
            initial_ch.clone(),
            slackless_core::api::ConversationCounts {
                id: initial_ch.clone(),
                has_unreads: true,
                mention_count: 1,
                ..Default::default()
            },
        );
        let mounted = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = mounted.borrow_mut().take().expect("mounted App");
        vcx.run_until_parked();

        // 1. Title-bar search IME composition: Enter does NOT execute run_message_search, and
        //    Escape unmarks marked text and stops propagation without blurring or marking read.
        let ch = vcx.update(|window, cx| {
            let ch = initial_ch.clone();
            app.update(cx, |a, cx| {
                a.select(ch.clone(), cx);
                a.sidebar.update(cx, |s, cx| s.mark_unread(&ch, cx));
                a.open_search_menu(cx);
                a.search.read(cx).focus_handle(cx).focus(window, cx);
                a.search.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "deploy", Some(6..6), window, cx);
                });
            });
            let _ = window.draw(cx);
            ch
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(a.page, MainPage::Channel);
            assert!(a.search.read(cx).is_composing());
            assert!(a.sidebar.read(cx).unread_ids().contains(&ch));
        });

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert_eq!(
                a.page,
                MainPage::Channel,
                "PressEnter during search IME composition must NOT run_message_search"
            );
            assert!(a.search.read(cx).is_composing());
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let a = app.read(cx);
            assert!(
                !a.search.read(cx).is_composing(),
                "Escape during search IME must unmark marked text"
            );
            assert!(
                a.search.read(cx).focus_handle(cx).is_focused(window),
                "Escape unmarking search IME must keep focus in the search input"
            );
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&ch),
                "Escape during search IME must stop propagation and NOT mark open channel read"
            );
        });

        // Once unmarked, Enter on the title-bar search runs message search normally.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert_eq!(
                app.read(cx).page,
                MainPage::Search,
                "PressEnter after search IME ends must run_message_search"
            );
        });

        // 2. EmojiPicker IME composition: Escape unmarks search text and stops propagation
        //    without closing the picker or marking the open channel read.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| {
                a.open_home(cx);
                a.sidebar.update(cx, |s, cx| s.mark_unread(&ch, cx));
                a.open_picker(
                    PickerTarget::Composer,
                    point(px(100.), px(100.)),
                    window,
                    cx,
                );
                let picker_search = a.emoji_picker.read(cx).search_input();
                picker_search.update(cx, |state, cx| {
                    state.replace_and_mark_text_in_range(None, "smile", Some(5..5), window, cx);
                });
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert!(a.picker.is_some());
            assert!(a.emoji_picker.read(cx).is_composing(cx));
            assert!(a.sidebar.read(cx).unread_ids().contains(&ch));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert!(
                a.picker.is_some(),
                "Escape during EmojiPicker IME must NOT close the picker"
            );
            assert!(
                !a.emoji_picker.read(cx).is_composing(cx),
                "Escape during EmojiPicker IME must unmark its search input"
            );
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&ch),
                "Escape during EmojiPicker IME must stop propagation and NOT mark channel read"
            );
        });

        // Pressing Escape a second time (now not composing) closes the picker without marking read.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let a = app.read(cx);
            assert!(
                a.picker.is_none(),
                "Escape after EmojiPicker IME ends must close the picker"
            );
            assert!(
                a.sidebar.read(cx).unread_ids().contains(&ch),
                "Escape closing EmojiPicker must NOT mark open channel read"
            );
        });
    }
}
