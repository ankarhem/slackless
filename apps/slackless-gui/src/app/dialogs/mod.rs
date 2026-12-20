//! Modal dialogs, pickers, preferences application, and App overlays.

mod channels;
mod diff;
pub(super) mod legacy_dialog;
pub(super) mod modal;
pub(super) mod profile;
pub(super) mod storage;
pub(super) mod summary;
mod usergroups;
pub(super) mod workflow;

use super::*;
use slackless_core::types::{BotId, TeamId};

/// Bounded grace window before shutting down a signed-out workspace's core or quitting,
/// giving its in-flight `auth.revoke` HTTP RPC time to complete.
const SIGN_OUT_REVOKE_GRACE: Duration = Duration::from_millis(1500);

/// Convert Preferences `Settings::skin_tone` (`0..=5`) to Slack's `preferred_skin_tone` wire
/// value (`""` for default yellow, `"2"`..`"6"` for Fitzpatrick modifiers, matching
/// [`crate::emoji::skin_tone_from_prefs`]).
pub(super) fn skin_tone_wire_value(skin_tone: usize) -> String {
    let clamped = skin_tone.min(5);
    if clamped == 0 {
        String::new()
    } else {
        (clamped + 1).to_string()
    }
}

/// Tracks the last applied `(dm_sound, vip_sound)` per [`App`] entity so changing either in
/// Preferences previews the newly picked sound alongside [`App::sound_choice`].
#[derive(Default)]
struct ExtraSoundChoices {
    by_app: HashMap<gpui::EntityId, (usize, usize)>,
}

impl gpui::Global for ExtraSoundChoices {}

impl App {
    /// The "+" menu's Link item and the bar's "Add a bookmark": the add-link dialog for the
    /// open conversation.
    pub(super) fn open_link_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        bookmarks::open_add_dialog(window, cx, move |title, url, cx| {
            let _ = this.update(cx, |app, cx| app.add_bookmark(title, url, cx));
        });
    }

    /// Apply what the app honors from Preferences: the theme (Light / Dark / Sync with OS,
    /// tinted by the color theme), Enter-to-send, and the schedule shown in the user menu.
    /// The focus-mode look follows the shown workspace's focus mode.
    pub(super) fn sync_focus_theme(&mut self, cx: &mut Context<Self>) {
        let focus = self.ws.self_state.focused();
        let (theme, palette, darker_sidebars, window_gradient, shown) = self.applied_theme;
        if shown != focus {
            self.applied_theme.4 = focus;
            theme::activate_with(theme, palette, darker_sidebars, window_gradient, focus, cx);
        }
    }

    /// Persist an app-wide `local_state` key across every workspace slot's bridge (including the
    /// active workspace, without double-writing) so cold launch reading `bridges[0]` always sees
    /// the latest value regardless of which workspace was active when it changed.
    pub(in crate::app) fn remember_all_workspaces<W: ?Sized + 'static, R: 'static>(
        &self,
        key: &crate::bridge::LocalKey<W, R>,
        value: &W,
        cx: &Context<Self>,
    ) {
        let mut wrote_active = false;
        for ix in 0..self.slots.len() {
            if ix == self.workspace {
                wrote_active = true;
            }
            if let Some(write) = self
                .workspace_bridge(ix)
                .and_then(|bridge| bridge.remember(key, value))
            {
                cx.background_executor().spawn(write).detach();
            }
        }
        if !wrote_active && let Some(write) = self.bridge.remember(key, value) {
            cx.background_executor().spawn(write).detach();
        }
    }

    /// Persist app-wide [`crate::preferences::Settings`] across every workspace slot's bridge
    /// (including the active workspace, without double-writing), migrating any unvisited
    /// workspace's legacy `SETTINGS.palette` into `WORKSPACE_PALETTE` before overwriting
    /// `SETTINGS`.
    pub(in crate::app) fn remember_settings_all_workspaces(
        &self,
        settings: &crate::preferences::Settings,
        cx: &Context<Self>,
    ) {
        let mut wrote_active = false;
        for ix in 0..self.slots.len() {
            if ix == self.workspace {
                wrote_active = true;
            }
            if let Some(write) = self
                .workspace_bridge(ix)
                .and_then(|bridge| bridge.remember_settings(settings))
            {
                cx.background_executor().spawn(write).detach();
            }
        }
        if !wrote_active && let Some(write) = self.bridge.remember_settings(settings) {
            cx.background_executor().spawn(write).detach();
        }
    }

    pub(super) fn apply_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_usergroup_router(cx);
        let settings = self.preferences.read(cx).settings().clone();
        // Slack plays a sound when any notification sound (general, DM, or VIP) is picked in Preferences.
        let mut preview_sound = None;
        if self
            .sound_choice
            .replace(settings.sound)
            .is_some_and(|before| before != settings.sound)
        {
            preview_sound = Some(settings.sound);
        }
        let app_id = cx.entity_id();
        let prev_extra = cx
            .default_global::<ExtraSoundChoices>()
            .by_app
            .insert(app_id, (settings.dm_sound, settings.vip_sound));
        if let Some((prev_dm, prev_vip)) = prev_extra {
            if prev_dm != settings.dm_sound {
                preview_sound = Some(settings.dm_sound);
            } else if prev_vip != settings.vip_sound {
                preview_sound = Some(settings.vip_sound);
            }
        }
        if let Some(choice) = preview_sound {
            self.play_sound(choice, cx);
        }
        // Turning "pause notifications on a status" on or off applies to the statuses set now,
        // in every workspace.
        if self
            .pause_on_status
            .replace(settings.status_pauses_notifications)
            .is_some_and(|before| before != settings.status_pauses_notifications)
        {
            let (pause_on_status, now) = (
                settings.status_pauses_notifications,
                crate::messages::now_secs(),
            );
            self.for_each_self(cx, |state| state.resync(pause_on_status, now));
        }
        let theme = settings.mode.resolve(window.appearance());
        if self
            .color_mode
            .is_some_and(|stored| stored != settings.mode)
        {
            self.color_mode = Some(settings.mode);
            self.remember_all_workspaces(&COLOR_MODE, &settings.mode, cx);
        }
        let palette_changed = match self.saved_settings.as_ref() {
            Some(prev) => prev.palette != settings.palette,
            None => self.applied_theme.1 != settings.palette,
        };
        if palette_changed {
            self.ws.explicit_palette = Some(settings.palette);
            if let Some(write) = self
                .bridge
                .remember(&crate::bridge::WORKSPACE_PALETTE, &settings.palette)
            {
                cx.background_executor().spawn(write).detach();
            }
        }
        let theme_key = (
            theme,
            settings.palette,
            settings.darker_sidebars,
            settings.window_gradient,
            self.applied_theme.4,
        );
        if self.applied_theme != theme_key {
            self.applied_theme = theme_key;
            theme::activate_with(
                theme,
                settings.palette,
                settings.darker_sidebars,
                settings.window_gradient,
                self.applied_theme.4,
                cx,
            );
        }
        self.sync_focus_theme(cx);
        if crate::zoom::set_level(settings.zoom, cx) {
            self.remember_all_workspaces(&ZOOM, &settings.zoom, cx);
        }
        if theme::font(cx) != settings.font {
            theme::set_font(settings.font, cx);
            self.remember_all_workspaces(&FONT, &settings.font, cx);
        }
        let enter_sends = settings.enter_sends;
        let format_markup = settings.format_markup;
        self.composer.update(cx, |composer, cx| {
            composer.set_enter_sends(enter_sends, cx);
            composer.set_format_markup(format_markup, cx);
            composer.set_spellcheck(settings.spellcheck, settings.spellcheck_language(), cx);
        });
        self.messages
            .update(cx, |list, cx| list.set_enter_sends(enter_sends, cx));
        self.thread
            .update(cx, |thread, cx| thread.set_enter_sends(enter_sends, cx));
        self.threads
            .update(cx, |view, cx| view.set_enter_sends(enter_sends, cx));
        self.compose
            .update(cx, |view, cx| view.set_enter_sends(enter_sends, cx));
        self.profile
            .update(cx, |p, cx| p.set_show_pronouns(settings.show_pronouns, cx));
        let remote_auto = settings.remote_search_auto;
        let excluded_channels = settings.excluded_channels.clone();
        let show_deleted_messages = settings.show_deleted_messages;
        self.results.update(cx, |view, _| {
            view.set_remote_auto(remote_auto);
            view.set_excluded_channels(&excluded_channels);
            view.set_include_deleted(show_deleted_messages);
        });
        crate::zoom::set_strip_tracking_params(settings.strip_tracking_params);
        crate::zoom::set_protocol_allowlist(&settings.protocol_allowlist);
        crate::composer::set_outgoing_guard_prefs(
            settings.strip_tracking_params,
            settings.warn_before_sending_secrets,
            cx,
        );
        if self
            .saved_settings
            .as_ref()
            .is_none_or(|prev| prev.stealth_mode != settings.stealth_mode)
        {
            self.bridge
                .send(WorkspaceCommand::SetStealthMode(settings.stealth_mode));
            for slot in &self.slots {
                if let Some(bridge) = &slot.bridge {
                    bridge.send(WorkspaceCommand::SetStealthMode(settings.stealth_mode));
                }
            }
        }
        if self
            .saved_settings
            .as_ref()
            .is_none_or(|prev| prev.huddle_save_transcripts != settings.huddle_save_transcripts)
        {
            self.bridge.send(WorkspaceCommand::SetSaveHuddleTranscripts(
                settings.huddle_save_transcripts,
            ));
            for slot in &self.slots {
                if let Some(bridge) = &slot.bridge {
                    bridge.send(WorkspaceCommand::SetSaveHuddleTranscripts(
                        settings.huddle_save_transcripts,
                    ));
                }
            }
        }
        crate::preferences::set_display_prefs(&settings, cx);
        window.set_background_appearance(
            if cx.platform_info().is_mac() && settings.window_transparency {
                gpui::WindowBackgroundAppearance::Blurred
            } else {
                gpui::WindowBackgroundAppearance::Opaque
            },
        );
        crate::preferences::sync_net_log_enabled(&settings, cx);
        crate::messages::set_timezone_override(settings.timezone());
        crate::media::set_download_dir(
            (!settings.download_dir.is_empty())
                .then(|| std::path::PathBuf::from(&settings.download_dir)),
            cx,
        );
        crate::media::set_ask_download_location(settings.ask_download_location, cx);
        let media_policy = settings.media_cache_policy();
        let policy_changed = crate::media::media_cache_policy() != media_policy;
        crate::media::set_media_cache_policy(media_policy);
        let first_prune = storage::claim_startup_cache_prune();
        if policy_changed || first_prune {
            self.auto_prune_caches(media_policy, first_prune, cx);
        }
        let nav_prefs = crate::sidebar::NavPrefs {
            show_home: settings.show_home,
            show_dms: settings.show_dms,
            show_activity: settings.show_activity,
            show_files: settings.show_files,
            show_later: settings.show_later,
            icons_only: settings.tab_style == 1,
            order: settings.nav_order,
        };
        let home_prefs = crate::sidebar::HomePrefs {
            show: settings.show,
            sort: settings.sort,
            unreads_section: settings.unreads_section,
            separate_private: settings.separate_private,
            profile_photos: settings.profile_photos,
            compact: settings.sidebar_compact,
            show_muted: settings.show_muted_channels,
        };
        let vip_users = settings.vip_users.clone();
        self.sidebar.update(cx, |sidebar, cx| {
            sidebar.set_nav_prefs(nav_prefs, cx);
            sidebar.set_home_prefs(home_prefs, cx);
            sidebar.set_vip_users(vip_users.clone(), cx);
        });
        self.activity.update(cx, |activity, cx| {
            activity.set_vip_users(vip_users, cx);
        });
        if self
            .saved_settings
            .as_ref()
            .is_none_or(|prev| prev.skin_tone != settings.skin_tone)
        {
            let picker_tone = u8::try_from(settings.skin_tone.min(5) + 1).unwrap_or(1);
            self.emoji_picker
                .update(cx, |picker, cx| picker.restore(None, Some(picker_tone), cx));
            self.remember_all_workspaces(&EMOJI_TONE, &picker_tone, cx);
        }
        if let Some(prev) = self.saved_settings.as_ref()
            && *prev != settings
        {
            // Cloud pref write-back (`users.prefs.set`) for display, emoji, and notification prefs.
            if !self.fixtures.sample {
                let sync_pref = |name: &str, value: String| {
                    self.bridge.send(WorkspaceCommand::SetUserPref {
                        name: name.to_owned(),
                        value,
                    });
                };
                if prev.clock_24h != settings.clock_24h {
                    sync_pref("time24", settings.clock_24h.to_string());
                }
                if prev.names != settings.names {
                    let team_default = (self.fixtures.own_team()).is_some_and(|team| {
                        crate::fixtures::team_shows_real_names(team, "display_real_names")
                    });
                    let stored =
                        crate::fixtures::real_names_override(settings.names == 0, team_default);
                    sync_pref("display_real_names_override", stored.to_string());
                }
                if prev.jumbomoji != settings.jumbomoji {
                    sync_pref("jumbomoji", settings.jumbomoji.to_string());
                }
                if prev.convert_emoticons != settings.convert_emoticons {
                    sync_pref("convert_emoticons", settings.convert_emoticons.to_string());
                }
                if prev.emoji_text_mode != settings.emoji_text_mode {
                    sync_pref("emoji_only_text", settings.emoji_text_mode.to_string());
                }
                if prev.show_quick_reactions != settings.show_quick_reactions {
                    sync_pref(
                        "show_quick_reactions",
                        settings.show_quick_reactions.to_string(),
                    );
                }
                if prev.quick_reaction_emojis != settings.quick_reaction_emojis {
                    let resolved = settings.resolved_quick_reactions();
                    let defaults: Vec<&str> = crate::actions::DEFAULT_QUICK_REACTIONS.to_vec();
                    let is_default = resolved.len() == defaults.len()
                        && resolved.iter().zip(defaults.iter()).all(|(a, b)| a == b);
                    sync_pref(
                        "user_customized_quick_reactions_has_customized",
                        (!is_default).to_string(),
                    );
                    for (ix, key) in [
                        "user_customized_quick_reactions_emoji_1",
                        "user_customized_quick_reactions_emoji_2",
                        "user_customized_quick_reactions_emoji_3",
                    ]
                    .iter()
                    .enumerate()
                    {
                        let val = settings.quick_reaction_emojis[ix]
                            .trim()
                            .trim_matches(':')
                            .to_owned();
                        if !val.is_empty() {
                            sync_pref(key, val);
                        }
                    }
                }
                if prev.underline_links != settings.underline_links {
                    sync_pref("underline_links", settings.underline_links.to_string());
                }
                if prev.density != settings.density {
                    sync_pref(
                        "messages_theme",
                        if settings.density == 1 {
                            "compact"
                        } else {
                            "default"
                        }
                        .to_owned(),
                    );
                }
                if prev.skin_tone != settings.skin_tone {
                    sync_pref(
                        "preferred_skin_tone",
                        skin_tone_wire_value(settings.skin_tone),
                    );
                }
                let sync_global_notif = |name: &str, value: String, sync: bool| {
                    self.bridge
                        .send(WorkspaceCommand::SetGlobalNotificationPref {
                            name: name.to_owned(),
                            value,
                            sync,
                        });
                };
                if prev.notify_level != settings.notify_level
                    || prev.mobile_different != settings.mobile_different
                {
                    sync_global_notif(
                        "global_desktop",
                        settings.notify_level_wire().to_owned(),
                        !settings.mobile_different,
                    );
                }
                if settings.mobile_different
                    && (prev.mobile_notify_level != settings.mobile_notify_level
                        || !prev.mobile_different)
                {
                    sync_global_notif(
                        "global_mobile",
                        settings.mobile_notify_level_wire().to_owned(),
                        false,
                    );
                }
                if prev.thread_replies != settings.thread_replies {
                    sync_global_notif(
                        "threads_everything",
                        settings.thread_replies.to_string(),
                        false,
                    );
                }
                if prev.notify_channel_mentions != settings.notify_channel_mentions {
                    sync_pref(
                        "suppress_at_channel_global",
                        (!settings.notify_channel_mentions).to_string(),
                    );
                }
                if prev.notify_huddle_invites != settings.notify_huddle_invites {
                    sync_pref(
                        "huddle_invite_notifications",
                        settings.notify_huddle_invites.to_string(),
                    );
                }
                if prev.notify_reminders != settings.notify_reminders {
                    sync_pref(
                        "reminder_notifications",
                        settings.notify_reminders.to_string(),
                    );
                }
                if prev.show_preview != settings.show_preview {
                    sync_global_notif(
                        "no_text_in_notifications",
                        (!settings.show_preview).to_string(),
                        false,
                    );
                }
                if prev.mobile_handoff != settings.mobile_handoff {
                    sync_global_notif(
                        "push_idle_wait",
                        settings.mobile_handoff_secs().to_string(),
                        false,
                    );
                }
                if prev.keywords != settings.keywords {
                    sync_pref("highlight_words", settings.keywords.clone());
                    sync_global_notif("global_keywords", settings.keywords.clone(), false);
                }
                if prev.mute_sounds != settings.mute_sounds {
                    sync_pref("mute_sounds", settings.mute_sounds.to_string());
                }
                if prev.badge_on_unreads != settings.badge_on_unreads {
                    sync_pref("mac_ssb_bullet", settings.badge_on_unreads.to_string());
                }
                if prev.bounce_dock != settings.bounce_dock
                    || prev.bounce_dock_once != settings.bounce_dock_once
                {
                    sync_pref("mac_ssb_bounce", settings.mac_ssb_bounce_wire().to_owned());
                }
                if prev.schedule_enabled != settings.schedule_enabled {
                    sync_pref("dnd_enabled", settings.schedule_enabled.to_string());
                }
                if prev.schedule_days != settings.schedule_days {
                    sync_pref("dnd_days", settings.schedule_days_wire().to_owned());
                }
                if prev.schedule_custom_days != settings.schedule_custom_days
                    && settings.schedule_days == 2
                {
                    const DAY_KEYS: [&str; 7] = [
                        "dnd_enabled_sunday",
                        "dnd_enabled_monday",
                        "dnd_enabled_tuesday",
                        "dnd_enabled_wednesday",
                        "dnd_enabled_thursday",
                        "dnd_enabled_friday",
                        "dnd_enabled_saturday",
                    ];
                    for (ix, key) in DAY_KEYS.iter().enumerate() {
                        if prev.schedule_custom_days[ix] != settings.schedule_custom_days[ix] {
                            sync_pref(key, settings.schedule_custom_days[ix].to_string());
                        }
                    }
                }
                if prev.schedule_start != settings.schedule_start {
                    sync_pref(
                        "dnd_end_hour",
                        format!("{:02}:00", settings.schedule_start % 24),
                    );
                }
                if prev.schedule_end != settings.schedule_end {
                    sync_pref(
                        "dnd_start_hour",
                        format!("{:02}:00", settings.schedule_end % 24),
                    );
                }
                if prev.palette != settings.palette
                    && let Some(theme_name) = settings.palette.slack_pref_name()
                {
                    sync_pref("sidebar_theme", theme_name.to_owned());
                }
            }
            if prev.launch_at_login != settings.launch_at_login {
                let enable = settings.launch_at_login;
                cx.background_executor()
                    .spawn(async move { sync_launch_at_login(enable) })
                    .detach();
            }
            if prev.proxy_url != settings.proxy_url {
                slackless_core::api::set_proxy_url(Some(settings.proxy_url.clone()));
            }
            let reload_deleted = prev.show_deleted_messages != settings.show_deleted_messages;
            if self.huddle_session.is_some() {
                if prev.huddle_input_device != settings.huddle_input_device
                    || prev.huddle_output_device != settings.huddle_output_device
                {
                    self.send_huddle(HuddleControlCommand::SetAudioDevices {
                        input: settings.huddle_input_device.clone(),
                        output: settings.huddle_output_device.clone(),
                    });
                }
                if prev.huddle_aec != settings.huddle_aec
                    || prev.huddle_ns != settings.huddle_ns
                    || prev.huddle_agc != settings.huddle_agc
                {
                    self.send_huddle(HuddleControlCommand::SetAudioProcessing {
                        aec: settings.huddle_aec,
                        ns: settings.huddle_ns,
                        agc: settings.huddle_agc,
                    });
                }
                if prev.huddle_blur_background != settings.huddle_blur_background {
                    self.send_huddle(HuddleControlCommand::SetBlurBackground(
                        settings.huddle_blur_background,
                    ));
                }
                if prev.huddle_camera_device != settings.huddle_camera_device
                    && self.huddle_session.as_ref().is_some_and(|s| s.video)
                {
                    self.send_huddle(HuddleControlCommand::SetCamera {
                        enabled: true,
                        device_index: settings.huddle_camera_device,
                        blur: settings.huddle_blur_background,
                    });
                }
            }
            self.saved_settings = Some(settings.clone());
            self.remember_settings_all_workspaces(&settings, cx);
            if let Some(explicit_palette) = self.ws.explicit_palette
                && let Some(write) = self
                    .bridge
                    .remember(&crate::bridge::WORKSPACE_PALETTE, &explicit_palette)
            {
                cx.background_executor().spawn(write).detach();
            }
            if reload_deleted {
                self.messages
                    .update(cx, |list, cx| list.reset_deleted_overrides(cx));
                self.thread
                    .update(cx, |panel, cx| panel.reset_deleted_overrides(cx));
            }
        }
        window.refresh();
        self.push_self_state(cx);
        self.sync_badge(cx);
        self.sync_window_title_in(window);
    }

    pub(super) fn user_menu_event(
        &mut self,
        event: &UserMenuEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            UserMenuEvent::EditStatus => {
                self.user_menu_open = false;
                self.open_status_picker(window, cx);
            }
            UserMenuEvent::ClearStatus => self.set_own_status(None, cx),
            UserMenuEvent::SetAway(away) => {
                self.ws.self_state.away = *away;
                if !self.fixtures.sample {
                    self.bridge
                        .send(WorkspaceCommand::SetPresence { away: *away });
                }
            }
            UserMenuEvent::Pause(until) => {
                self.user_menu_open = false;
                self.set_manual_dnd(*until, cx);
            }
            UserMenuEvent::OpenProfile => {
                self.user_menu_open = false;
                self.open_profile(self.fixtures.self_user.clone(), cx);
            }
            UserMenuEvent::OpenPreferences => {
                self.user_menu_open = false;
                self.open_preferences(None, window, cx);
            }
            UserMenuEvent::OpenSchedule => {
                self.user_menu_open = false;
                self.open_preferences(Some(Section::Notifications), window, cx);
            }
            UserMenuEvent::OpenPauseCustom => {
                self.user_menu_open = false;
                self.user_menu
                    .update(cx, |menu, cx| menu.open_pause_dialog(window, cx));
            }
            UserMenuEvent::OpenAccount => {
                self.user_menu_open = false;
                // Slack opens the workspace's account settings in the browser.
                let domain = self.team().domain.as_str();
                let url = if domain.is_empty() {
                    "https://slack.com/account/settings".to_owned()
                } else {
                    format!("https://{domain}.slack.com/account/settings")
                };
                self.open_external_url(&url, window, cx);
            }
            UserMenuEvent::OpenDownloads => {
                self.user_menu_open = false;
                self.open_downloads(window, cx);
            }
            UserMenuEvent::SignOut => {
                self.user_menu_open = false;
                self.sign_out_in(self.workspace, window, cx);
            }
        }
        if !self.user_menu_open {
            // Forget hover state so a closed menu cannot come back with its submenu open.
            self.user_menu.update(cx, |menu, cx| menu.closed(cx));
        }
        self.push_self_state(cx);
    }

    /// Sign out of the workspace in slot `index`: revokes the token server-side (`auth.revoke`,
    /// `F-CORE-009`), removes the stored session (Keychain included), and either evicts the slot
    /// and switches to a remaining workspace (when other signed-in workspaces exist) or quits
    /// after a bounded revoke grace wait when the last workspace is signed out.
    pub(super) fn sign_out(&mut self, index: usize, cx: &mut Context<Self>) {
        self.sign_out_impl(index, None, cx);
    }

    /// [`Self::sign_out`] when the caller already holds `window`, switching away from an active
    /// signed-out workspace immediately without deferring through [`Self::window_handle`].
    pub(super) fn sign_out_in(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sign_out_impl(index, Some(window), cx);
    }

    fn sign_out_impl(&mut self, index: usize, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if index >= self.slots.len() || !self.rail.contains(&index) {
            return;
        }
        let is_live = self
            .workspace_bridge(index)
            .is_some_and(|bridge| bridge.store().is_some());
        if let Some(bridge) = self.workspace_bridge(index) {
            bridge.send(WorkspaceCommand::SignOut);
        }
        let team_id = self.slots[index].team.id.clone();
        #[cfg(not(test))]
        let session_removed = if is_live && !team_id.as_str().is_empty() {
            Some(cx.background_executor().spawn(async move {
                if let Err(e) =
                    slackless_auth::SessionStore::new().and_then(|store| store.remove(&team_id))
                {
                    tracing::warn!(error = %e, "could not remove the stored session");
                }
            }))
        } else {
            None
        };
        #[cfg(test)]
        let session_removed: Option<gpui::Task<()>> = {
            let _ = (is_live, &team_id);
            None
        };

        if let Some(next_ws) = self.rail.iter().copied().find(|&ix| ix != index) {
            if let Some(task) = session_removed {
                task.detach();
            }
            if index != self.workspace {
                self.evict_signed_out_slot(index, cx);
            } else if let Some(window) = window {
                self.switch_workspace(next_ws, window, cx);
                self.evict_signed_out_slot(index, cx);
            } else {
                let window_handle = self.window_handle;
                cx.spawn(async move |this, cx| {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            if !app.rail.contains(&index) {
                                return;
                            }
                            if let Some(target) = app.rail.iter().copied().find(|&ix| ix != index) {
                                if app.workspace == index {
                                    app.switch_workspace(target, window, cx);
                                }
                                app.evict_signed_out_slot(index, cx);
                            }
                        });
                    });
                })
                .detach();
            }
            return;
        }

        // Last workspace signed out: wait a bounded revoke grace window (and session removal) so
        // the in-flight `auth.revoke` RPC is not dropped by immediate `on_app_quit` shutdown.
        cx.spawn(async move |_, cx| {
            let grace = cx.background_executor().timer(SIGN_OUT_REVOKE_GRACE);
            if let Some(task) = session_removed {
                task.await;
            }
            grace.await;
            cx.update(|cx| {
                #[cfg(test)]
                if let Some(hook) = cx.try_global::<tests::SignOutQuitHook>() {
                    hook.0.set(true);
                }
                cx.quit();
            });
        })
        .detach();
    }

    /// Remove a non-active signed-out workspace slot from the rail, sidebar, menus, badges, and
    /// search sources, shutting down its retired core bridge after the revoke grace wait.
    fn evict_signed_out_slot(&mut self, index: usize, cx: &mut Context<Self>) {
        debug_assert_ne!(
            index, self.workspace,
            "active workspace must switch before eviction"
        );
        self.rail.retain(|&ix| ix != index);
        if self.huddle_owner == Some(index) {
            self.clear_huddle_dock(cx);
        }
        if self.huddle_invite_owner == Some(index) {
            self.dismiss_huddle_invite(cx);
        }
        let team_id = self
            .slots
            .get(index)
            .map(|slot| slot.team.id.clone())
            .filter(|id| !id.as_str().is_empty());
        crate::popout::close_popouts_for_workspace(index, team_id.as_ref(), cx);
        let retired_bridge = self.slots.get_mut(index).and_then(|slot| {
            slot.team = Team::default();
            slot.parked = None;
            slot.state = WorkspaceState::default();
            slot.activity_unread = 0;
            slot.bridge.take()
        });
        if let Some(retired) = retired_bridge
            && retired.store().is_some()
        {
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(SIGN_OUT_REVOKE_GRACE).await;
                retired.send_shutdown();
                if let Some(join) = retired.join_shutdown_task() {
                    cx.background_executor()
                        .spawn(async move {
                            join();
                        })
                        .detach();
                }
            })
            .detach();
        }
        self.sync_rail(cx);
        self.sync_badge(cx);
        self.update_menus(cx);
        self.sync_search_workspace_sources(cx);
        cx.notify();
    }

    /// Open Preferences in its own standalone native OS window (`F-CORE-011`), focusing the
    /// existing window if already open. All slow diagnostics (SQLite counts, media cache walk,
    /// CoreAudio enumeration) run asynchronously off the UI thread so the window appears instantly.
    pub(super) fn open_preferences(
        &mut self,
        section: Option<Section>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(section) = section {
            self.preferences
                .update(cx, |prefs, cx| prefs.show(section, cx));
        } else {
            self.preferences.update(cx, |prefs, cx| prefs.on_reopen(cx));
        }
        self.show_window_slot(
            "Preferences",
            |app| &mut app.prefs_window,
            window,
            cx,
            |app, window, cx| {
                let display_id = window.display(cx).map(|d| d.id());
                Some(crate::preferences::open_preferences_window(
                    app.preferences.clone(),
                    display_id,
                    cx,
                ))
            },
        );
        self.refresh_storage_stats(cx);
    }

    pub(super) fn open_status_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_hover_card(cx);
        let status = self.ws.self_state.status.clone();
        let workspace = SharedString::from(self.team().name.clone());
        let presets = self.fixtures.status_presets.clone();
        let scheduled = self.ws.self_state.scheduled_statuses.clone();
        self.status_picker.update(cx, |picker, cx| {
            picker.set_presets(presets, cx);
            picker.set_scheduled(scheduled, cx);
            picker.edit(status.as_ref(), workspace, window, cx)
        });
        let picker = self.status_picker.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            // Slack centers its modal and titles it large and bold.
            dialog
                .title(
                    div()
                        .text_size(px(22.))
                        .font_weight(FontWeight::BOLD)
                        .child("Set a status"),
                )
                .centered()
                .w(px(520.))
                .child(picker.clone())
        });
        // Slack opens the dialog with the caret in the status field.
        let picker = self.status_picker.clone();
        window.defer(cx, move |window, cx| {
            picker.update(cx, |picker, cx| picker.focus(window, cx))
        });
    }

    /// The Cmd+K switcher in a dialog; the filter is focused once the dialog is up.
    /// Pressing `Cmd+K` while already open toggles the switcher closed instead of stacking a
    /// duplicate dialog mounting the same `QuickSwitcher` entity.
    pub(super) fn open_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !window.has_active_dialog(cx) {
            self.active_modal = None;
        }
        if let Some((kind, id)) = self.active_modal.take() {
            window.close_dialog_by_id(id, cx);
            if kind == ActiveModal::Switcher {
                return;
            }
        }
        let mut recent = Vec::with_capacity(self.recent.len() + 1);
        if !self.channel.as_str().is_empty() {
            recent.push(self.channel.clone());
        }
        recent.extend(self.recent.iter().cloned());
        let visits = self.ws.visits.clone();
        let fixtures = self.fixtures.clone();
        self.switcher.update(cx, |switcher, cx| {
            switcher.set_fixtures(fixtures, cx);
            switcher.reset_for_open(window, cx);
            switcher.set_frecency(recent, visits, cx);
        });
        let switcher = self.switcher.clone();
        let switcher_close = self.switcher.downgrade();
        let app_close = cx.weak_entity();
        let id_cell = Rc::new(Cell::new(None::<DialogId>));
        let id_close = id_cell.clone();
        let dialog_id = window.open_dialog(cx, move |dialog, _, _| {
            let switcher_close = switcher_close.clone();
            let app_close = app_close.clone();
            let id_close = id_close.clone();
            dialog
                .w(px(560.))
                .close_button(false)
                .overlay_closable(true)
                .on_close(move |_, _, cx| {
                    let _ = switcher_close.update(cx, |s, _| s.cancel_pending());
                    let _ = app_close.update(cx, |app, _| {
                        if let Some((ActiveModal::Switcher, active_id)) = app.active_modal
                            && Some(active_id) == id_close.get()
                        {
                            app.active_modal = None;
                        }
                    });
                })
                .child(switcher.clone())
        });
        id_cell.set(Some(dialog_id));
        self.active_modal = Some((ActiveModal::Switcher, dialog_id));
        let app_open = cx.weak_entity();
        let switcher = self.switcher.clone();
        window.defer(cx, move |window, cx| {
            let still_open = app_open.upgrade().is_some_and(|app| {
                app.read(cx).active_modal == Some((ActiveModal::Switcher, dialog_id))
            });
            if still_open {
                switcher.update(cx, |switcher, cx| switcher.focus_input(window, cx));
            }
        });
    }

    /// Show the emoji picker anchored at `position`, routing the pick to `target`.
    /// Opens the image viewer over the conversation's images, the clicked one showing.
    pub(super) fn open_image_viewer(
        &mut self,
        channel: ChannelId,
        images: Rc<Vec<ViewerImage>>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = self
            .fixtures
            .conversation(&channel)
            .map(|conversation| self.fixtures.conversation_label(conversation))
            .unwrap_or_default();
        self.open_image_viewer_labeled(label, images, index, window, cx);
    }

    /// Opens a single Slack PDF file directly in the in-app multi-page PDF viewer.
    pub(super) fn open_pdf_viewer(
        &mut self,
        file: &slackless_core::types::File,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = ViewerImage::from_pdf_file(&self.fixtures, file) else {
            return;
        };
        self.open_image_viewer_labeled(label, Rc::new(vec![item]), 0, window, cx);
    }

    fn open_image_viewer_labeled(
        &mut self,
        label: String,
        images: Rc<Vec<ViewerImage>>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if images.is_empty() {
            return;
        }
        self.close_image_viewer(window, cx);
        let viewer = ImageViewer::new(self.fixtures.clone(), label, images, index, window, cx);
        let subscription = cx.subscribe_in(
            &viewer,
            window,
            |this: &mut App, _, event: &ViewerEvent, window, cx| match event {
                ViewerEvent::Close => this.close_image_viewer(window, cx),
                ViewerEvent::SummarizeTranscript {
                    file_id,
                    title,
                    text,
                    cues,
                } => {
                    this.open_summary_for_transcript(
                        file_id.clone(),
                        title.clone(),
                        text.clone(),
                        cues.clone(),
                        window,
                        cx,
                    );
                }
            },
        );
        // Replacing or closing the viewer drops its subscription immediately (no Vec leak).
        self._viewer_sub = Some(subscription);
        self.image_viewer = Some(viewer);
        cx.notify();
    }

    /// Closes the image viewer, evicting decoded full-res textures from GPUI's cache.
    pub(super) fn close_image_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.image_viewer.take() {
            viewer.update(cx, |v, cx| v.evict_assets(window, cx));
            self._viewer_sub = None;
            cx.notify();
        }
    }

    pub(super) fn open_picker(
        &mut self,
        target: PickerTarget,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_picker_tab(target, position, PickerTab::Emoji, window, cx);
    }

    pub(super) fn open_picker_tab(
        &mut self,
        target: PickerTarget,
        position: Point<Pixels>,
        tab: PickerTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let show_gifs = !matches!(
            target,
            PickerTarget::Message { .. } | PickerTarget::ThreadMessage(_)
        );
        let target_channel = match &target {
            PickerTarget::Message { channel, .. } => channel,
            _ => &self.channel,
        };
        let external_channel = self
            .fixtures
            .conversation(target_channel)
            .is_some_and(|c| c.is_ext_shared);
        self.picker = Some((target, position));
        self.emoji_picker.update(cx, |picker, cx| {
            picker.set_external_channel(external_channel, cx);
            picker.open_tab(tab, show_gifs, window, cx);
        });
        cx.notify();
    }

    /// Slack's M key: the reminder presets for the focused message, dropped at the mouse
    /// like the row's context menu. A pick routes through the transcript's handler and the
    /// menu dismisses itself (its [`DismissEvent`] closes the overlay).
    pub(super) fn open_remind_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image_viewer.is_some()
            || self.remind_menu.is_some()
            || self.picker.is_some()
            || !window
                .focused(cx)
                .is_none_or(|focused| focused == self.focus)
            || self.messages.read(cx).focused(cx).is_none()
        {
            return;
        }
        let position = window.mouse_position();
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            let mut menu = menu;
            for preset in Remind::ALL {
                let messages = self.messages.downgrade();
                menu = menu.item(
                    PopupMenuItem::new(preset.label().to_owned())
                        .icon(IconName::Clock)
                        .on_click(move |_, window, cx| {
                            let _ = messages.update(cx, |list, cx| {
                                list.focus_action(MessageAction::RemindMe(preset), window, cx)
                            });
                        }),
                );
            }
            let messages = self.messages.downgrade();
            let app_focus = self.focus.clone();
            menu.separator().item(
                PopupMenuItem::new("Custom\u{2026}")
                    .icon(IconName::Calendar)
                    .on_click(move |_, window, cx| {
                        // The dialog hands focus back to what had it when it opened: the app,
                        // not this menu, which is about to close.
                        app_focus.focus(window, cx);
                        let _ = messages.update(cx, |list, cx| {
                            list.focus_action(MessageAction::RemindCustom, window, cx)
                        });
                    }),
            )
        });
        menu.focus_handle(cx).focus(window, cx);
        let subscription = cx.subscribe_in(
            &menu,
            window,
            |this: &mut Self, _, _: &DismissEvent, window, cx| {
                this.close_remind_menu(window, cx);
            },
        );
        self.remind_menu = Some((menu, position, subscription));
        cx.notify();
    }

    pub(super) fn close_remind_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remind_menu.take().is_some() {
            // "Custom…" opened a dialog that now has focus.
            if !window.has_active_dialog(cx) {
                self.focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.emoji_picker
            .update(cx, |picker, cx| picker.release_gifs(window, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Render an app-opened Block Kit modal (`view_opened` / `views.push`) in the multi-view
    /// modal stack (`F-COLLAB-600..616`).
    pub(super) fn open_block_modal(
        &mut self,
        view: crate::blockkit::Json,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal_stack
            .update(cx, |stack, cx| stack.open_view(view, window, cx));
    }

    /// Update an open Block Kit modal view in place (`view_updated` / `views.get`).
    pub(super) fn update_block_modal(
        &mut self,
        view: crate::blockkit::Json,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal_stack
            .update(cx, |stack, cx| stack.update_view(view, window, cx));
    }

    /// Close a Block Kit modal view (`view_closed`).
    pub(super) fn close_block_modal(
        &mut self,
        view_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal_stack.update(cx, |stack, cx| {
            stack.apply_modal_closed(view_id, window, cx)
        });
    }

    /// Fold a `views.submit` response into the active modal stack (`push`, `update`, `clear`,
    /// `close`, or inline per-`block_id` validation `errors`).
    pub(super) fn handle_modal_submit_result(
        &mut self,
        view_id: &str,
        outcome: Result<slackless_core::api::ViewSubmitResponse, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.modal_stack.update(cx, |stack, cx| {
            stack.apply_submit_result(view_id, outcome, window, cx)
        });
    }

    /// Dispatch `blocks.suggestions` for an `external_select` inside a modal (or return sample
    /// options in fixture mode).
    pub(super) fn request_modal_suggestions(
        &mut self,
        bot: BotId,
        app_id: String,
        team: Option<TeamId>,
        view_id: String,
        req: crate::blockkit::SuggestRequest,
        cx: &mut Context<Self>,
    ) {
        if self.fixtures.sample {
            let options = sample_external_suggestions(&req.value);
            self.modal_stack
                .update(cx, |stack, cx| stack.set_suggestions(&req.key, options, cx));
            return;
        }
        let team = team.unwrap_or_else(|| self.workspace_team_id());
        self.bridge.send(CollabCommand::BlockSuggestions {
            key: req.key,
            bot,
            app_id,
            team,
            action_id: req.action_id,
            block_id: req.block_id,
            value: req.value,
            container: slackless_core::api::ActionContainer {
                channel: self.channel.clone(),
                message_ts: Ts::default(),
                attachment_id: req.attachment,
                is_ephemeral: false,
                view_id: Some(view_id),
            },
        });
    }

    /// Active workspace team ID fallback for Block Kit actions/suggestions.
    pub(super) fn workspace_team_id(&self) -> TeamId {
        self.team().id.clone()
    }
}

/// Deterministic offline suggestions for `external_select` controls in sample/fixture mode.
pub(super) fn sample_external_suggestions(query: &str) -> Vec<(String, String)> {
    let catalog = [
        ("ENG-101 · Fix OAuth redirect", "ENG-101"),
        ("ENG-204 · Upgrade GPUI renderer", "ENG-204"),
        ("OPS-42 · Rotate staging certs", "OPS-42"),
        ("DES-19 · Modal validation polish", "DES-19"),
    ];
    let q = query.trim().to_ascii_lowercase();
    let mut out: Vec<(String, String)> = catalog
        .iter()
        .filter(|(label, val)| {
            q.is_empty()
                || label.to_ascii_lowercase().contains(&q)
                || val.to_ascii_lowercase().contains(&q)
        })
        .map(|(l, v)| ((*l).to_owned(), (*v).to_owned()))
        .collect();
    if out.is_empty() && !q.is_empty() {
        out.push((
            format!("Match for \u{201C}{}\u{201D}", query.trim()),
            query.trim().to_owned(),
        ));
    }
    out
}

impl App {
    /// Shift+Esc: ask first while Preferences > Mark as read prompts to confirm (on by
    /// default), then mark everything read.
    pub(super) fn request_mark_all_read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.preferences.read(cx).settings().confirm_mark_all {
            return self.mark_all_read(cx);
        }
        let this = cx.weak_entity();
        crate::ui::ConfirmDialog::new(
            "Mark all messages as read?",
            "Every channel, direct message and thread will be marked as read.",
            "Mark all as read",
        )
        .open(window, cx, move |_, cx| {
            let _ = this.update(cx, |app, cx| app.mark_all_read(cx));
        });
    }

    pub(super) fn open_shortcuts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.open_dialog(cx, |dialog, _, cx| {
            dialog
                .title("Keyboard shortcuts")
                .w(px(860.))
                .child(shortcuts_view(cx))
        });
    }

    /// Open a native dialog for picking a custom local date (`YYYY-MM-DD`) and time (`HH:MM`)
    /// to schedule `text` in `channel` (optionally in `thread_ts`).
    pub(super) fn open_custom_schedule(
        &mut self,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        crate::later::open_custom_datetime_dialog(
            "Schedule message",
            "Choose a local date and 24-hour time to send your message.",
            "Schedule message",
            window,
            cx,
            move |post_at, ds, ts, window, cx| {
                if let Some(app) = this.upgrade() {
                    app.update(cx, |app, cx| {
                        if thread_ts.is_some() {
                            app.thread.update(cx, |panel, cx| {
                                panel.clear_composer(window, cx);
                            });
                        } else {
                            app.composer.update(cx, |c, cx| {
                                c.load_draft("", cx);
                            });
                        }
                        app.schedule_at(
                            messaging::ScheduleSpec {
                                channel: channel.clone(),
                                thread_ts: thread_ts.clone(),
                                text: text.clone(),
                                post_at,
                                when_label: format!("on {ds} at {ts}"),
                            },
                            window,
                            cx,
                        );
                    });
                }
            },
        );
    }

    /// The channel browser in a gpui-kit dialog (gpui-kit-guide section 7).
    /// Pressing `Cmd+Shift+L` while already open toggles the browser closed instead of stacking a
    /// duplicate dialog mounting the same `ChannelBrowser` entity.
    pub(super) fn open_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !window.has_active_dialog(cx) {
            self.active_modal = None;
        }
        if let Some((kind, id)) = self.active_modal.take() {
            window.close_dialog_by_id(id, cx);
            if kind == ActiveModal::Browser {
                return;
            }
        }
        let browser = self.browser.clone();
        let app_close = cx.weak_entity();
        let id_cell = Rc::new(Cell::new(None::<DialogId>));
        let id_close = id_cell.clone();
        let dialog_id = window.open_dialog(cx, move |dialog, _, _| {
            let app_close = app_close.clone();
            let id_close = id_close.clone();
            dialog
                .title("Browse channels")
                .w(px(640.))
                .on_close(move |_, _, cx| {
                    let _ = app_close.update(cx, |app, _| {
                        if let Some((ActiveModal::Browser, active_id)) = app.active_modal
                            && Some(active_id) == id_close.get()
                        {
                            app.active_modal = None;
                        }
                    });
                })
                .child(browser.clone())
        });
        id_cell.set(Some(dialog_id));
        self.active_modal = Some((ActiveModal::Browser, dialog_id));
        self.browser
            .update(cx, |browser, cx| browser.reset_for_open(window, cx));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Mutex;

    use gpui_kit::base::Root;
    use slackless_core::auth::Session;
    use slackless_core::store::Store;

    use super::*;

    /// Observes `cx.quit()` inside headless `TestAppContext`, where `TestPlatform::quit` is a
    /// no-op and never runs `on_app_quit` handlers.
    pub(super) struct SignOutQuitHook(pub(super) Rc<Cell<bool>>);
    impl gpui::Global for SignOutQuitHook {}

    fn make_live_ws(
        team_id: &str,
        team_name: &str,
        channel_id: &str,
        cx: &mut gpui::App,
    ) -> (CoreBridge, crate::bridge::TestCoreHandle) {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let tid = TeamId::from(team_id);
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
        let session = Session {
            team_id: tid,
            user_id: UserId::from("U0ME"),
            workspace_url: format!("https://{}.slack.com", team_id.to_lowercase()),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-test".into(),
        };
        CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
    }

    #[::gpui::test]
    fn sign_out_switches_to_remaining_workspace_and_waits_revoke_grace_before_quitting_last(
        cx: &mut gpui::TestAppContext,
    ) {
        let quit_called = Rc::new(Cell::new(false));
        let quit_flag = quit_called.clone();
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            cx.set_global(SignOutQuitHook(quit_flag));
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let (b0, c0) = cx.update(|cx| make_live_ws("T0ALPHA_SO", "Alpha", "C0ALPHA", cx));
        let (b1, c1) = cx.update(|cx| make_live_ws("T0BETA_SO", "Beta", "C0BETA", cx));
        let mut fx = b0.snapshot(&HashMap::new()).expect("snapshot");
        fx.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0ALPHA_SO"),
                name: "Alpha".into(),
                domain: "t0alpha_so".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0BETA_SO"),
                name: "Beta".into(),
                domain: "t0beta_so".into(),
                ..Default::default()
            },
        ]);

        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![b0, b1], window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        let _ = c0.drain_commands();
        let _ = c1.drain_commands();

        // 1. Multi-workspace sign-out of active workspace 0 switches to workspace 1 without quitting.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.sign_out(0, cx));
        });
        let cmds0_immediate = c0.drain_commands();
        assert!(
            cmds0_immediate
                .iter()
                .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SignOut))),
            "SignOut must be dispatched immediately on workspace 0 bridge: {cmds0_immediate:?}"
        );
        vcx.run_until_parked();
        assert!(
            !quit_called.get(),
            "signing out one of multiple workspaces must NOT quit the app"
        );
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(
                a.workspace, 1,
                "active workspace must switch to remaining slot 1"
            );
            assert_eq!(
                a.rail,
                vec![1],
                "evicted workspace 0 must be removed from rail"
            );
            assert!(
                a.slots[0].bridge.is_none() && a.slots[0].parked.is_none(),
                "evicted slot 0 must release its bridge and parked views"
            );
            assert_eq!(
                a.fixtures.rail_workspaces().len(),
                1,
                "sidebar workspaces must only list the remaining workspace"
            );
            assert_eq!(
                a.fixtures.rail_workspaces()[0].id,
                TeamId::from("T0BETA_SO")
            );
        });
        // Retired bridge is not shut down until after the revoke grace window elapses.
        assert!(
            !c0.drain_commands()
                .iter()
                .any(|c| matches!(c, Command::Shutdown)),
            "retired bridge must stay alive during the revoke grace window"
        );
        vcx.executor()
            .advance_clock(SIGN_OUT_REVOKE_GRACE + Duration::from_millis(50));
        vcx.run_until_parked();
        assert!(
            c0.drain_commands()
                .iter()
                .any(|c| matches!(c, Command::Shutdown)),
            "retired bridge must receive Shutdown once revoke grace elapses"
        );
        assert!(
            !quit_called.get(),
            "retiring a signed-out slot while another workspace remains must still not quit"
        );

        // 2. Signing out the LAST remaining workspace dispatches SignOut, waits grace, then quits.
        let _ = c1.drain_commands();
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| app.sign_out(1, cx));
        });
        let cmds1 = c1.drain_commands();
        assert!(
            cmds1
                .iter()
                .any(|c| matches!(c, Command::Workspace(WorkspaceCommand::SignOut))),
            "SignOut must be dispatched on the last workspace before exit: {cmds1:?}"
        );
        vcx.run_until_parked();
        assert!(
            !quit_called.get(),
            "cx.quit() must NOT fire immediately before the auth.revoke grace wait"
        );
        vcx.executor()
            .advance_clock(SIGN_OUT_REVOKE_GRACE + Duration::from_millis(50));
        vcx.run_until_parked();
        assert!(
            quit_called.get(),
            "cx.quit() must fire after the bounded revoke grace wait on the last workspace"
        );
    }

    #[::gpui::test]
    fn open_switcher_overlay_close_cancels_pending_timers(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let (bridge, core) = cx.update(|cx| make_live_ws("T0SW_OV", "SwitchCo", "C0SW", cx));
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        let _ = core.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_switcher(window, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.simulate_input("gen");
        vcx.run_until_parked();
        let _ = core.drain_commands();

        // Dismiss the dialog via clicking the overlay backdrop below `TITLE_BAR_HEIGHT`
        // (the top strip is reserved for window dragging by `Dialog::dismiss_below_y`).
        let backdrop_pt = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "QuickSwitcher dialog must be open before backdrop click"
            );
            point(px(4.), window.viewport_size().height - px(4.))
        });
        vcx.simulate_click(backdrop_pt, gpui::Modifiers::default());
        vcx.executor().advance_clock(Duration::from_millis(300));
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "clicking overlay backdrop must close the QuickSwitcher dialog"
            );
        });
        let cmds = core.drain_commands();
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, Command::Collab(CollabCommand::QuickSwitchSearch { .. }))),
            "overlay dismiss must cancel pending remote search debounce timer: {cmds:?}"
        );
    }

    #[::gpui::test]
    fn evict_signed_out_slot_dismisses_ringing_huddle_invite_and_accept_cannot_join_wrong_workspace(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let (b0, c0) = cx.update(|cx| make_live_ws("T0ALPHA_HI", "Alpha", "C0ALPHA", cx));
        let (b1, _c1) = cx.update(|cx| make_live_ws("T0BETA_HI", "Beta", "C0BETA", cx));
        let mut fx = b0.snapshot(&HashMap::new()).expect("snapshot");
        fx.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0ALPHA_HI"),
                name: "Alpha".into(),
                domain: "t0alpha_hi".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0BETA_HI"),
                name: "Beta".into(),
                domain: "t0beta_hi".into(),
                ..Default::default()
            },
        ]);
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![b0, b1], window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        let _ = c0.drain_commands();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                // Ring an invite owned by background workspace 1.
                app.show_huddle_invite(
                    1,
                    crate::huddle_invite::PendingHuddleInvite {
                        channel: ChannelId::from("C0BETA"),
                        inviter: UserId::from("U0ALICE"),
                        call_id: "R0INV".to_owned(),
                    },
                    window,
                    cx,
                );
                assert!(app.huddle_invite.is_some());
                assert_eq!(app.huddle_invite_owner, Some(1));

                // Evicting signed-out workspace 1 must dismiss its ringing invite.
                app.evict_signed_out_slot(1, cx);
                assert!(
                    app.huddle_invite.is_none(),
                    "evicting a signed-out workspace must dismiss its ringing huddle invite"
                );
                assert_eq!(app.huddle_invite_owner, None);

                // Even if an accept arrives for evicted workspace 1, it must never join on workspace 0.
                app.accept_huddle_invite(1, ChannelId::from("C0BETA"), window, cx);
                assert_eq!(app.workspace, 0);
                assert!(
                    app.huddle_session.is_none(),
                    "accepting an invite for an evicted workspace must not join on the wrong workspace"
                );
            });
        });

        let cmds0 = c0.drain_commands();
        assert!(
            !cmds0
                .iter()
                .any(|c| matches!(c, Command::Huddle(HuddleCommand::Join { .. }))),
            "workspace 0 must not receive HuddleCommand::Join for evicted workspace 1: {cmds0:?}"
        );
    }

    #[test]
    fn skin_tone_wire_value_matches_slack_format_and_round_trips() {
        let expected = ["", "2", "3", "4", "5", "6"];
        for (idx, wire) in expected.iter().enumerate() {
            assert_eq!(skin_tone_wire_value(idx), *wire);
            let parsed = crate::emoji::skin_tone_from_prefs(&serde_json::json!({
                "preferred_skin_tone": wire,
            }));
            assert_eq!(parsed, u8::try_from(idx + 1).expect("tone fits in u8"));
        }
        assert_eq!(skin_tone_wire_value(99), "6");
    }

    #[::gpui::test]
    fn skin_tone_preferences_and_emoji_picker_sync_bidirectionally(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let (bridge, core) = cx.update(|cx| make_live_ws("T0TONE", "ToneCo", "C0TONE", cx));
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), bridge, window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();
        let _ = core.drain_commands();

        // 1. Preferences -> Slack wire pref ("4", not "skin-tone-4") + EMOJI_TONE persistence.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let mut next = app.preferences.read(cx).settings().clone();
                next.skin_tone = 3;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);
            });
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::SetUserPref { name, value })
                    if name == "preferred_skin_tone" && value == "4"
            )),
            "Preferences skin_tone=3 must send Slack wire value \"4\", got {cmds:?}"
        );
        vcx.update(|_, cx| {
            let local = app.read(cx).bridge.all_local();
            assert_eq!(EMOJI_TONE.read(&local), Some(4));
        });

        // 2. Preferences default skin_tone=0 -> Slack wire pref "" + EMOJI_TONE=1.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let mut next = app.preferences.read(cx).settings().clone();
                next.skin_tone = 0;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);
            });
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::SetUserPref { name, value })
                    if name == "preferred_skin_tone" && value.is_empty()
            )),
            "Preferences skin_tone=0 must send empty Slack wire value \"\", got {cmds:?}"
        );
        vcx.update(|_, cx| {
            let local = app.read(cx).bridge.all_local();
            assert_eq!(EMOJI_TONE.read(&local), Some(1));
        });

        // 3. EmojiPickerEvent::ToneChanged -> mirrors back into Preferences & saved_settings.
        vcx.update(|_, cx| {
            let picker = app.read(cx).emoji_picker.clone();
            picker.update(cx, |_, cx| cx.emit(EmojiPickerEvent::ToneChanged(5)));
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::SetUserPref { name, value })
                    if name == "preferred_skin_tone" && value == "5"
            )),
            "ToneChanged(5) must send wire value \"5\", got {cmds:?}"
        );
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.preferences.read(cx).settings().skin_tone, 4);
            assert_eq!(a.saved_settings.as_ref().map(|s| s.skin_tone), Some(4));
        });

        // 4. EmojiPickerEvent::ToneChanged(1) -> mirrors back to skin_tone=0 & sends "".
        vcx.update(|_, cx| {
            let picker = app.read(cx).emoji_picker.clone();
            picker.update(cx, |_, cx| cx.emit(EmojiPickerEvent::ToneChanged(1)));
        });
        vcx.run_until_parked();
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::SetUserPref { name, value })
                    if name == "preferred_skin_tone" && value.is_empty()
            )),
            "ToneChanged(1) must send empty wire value \"\", got {cmds:?}"
        );
        vcx.update(|_, cx| {
            let a = app.read(cx);
            assert_eq!(a.preferences.read(cx).settings().skin_tone, 0);
            assert_eq!(a.saved_settings.as_ref().map(|s| s.skin_tone), Some(0));
        });
    }

    #[::gpui::test]
    fn open_switcher_and_open_browser_toggle_closed_instead_of_stacking(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_switcher(window, cx));
            assert!(window.has_active_dialog(cx));
            assert_eq!(
                app.read(cx).active_modal.map(|(k, _)| k),
                Some(ActiveModal::Switcher)
            );

            // Pressing Cmd+K again toggles Switcher closed instead of stacking a duplicate dialog.
            app.update(cx, |app, cx| app.open_switcher(window, cx));
            assert!(!window.has_active_dialog(cx));
            assert_eq!(app.read(cx).active_modal, None);

            // Pressing Cmd+Shift+L opens Browser, and pressing it again toggles closed.
            app.update(cx, |app, cx| app.open_browser(window, cx));
            assert!(window.has_active_dialog(cx));
            assert_eq!(
                app.read(cx).active_modal.map(|(k, _)| k),
                Some(ActiveModal::Browser)
            );

            app.update(cx, |app, cx| app.open_browser(window, cx));
            assert!(!window.has_active_dialog(cx));
            assert_eq!(app.read(cx).active_modal, None);
        });

        // Pressing Escape in QuickSwitcher clears `active_modal` via SwitcherEvent::Close.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_switcher(window, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "Escape must dismiss QuickSwitcher dialog"
            );
            assert_eq!(
                app.read(cx).active_modal,
                None,
                "Escape in QuickSwitcher must clear active_modal"
            );
        });

        // Toggling Switcher closed via DialogId never closes an unrelated dialog stacked above it.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_switcher(window, cx));
            let _ = window.draw(cx);
            let unrelated = window.open_dialog(cx, |dialog, _, _| dialog.title("Unrelated"));
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));

            app.update(cx, |app, cx| app.open_switcher(window, cx));
            assert_eq!(app.read(cx).active_modal, None);
            assert!(
                window.has_active_dialog(cx),
                "closing QuickSwitcher by DialogId must leave unrelated stacked dialog open"
            );
            window.close_dialog_by_id(unrelated, cx);
            assert!(!window.has_active_dialog(cx));
        });

        // Reopening ChannelBrowser clears any stale filter query typed during a previous open.
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_browser(window, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.simulate_input("stale-query");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(
                window.focused_input(cx).map(|i| i.value(cx)),
                Some(SharedString::from("stale-query"))
            );
            app.update(cx, |app, cx| app.open_browser(window, cx));
            assert!(!window.has_active_dialog(cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_browser(window, cx));
            let _ = window.draw(cx);
            assert_eq!(
                window.focused_input(cx).map(|i| i.value(cx)),
                Some(SharedString::from("")),
                "reopening ChannelBrowser must clear stale filter query"
            );
        });
    }

    #[::gpui::test]
    fn app_wide_settings_changed_on_secondary_workspace_persist_to_primary_bridge(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let (b0, _c0) = cx.update(|cx| make_live_ws("T0ALPHA_AP", "Alpha", "C0ALPHA", cx));
        let (b1, _c1) = cx.update(|cx| make_live_ws("T0BETA_AP", "Beta", "C0BETA", cx));
        let mut fx = b0.snapshot(&HashMap::new()).expect("snapshot");
        fx.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0ALPHA_AP"),
                name: "Alpha".into(),
                domain: "t0alpha_ap".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0BETA_AP"),
                name: "Beta".into(),
                domain: "t0beta_ap".into(),
                ..Default::default()
            },
        ]);
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![b0, b1], window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // Switch to workspace 1 and change app-wide settings (Color Mode, Zoom, Font, Window State).
        let target_zoom = crate::zoom::ACTUAL_SIZE + 1;
        let target_font = 1; // "Comic Sans MS", distinct from DEFAULT_FONT (3)
        let target_frame: &[u8] = &[0xde, 0xad, 0xbe, 0xef];
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.switch_workspace(1, window, cx);
                assert_eq!(app.workspace, 1, "must be on secondary workspace");
                let mut next = app.preferences.read(cx).settings().clone();
                next.mode = AppearanceMode::Dark;
                next.zoom = target_zoom;
                next.font = target_font;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);
                app.remember_all_workspaces(&WINDOW_STATE, target_frame, cx);
            });
        });
        vcx.run_until_parked();

        // Cold launch reads bridges[0]: workspace 0 AND workspace 1 must both have the updated values.
        vcx.update(|_, cx| {
            let a = app.read(cx);
            for ix in [0, 1] {
                let local = a
                    .workspace_bridge(ix)
                    .expect("workspace bridge")
                    .all_local();
                assert_eq!(
                    COLOR_MODE.read(&local),
                    Some(AppearanceMode::Dark),
                    "workspace {ix} must persist COLOR_MODE"
                );
                assert_eq!(
                    ZOOM.read(&local),
                    Some(target_zoom),
                    "workspace {ix} must persist ZOOM"
                );
                assert_eq!(
                    FONT.read(&local),
                    Some(target_font),
                    "workspace {ix} must persist FONT"
                );
                assert_eq!(
                    WINDOW_STATE.read(&local).as_deref(),
                    Some(target_frame),
                    "workspace {ix} must persist WINDOW_STATE"
                );
            }
        });
    }

    #[::gpui::test]
    fn open_switcher_syncs_updated_fixture_counts(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let mut fx = fixtures::load();
        fx.counts.clear();
        fx.notify_levels.clear();
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // Initially counts are empty -> row 0 (current channel) has no mention pill.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_switcher(window, cx));
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("switcher-mention-pill-0").is_none(),
            "empty counts must render no mention pill on row 0"
        );

        // Close switcher, update `app.fixtures.counts` without calling `QuickSwitcher::set_fixtures`
        // directly (matching live `CountsUpdated`), then reopen switcher: row 0 must render the
        // updated mention pill.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_switcher(window, cx);
                let ch = app.channel.clone();
                let mut counts = HashMap::new();
                counts.insert(
                    ch.clone(),
                    slackless_core::api::ConversationCounts {
                        id: ch,
                        has_unreads: true,
                        mention_count: 3,
                        ..Default::default()
                    },
                );
                app.fixtures = Arc::new(app.fixtures.with_counts(counts));
                app.open_switcher(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("switcher-mention-pill-0").is_some(),
            "open_switcher must sync updated fixtures.counts into QuickSwitcher"
        );
    }

    #[::gpui::test]
    fn secondary_workspace_global_settings_and_emoji_tone_persist_without_overwriting_primary_palette(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let (b0, _c0) = cx.update(|cx| make_live_ws("T0ALPHA_SP", "Alpha", "C0ALPHA", cx));
        let (b1, _c1) = cx.update(|cx| make_live_ws("T0BETA_SP", "Beta", "C0BETA", cx));
        // Seed workspace 0 with an explicit Lagoon palette in WORKSPACE_PALETTE.
        if let Some(store0) = b0.store() {
            store0
                .lock()
                .expect("lock store0")
                .set_local(
                    &TeamId::from("T0ALPHA_SP"),
                    crate::bridge::WORKSPACE_PALETTE.name(),
                    &serde_json::to_string(&Palette::Lagoon).expect("encode Lagoon"),
                )
                .expect("seed workspace 0 palette");
        }
        let mut fx = b0.snapshot(&HashMap::new()).expect("snapshot");
        fx.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0ALPHA_SP"),
                name: "Alpha".into(),
                domain: "t0alpha_sp".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0BETA_SP"),
                name: "Beta".into(),
                domain: "t0beta_sp".into(),
                ..Default::default()
            },
        ]);
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![b0, b1], window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // Switch to workspace 1 and edit app-wide settings (enter_sends, clock_24h, vip_users,
        // skin_tone) AND workspace 1's per-workspace palette.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert_eq!(app.ws.explicit_palette, Some(Palette::Lagoon));
                app.switch_workspace(1, window, cx);
                assert_eq!(app.workspace, 1);
                let mut next = app.preferences.read(cx).settings().clone();
                next.enter_sends = false;
                next.clock_24h = true;
                next.vip_users = "@ada, U999".to_owned();
                next.skin_tone = 3;
                next.palette = Palette::Aubergine;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);
            });
        });
        vcx.run_until_parked();

        // Workspace 0 must have the updated global SETTINGS & EMOJI_TONE while preserving Lagoon!
        vcx.update(|_, cx| {
            let a = app.read(cx);
            let local0 = a.workspace_bridge(0).expect("bridge 0").all_local();
            let local1 = a.workspace_bridge(1).expect("bridge 1").all_local();

            for (ix, local) in [(0, &local0), (1, &local1)] {
                let s = SETTINGS
                    .read(local)
                    .expect("workspace must persist app-wide SETTINGS");
                assert!(
                    !s.enter_sends,
                    "workspace {ix} must persist enter_sends=false"
                );
                assert!(s.clock_24h, "workspace {ix} must persist clock_24h=true");
                assert_eq!(
                    s.vip_users, "@ada, U999",
                    "workspace {ix} must persist vip_users"
                );
                assert_eq!(
                    EMOJI_TONE.read(local),
                    Some(4),
                    "workspace {ix} must persist EMOJI_TONE"
                );
            }
            assert_eq!(
                crate::bridge::WORKSPACE_PALETTE.read(&local0),
                Some(Palette::Lagoon),
                "workspace 0 WORKSPACE_PALETTE must remain Lagoon"
            );
            assert_eq!(
                crate::bridge::read_workspace_palette(&local0),
                Some(Palette::Lagoon),
                "workspace 0 resolved palette must remain Lagoon"
            );
            assert_eq!(
                crate::bridge::WORKSPACE_PALETTE.read(&local1),
                Some(Palette::Aubergine),
                "workspace 1 WORKSPACE_PALETTE must persist Aubergine"
            );
        });
    }

    #[::gpui::test]
    fn unvisited_secondary_workspace_preserves_legacy_settings_palette_after_global_pref_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let (b0, _c0) = cx.update(|cx| make_live_ws("T0ALPHA_LP", "Alpha", "C0ALPHA", cx));
        let (b1, _c1) = cx.update(|cx| make_live_ws("T0BETA_LP", "Beta", "C0BETA", cx));
        // Seed unvisited secondary workspace 1 with a legacy pre-split `SETTINGS.palette = "Jade"`
        // and NO `WORKSPACE_PALETTE` key.
        if let Some(store1) = b1.store() {
            store1
                .lock()
                .expect("lock store1")
                .set_local(
                    &TeamId::from("T0BETA_LP"),
                    SETTINGS.name(),
                    r#"{"palette":"Jade","clock_24h":false}"#,
                )
                .expect("seed workspace 1 legacy SETTINGS");
        }
        let mut fx = b0.snapshot(&HashMap::new()).expect("snapshot");
        fx.set_rail_workspaces(vec![
            Team {
                id: TeamId::from("T0ALPHA_LP"),
                name: "Alpha".into(),
                domain: "t0alpha_lp".into(),
                ..Default::default()
            },
            Team {
                id: TeamId::from("T0BETA_LP"),
                name: "Beta".into(),
                domain: "t0beta_lp".into(),
                ..Default::default()
            },
        ]);
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new_multi(Arc::new(fx), vec![b0, b1], window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // While staying on Workspace 0 (never visiting Workspace 1), edit a global preference.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert_eq!(app.workspace, 0);
                let mut next = app.preferences.read(cx).settings().clone();
                next.clock_24h = true;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);
            });
        });
        vcx.run_until_parked();

        // Workspace 1's legacy Jade palette must have been migrated to WORKSPACE_PALETTE before
        // SETTINGS was rewritten, and switching to Workspace 1 must restore Jade.
        vcx.update(|window, cx| {
            let local1 = app
                .read(cx)
                .workspace_bridge(1)
                .expect("bridge 1")
                .all_local();
            assert!(
                SETTINGS
                    .read(&local1)
                    .expect("workspace 1 SETTINGS")
                    .clock_24h,
                "workspace 1 must receive the global clock_24h=true update"
            );
            assert_eq!(
                crate::bridge::WORKSPACE_PALETTE.read(&local1),
                Some(Palette::Jade),
                "workspace 1 legacy SETTINGS.palette must be migrated to WORKSPACE_PALETTE"
            );
            assert_eq!(
                crate::bridge::read_workspace_palette(&local1),
                Some(Palette::Jade),
                "workspace 1 resolved palette must remain Jade"
            );
            app.update(cx, |app, cx| {
                app.switch_workspace(1, window, cx);
                assert_eq!(
                    app.ws.explicit_palette,
                    Some(Palette::Jade),
                    "switching to previously unvisited workspace 1 must restore Jade"
                );
                assert_eq!(app.applied_theme.1, Palette::Jade);
            });
        });
    }

    #[::gpui::test]
    fn apply_preferences_previews_dm_sound_and_vip_sound_on_change(cx: &mut gpui::TestAppContext) {
        #[derive(Clone, Default)]
        struct SoundRecordingPlatform {
            played: Arc<Mutex<Vec<Vec<u8>>>>,
        }
        impl platform::Notifier for SoundRecordingPlatform {
            fn notify(&self, _: &str, _: &str) {}
        }
        impl platform::BadgeSetter for SoundRecordingPlatform {
            fn set_badge(&self, _: Option<&str>) {}
        }
        impl platform::IconSetter for SoundRecordingPlatform {
            fn set_icon(&self, _: &[u8]) {}
        }
        impl platform::AboutPanel for SoundRecordingPlatform {
            fn show_about(&self) {}
        }
        impl platform::FullScreenItem for SoundRecordingPlatform {
            fn drop_system_full_screen_item(&self) {}
        }
        impl platform::SoundPlayer for SoundRecordingPlatform {
            fn play_sound(&self, data: &[u8]) {
                self.played
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(data.to_vec());
            }
        }
        impl platform::StatusBarItem for SoundRecordingPlatform {
            fn update_status_bar(&self, _: Option<&[u8]>, _: &platform::StatusBarState) {}
            fn take_status_bar_action(&self) -> Option<platform::StatusBarAction> {
                None
            }
        }
        impl platform::AttentionRequester for SoundRecordingPlatform {
            fn request_attention(&self, _: bool) {}
        }
        impl platform::SpellChecker for SoundRecordingPlatform {
            fn check_spelling(&self, _: &str, _: Option<&str>) -> Vec<platform::Misspelling> {
                Vec::new()
            }
            fn spelling_guesses(&self, _: &str, _: Option<&str>) -> Vec<String> {
                Vec::new()
            }
            fn learn_word(&self, _: &str) {}
        }
        impl platform::ShellOpener for SoundRecordingPlatform {
            fn open_file(&self, _: &std::path::Path) -> Result<(), String> {
                Ok(())
            }
            fn reveal_in_file_manager(&self, _: &std::path::Path) -> Result<(), String> {
                Ok(())
            }
            fn open_url_in_browser(&self, _: &str, _: platform::BrowserApp) -> bool {
                false
            }
        }
        impl platform::LaunchAtLogin for SoundRecordingPlatform {
            fn set_launch_at_login(&self, _: bool) {}
        }
        impl platform::CalendarProvider for SoundRecordingPlatform {
            fn is_calendar_busy(&self) -> Option<bool> {
                None
            }
        }
        impl platform::SpeechAnnouncer for SoundRecordingPlatform {
            fn announce(&self, _: &str) {}
        }

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        let recorder = SoundRecordingPlatform::default();
        let played = recorder.played.clone();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.os = Rc::new(recorder.clone());

                // 1. Changing dm_sound plays preview for the new dm_sound choice.
                app.sound = Some((2, vec![22]));
                let mut next = app.preferences.read(cx).settings().clone();
                next.dm_sound = 2;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);

                // 2. Changing vip_sound plays preview for the new vip_sound choice.
                app.sound = Some((3, vec![33]));
                let mut next = app.preferences.read(cx).settings().clone();
                next.vip_sound = 3;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);

                // 3. Changing an unrelated preference does not replay any sound.
                let mut next = app.preferences.read(cx).settings().clone();
                next.clock_24h = !next.clock_24h;
                app.preferences
                    .update(cx, |prefs, cx| prefs.load_settings(next, window, cx));
                app.apply_preferences(window, cx);
            });
        });

        let calls = played
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            calls,
            vec![vec![22], vec![33]],
            "changing dm_sound and vip_sound must each trigger a preview playback once"
        );
    }

    #[::gpui::test]
    fn evict_signed_out_slot_closes_signed_out_workspace_popouts_only(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(
                Arc::new(fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // Helper to pop out one window and capture its newly created AnyWindowHandle.
        fn open_and_capture<F>(
            app: &Entity<App>,
            vcx: &mut gpui::VisualTestContext,
            f: F,
        ) -> gpui::AnyWindowHandle
        where
            F: FnOnce(&mut App, &mut Window, &mut Context<App>),
        {
            let before: Vec<_> = vcx.update(|_, cx| cx.windows());
            vcx.update(|window, cx| {
                app.update(cx, |a, cx| f(a, window, cx));
            });
            vcx.run_until_parked();
            vcx.update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find(|w| !before.contains(w))
                    .expect("popout window must open")
            })
        }

        // 1. Open a Conversation popout on workspace 0.
        let ws0_conv_win = open_and_capture(&app, vcx, |a, window, cx| {
            let ch0 = a.channel.clone();
            a.pop_out_conversation(ch0, window, cx);
        });

        // 2. Switch to workspace 1 and open both a Conversation popout and a Canvas popout on ws 1.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| a.switch_workspace(1, window, cx));
        });
        vcx.run_until_parked();
        let ws1_conv_win = open_and_capture(&app, vcx, |a, window, cx| {
            let ch1 = a.channel.clone();
            a.pop_out_conversation(ch1, window, cx);
        });
        let ws1_canvas_win = open_and_capture(&app, vcx, |a, window, cx| {
            let doc =
                crate::canvas::CanvasDoc::from_markdown("Runbook".into(), "Local".into(), "# Hi");
            a.pop_out_canvas(doc, None, window, cx);
        });

        // 3. Also open an active-following Activity popout (must remain open across ws 1 sign-out).
        let activity_win = open_and_capture(&app, vcx, |a, window, cx| {
            a.pop_out_activity(window, cx);
        });

        // 4. Sign out of workspace 1 -> switches to ws 0 and evicts slot 1.
        vcx.update(|window, cx| {
            app.update(cx, |a, cx| a.sign_out_in(1, window, cx));
        });
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            let open_wins = cx.windows();
            assert_eq!(app.read(cx).workspace, 0);
            assert!(
                !open_wins.contains(&ws1_conv_win),
                "signed-out workspace Conversation popout must be closed"
            );
            assert!(
                !open_wins.contains(&ws1_canvas_win),
                "signed-out workspace Canvas popout must be closed"
            );
            assert!(
                open_wins.contains(&ws0_conv_win),
                "remaining workspace Conversation popout must stay open"
            );
            assert!(
                open_wins.contains(&activity_win),
                "active-following Activity popout must stay open when another workspace signs out"
            );
        });
    }
}
