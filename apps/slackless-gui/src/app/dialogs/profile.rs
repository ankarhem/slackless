//! Profile editor, custom status sync, profile pane, and member hover cards.

use super::super::*;

/// Inspect SCIM / admin profile field lock flags from both `team.profile.get` metadata
/// (`loaded_locks`) and `user.extra` (`is_scim_managed`, `scim_locked_fields`, `locked_fields`)
/// so Profile Edit renders read-only lock indicators instead of failing silently (`F-SHELL-005`).
pub(crate) fn detect_locked_profile_fields(
    user: Option<&slackless_core::types::User>,
    loaded_locks: &[(String, String)],
) -> HashMap<String, String> {
    let mut locked = HashMap::new();
    for (key, reason) in loaded_locks {
        let norm = key.trim().to_ascii_lowercase();
        if !norm.is_empty() {
            locked.entry(norm).or_insert_with(|| reason.clone());
        }
    }
    if let Some(user) = user {
        let scim_reason = "Managed by SCIM / identity provider".to_owned();
        if user
            .extra
            .get("is_scim_managed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            for key in ["display_name", "title", "phone"] {
                locked
                    .entry(key.to_owned())
                    .or_insert_with(|| scim_reason.clone());
            }
        }
        for array_key in ["scim_locked_fields", "locked_fields"] {
            if let Some(arr) = user
                .extra
                .get(array_key)
                .and_then(serde_json::Value::as_array)
            {
                let reason = if array_key == "scim_locked_fields" {
                    scim_reason.clone()
                } else {
                    "Locked by workspace admin".to_owned()
                };
                for item in arr.iter().filter_map(serde_json::Value::as_str) {
                    let norm = item.trim().to_ascii_lowercase();
                    if !norm.is_empty() {
                        locked.entry(norm).or_insert_with(|| reason.clone());
                    }
                }
            }
        }
        if let Some(fields) = user
            .profile
            .fields
            .as_ref()
            .and_then(serde_json::Value::as_object)
        {
            for (id, entry) in fields {
                let is_locked = entry
                    .get("is_locked")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                    || entry
                        .get("is_protected")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                if is_locked {
                    let reason = "Locked by workspace admin".to_owned();
                    locked
                        .entry(id.to_ascii_lowercase())
                        .or_insert_with(|| reason.clone());
                    if let Some(label) = entry.get("label").and_then(serde_json::Value::as_str) {
                        locked
                            .entry(label.trim().to_ascii_lowercase())
                            .or_insert(reason);
                    }
                }
            }
        }
    }
    locked
}

/// Validate a non-empty IANA time zone string (e.g. `"Europe/Stockholm"`, `"America/New_York"`,
/// `"America/Argentina/Buenos_Aires"`, `"Etc/GMT+5"`, `"UTC"`).
pub(crate) fn is_valid_timezone(raw: &str) -> bool {
    let tz = raw.trim();
    if tz.is_empty() || tz.len() > 64 || tz.chars().any(char::is_whitespace) {
        return false;
    }
    if tz.starts_with('/') || tz.ends_with('/') {
        return false;
    }
    let segments: Vec<&str> = tz.split('/').collect();
    match segments.len() {
        1 => matches!(
            tz,
            "UTC"
                | "GMT"
                | "UCT"
                | "CET"
                | "EET"
                | "WET"
                | "MET"
                | "EST"
                | "CST"
                | "MST"
                | "PST"
                | "HST"
                | "EST5EDT"
                | "CST6CDT"
                | "MST7MDT"
                | "PST8PDT"
        ),
        2 | 3 => segments.iter().all(|seg| {
            !seg.is_empty()
                && seg.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
        }),
        _ => false,
    }
}

/// Stateful body for Slack's "Edit your profile" dialog so unlocked inputs submit on Enter,
/// timezone validation renders inline, and subscriptions drop cleanly on close.
struct ProfileEditorDialogView {
    app: gpui::WeakEntity<App>,
    origin_ws: usize,
    origin_epoch: u64,
    display_in: Entity<InputState>,
    title_in: Entity<InputState>,
    phone_in: Entity<InputState>,
    pronouns_in: Entity<InputState>,
    tz_in: Entity<InputState>,
    initial_display: String,
    initial_title: String,
    initial_phone: String,
    initial_pronouns: String,
    initial_pronouns_trimmed: String,
    initial_tz: String,
    initial_tz_trimmed: String,
    loaded_fields: Vec<(String, String)>,
    loaded_locks: Vec<(String, String)>,
    locked_map: HashMap<String, String>,
    show_pronouns: bool,
    tz_error: Option<&'static str>,
    _subs: Vec<Subscription>,
}

impl ProfileEditorDialogView {
    fn lock_reason(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| self.locked_map.get(*k).cloned())
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let d_locked = self
            .lock_reason(&["display_name", "display name"])
            .is_some();
        let t_locked = self.lock_reason(&["title"]).is_some();
        let p_locked = self.lock_reason(&["phone"]).is_some();
        let pr_locked = self.lock_reason(&["pronouns"]).is_some();
        let tz_locked = self.lock_reason(&["tz", "time zone", "timezone"]).is_some();

        let pronouns_val = self.pronouns_in.read(cx).value().trim().to_owned();
        let tz_val = self.tz_in.read(cx).value().trim().to_owned();
        if !tz_locked
            && tz_val != self.initial_tz_trimmed
            && !tz_val.is_empty()
            && !is_valid_timezone(&tz_val)
        {
            self.tz_error = Some(
                "Enter a valid IANA time zone (e.g. Europe/Stockholm or UTC), or leave blank to clear.",
            );
            cx.notify();
            notify(
                "Invalid time zone",
                "Use an IANA time zone like Europe/Stockholm or UTC, or leave blank to clear.",
                window,
                cx,
            );
            return;
        }
        self.tz_error = None;
        let show_pr = self.show_pronouns;
        let update = slackless_core::api::ProfileUpdate {
            display_name: (!d_locked).then(|| self.display_in.read(cx).value().trim().to_owned()),
            title: (!t_locked).then(|| self.title_in.read(cx).value().trim().to_owned()),
            phone: (!p_locked).then(|| self.phone_in.read(cx).value().trim().to_owned()),
            pronouns: (!pr_locked && pronouns_val != self.initial_pronouns_trimmed)
                .then(|| pronouns_val.clone()),
            tz: (!tz_locked && tz_val != self.initial_tz_trimmed).then_some(tz_val),
            ..Default::default()
        };
        let origin_ws = self.origin_ws;
        let origin_epoch = self.origin_epoch;
        let fields_save = self.loaded_fields.clone();
        let locks_save = self.loaded_locks.clone();
        if let Some(app) = self.app.upgrade() {
            app.update(cx, |app, cx| {
                if app.workspace_epoch != origin_epoch {
                    return;
                }
                let me_id = app.fixtures.self_user.clone();
                app.profile.update(cx, |profile, cx| {
                    profile.set_show_pronouns(show_pr, cx);
                    profile.set_user_profile(
                        me_id,
                        (!pronouns_val.is_empty()).then_some(pronouns_val),
                        fields_save,
                        locks_save,
                        cx,
                    );
                });
                let mut settings = app.preferences.read(cx).settings().clone();
                if settings.show_pronouns != show_pr {
                    settings.show_pronouns = show_pr;
                    app.preferences.update(cx, |prefs, cx| {
                        prefs.load_settings(settings.clone(), window, cx);
                    });
                    if let Some(ref mut saved) = app.saved_settings {
                        saved.show_pronouns = show_pr;
                    }
                    app.remember_settings_all_workspaces(&settings, cx);
                }
                if !app.fixtures.sample
                    && let Some(bridge) = app.workspace_bridge(origin_ws)
                {
                    bridge.send(WorkspaceCommand::UpdateProfile { update });
                }
                notify(
                    "Profile updated",
                    "Your profile changes were saved.",
                    window,
                    cx,
                );
            });
        }
        window.close_dialog(cx);
    }
}

impl Render for ProfileEditorDialogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border, card_bg, danger) = (
            theme.muted_foreground,
            theme.border,
            theme.secondary.opacity(0.45),
            theme.danger,
        );
        let display_lock = self.lock_reason(&["display_name", "display name"]);
        let title_lock = self.lock_reason(&["title"]);
        let phone_lock = self.lock_reason(&["phone"]);
        let pronouns_lock = self.lock_reason(&["pronouns"]);
        let tz_lock = self.lock_reason(&["tz", "time zone", "timezone"]);

        let field = |label: &'static str,
                     state: &Entity<InputState>,
                     current_val: &str,
                     lock: Option<&str>| {
            if let Some(reason) = lock {
                let shown = if current_val.trim().is_empty() {
                    "(Managed by organization)".to_owned()
                } else {
                    current_val.to_owned()
                };
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(label),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded_sm()
                                    .bg(card_bg)
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(
                                        Icon::new(IconName::Lock).size(px(10.)).text_color(muted),
                                    )
                                    .child("Locked"),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .bg(card_bg)
                            .text_sm()
                            .text_color(muted)
                            .child(shown),
                    )
                    .child(div().text_xs().text_color(muted).child(reason.to_owned()))
            } else {
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted)
                            .child(label),
                    )
                    .child(crate::ui::forms::single_line_input_box(state, cx))
            }
        };

        let show_pronouns_val = self.show_pronouns;
        let view_weak = cx.weak_entity();
        let show_pronouns_toggle =
            gpui_kit::component::checkbox::Checkbox::new("profile-show-pronouns")
                .debug_selector(|| "profile-show-pronouns".to_owned())
                .label("Display pronouns on my profile")
                .checked(show_pronouns_val)
                .on_click(move |checked, _, cx| {
                    let val = *checked;
                    let _ = view_weak.update(cx, |this, cx| {
                        this.show_pronouns = val;
                        cx.notify();
                    });
                });

        let this_photo = self.app.clone();
        let origin_ws = self.origin_ws;
        let origin_epoch = self.origin_epoch;
        let max_body_h = (window.viewport_size().height * 0.78).max(px(360.));
        let tz_error = self.tz_error;

        v_flex()
            .id("edit-profile-body")
            .max_h(max_body_h)
            .overflow_y_scroll()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Profile photo"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child("PNG, JPG, GIF or WebP up to 10 MB"),
                            ),
                    )
                    .child(
                        preferences::form_button(
                            Button::new("profile-upload-photo")
                                .debug_selector(|| "profile-upload-photo".to_owned())
                                .outline()
                                .icon(IconName::Image)
                                .label("Upload photo\u{2026}"),
                            cx,
                        )
                        .on_click(move |_, window, cx| {
                            let this_u = this_photo.clone();
                            let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: Some("Choose profile photo".into()),
                            });
                            window
                                .spawn(cx, async move |cx| {
                                    let Ok(Ok(Some(paths))) = rx.await else {
                                        return;
                                    };
                                    let Some(path) = paths.into_iter().next() else {
                                        return;
                                    };
                                    let filename = path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "avatar.png".to_owned());
                                    // Off the UI thread; the 10 MB limit is checked on
                                    // the file's size before anything is read.
                                    let bytes = match cx
                                        .background_executor()
                                        .spawn(read_profile_photo(path))
                                        .await
                                    {
                                        Ok(bytes) => bytes,
                                        Err(PhotoReadError::TooLarge) => {
                                            let _ = cx.update(|window, cx| {
                                                notify(
                                                    "Photo too large",
                                                    "Choose an image smaller than 10 MB.",
                                                    window,
                                                    cx,
                                                );
                                            });
                                            return;
                                        }
                                        Err(PhotoReadError::Unreadable(err)) => {
                                            let _ = cx.update(|window, cx| {
                                                notify(
                                                    "Could not read photo",
                                                    err.to_string(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                            return;
                                        }
                                    };
                                    let _ = cx.update(|window, cx| {
                                        let sent = this_u
                                            .update(cx, |app, _| {
                                                if app.workspace_epoch != origin_epoch {
                                                    return false;
                                                }
                                                if !app.fixtures.sample
                                                    && let Some(bridge) =
                                                        app.workspace_bridge(origin_ws)
                                                {
                                                    bridge.send(WorkspaceCommand::SetUserPhoto {
                                                        filename: filename.clone(),
                                                        bytes,
                                                    });
                                                }
                                                true
                                            })
                                            .unwrap_or(false);
                                        if sent {
                                            notify(
                                                "Profile photo",
                                                format!("Uploading {filename}\u{2026}"),
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                })
                                .detach();
                        }),
                    ),
            )
            .child(field(
                "Display name",
                &self.display_in,
                &self.initial_display,
                display_lock.as_deref(),
            ))
            .child(field(
                "Title",
                &self.title_in,
                &self.initial_title,
                title_lock.as_deref(),
            ))
            .child(field(
                "Phone",
                &self.phone_in,
                &self.initial_phone,
                phone_lock.as_deref(),
            ))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(field(
                        "Pronouns",
                        &self.pronouns_in,
                        &self.initial_pronouns,
                        pronouns_lock.as_deref(),
                    ))
                    .child(show_pronouns_toggle)
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(if show_pronouns_val {
                                "Visible on your profile by default."
                            } else {
                                "Hidden from teammates on your profile preview."
                            }),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(field(
                        "Time zone",
                        &self.tz_in,
                        &self.initial_tz,
                        tz_lock.as_deref(),
                    ))
                    .when_some(tz_error, |col, msg| {
                        col.child(
                            div()
                                .debug_selector(|| "profile-tz-error".to_owned())
                                .text_xs()
                                .text_color(danger)
                                .child(msg),
                        )
                    }),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .pt_2()
                    .child(
                        preferences::form_button(
                            Button::new("profile-edit-cancel").outline().label("Cancel"),
                            cx,
                        )
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        preferences::form_button(
                            Button::new("profile-edit-save")
                                .primary()
                                .label("Save Changes"),
                            cx,
                        )
                        .debug_selector(|| "profile-edit-save".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}

impl App {
    /// Whether Preferences pauses notifications on a status.
    pub(in crate::app) fn pause_on_status(&self, cx: &gpui_kit::gpui::App) -> bool {
        self.preferences
            .read(cx)
            .settings()
            .status_pauses_notifications
    }

    /// The signed-in user's status and pause in workspace `ix`.
    pub(in crate::app) fn self_state(&self, ix: usize) -> Option<&SelfState> {
        if ix == self.workspace {
            Some(&self.ws.self_state)
        } else {
            self.slots.get(ix).map(|slot| &slot.state.self_state)
        }
    }

    /// [`Self::self_state`], to change.
    pub(in crate::app) fn self_state_mut(&mut self, ix: usize) -> Option<&mut SelfState> {
        if ix == self.workspace {
            Some(&mut self.ws.self_state)
        } else {
            self.slots
                .get_mut(ix)
                .map(|slot| &mut slot.state.self_state)
        }
    }

    /// Send what workspace `ix`'s Slack still has to be told, through that workspace's own
    /// connection (none for a sample workspace); remember the state for the next launch when
    /// it changed, and show it.
    pub(in crate::app) fn deliver_self(
        &mut self,
        ix: usize,
        out: Vec<Outgoing>,
        cx: &mut Context<Self>,
    ) {
        let active = ix == self.workspace;
        let state = if active {
            Some(&mut self.ws)
        } else {
            self.slots.get_mut(ix).map(|slot| &mut slot.state)
        };
        let Some(state) = state else {
            return;
        };
        let saved = state.self_state.saved();
        let changed = state.remembered_self.as_ref() != Some(&saved);
        if changed {
            state.remembered_self = Some(saved.clone());
        }
        let bridge = if active {
            (!self.fixtures.sample).then_some(&self.bridge)
        } else {
            self.slots.get(ix).and_then(|slot| slot.bridge.as_ref())
        };
        if let Some(bridge) = bridge {
            for outgoing in &out {
                bridge.send(match outgoing {
                    Outgoing::Status(status) => WorkspaceCommand::UpdateProfile {
                        update: profile_update(status.as_ref()),
                    },
                    Outgoing::Snooze(minutes) => {
                        WorkspaceCommand::SetDndSnooze { minutes: *minutes }
                    }
                    Outgoing::EndSnooze => WorkspaceCommand::EndDndSnooze,
                    Outgoing::ReadDnd => WorkspaceCommand::ReadDnd,
                });
            }
            if changed && let Some(write) = bridge.remember(&crate::bridge::SELF_STATE, &saved) {
                cx.background_spawn(write).detach();
            }
        }
        if changed || !out.is_empty() {
            if active {
                self.push_self_state(cx);
                self.sync_focus_theme(cx);
            }
            self.sync_badge(cx);
        }
    }

    /// Run `op` on the signed-in user's state in every workspace, delivering what each returns.
    pub(in crate::app) fn for_each_self(
        &mut self,
        cx: &mut Context<Self>,
        mut op: impl FnMut(&mut SelfState) -> Vec<Outgoing>,
    ) {
        for ix in 0..self.slots.len() {
            if let Some(state) = self.self_state_mut(ix) {
                let out = op(state);
                self.deliver_self(ix, out, cx);
            }
        }
    }

    /// Slack reports workspace `ix`'s do-not-disturb snooze: an answer to a write, a read, or
    /// a push.
    pub(in crate::app) fn dnd_event(&mut self, ix: usize, event: &Event, cx: &mut Context<Self>) {
        use crate::status::{DndReport, snooze_end};
        let now = crate::messages::now_secs();
        let report = match event {
            Event::SelfDndAnswered(Ok(status)) => DndReport::Answered(snooze_end(status, now)),
            Event::SelfDndAnswered(Err(error)) => DndReport::Failed {
                too_long: error == "too_long",
            },
            Event::SelfDndRead(Some(status)) => DndReport::Read(snooze_end(status, now)),
            Event::SelfDndRead(None) => DndReport::ReadFailed,
            Event::SelfDndUpdated(status) => DndReport::Pushed(snooze_end(status, now)),
            _ => return,
        };
        let pause_on_status = self.pause_on_status(cx);
        if let Some(state) = self.self_state_mut(ix) {
            let out = state.dnd_report(report, pause_on_status, now);
            self.deliver_self(ix, out, cx);
        }
    }

    /// Workspace `ix`'s websocket connected (at launch, or again): read what Slack holds.
    pub(in crate::app) fn dnd_connected(&mut self, ix: usize, cx: &mut Context<Self>) {
        let now = crate::messages::now_secs();
        if let Some(state) = self.self_state_mut(ix) {
            let out = state.connected(now);
            self.deliver_self(ix, out, cx);
        }
    }

    /// People changed in background workspace `ix`: when the signed-in user is one, take
    /// Slack's copy of their status there (the shown workspace takes it from its snapshot).
    pub(in crate::app) fn background_users_changed(
        &mut self,
        ix: usize,
        users: &[UserId],
        cx: &mut Context<Self>,
    ) {
        let Some(bridge) = self.slots.get(ix).and_then(|slot| slot.bridge.as_ref()) else {
            return;
        };
        let Some(me) = bridge
            .self_user_id()
            .filter(|me| users.contains(me))
            .cloned()
        else {
            return;
        };
        let Some(read) = bridge.users(vec![me]) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let users = cx.background_executor().spawn(read).await;
            let Some(user) = users.first() else {
                return;
            };
            let remote = crate::status::UserStatus::from_profile(&user.profile);
            let _ = this.update(cx, |app, cx| {
                // Shown meanwhile, the workspace takes the status from its snapshot.
                if ix == app.workspace {
                    return;
                }
                let pause_on_status = app.pause_on_status(cx);
                if let Some(state) = app.self_state_mut(ix) {
                    let (_, out) =
                        state.remote_status(remote, pause_on_status, crate::messages::now_secs());
                    app.deliver_self(ix, out, cx);
                }
            });
        })
        .detach();
    }

    /// The user sets or clears their status: the status picker, the user menu, `/status clear`.
    pub(in crate::app) fn set_own_status(
        &mut self,
        status: Option<crate::status::UserStatus>,
        cx: &mut Context<Self>,
    ) {
        let pause_on_status = self.pause_on_status(cx);
        let out =
            self.ws
                .self_state
                .set_own_status(status, pause_on_status, crate::messages::now_secs());
        self.deliver_self(self.workspace, out, cx);
    }

    /// The user pauses notifications until `until` (Unix seconds), or resumes them with `None`:
    /// `/dnd`, Pause in the user menu, or the menu bar.
    pub(in crate::app) fn set_manual_dnd(&mut self, until: Option<i64>, cx: &mut Context<Self>) {
        let pause_on_status = self.pause_on_status(cx);
        let out = self
            .ws
            .self_state
            .pause(until, pause_on_status, crate::messages::now_secs());
        self.deliver_self(self.workspace, out, cx);
    }

    /// Focus mode on with `preset` (an index into `FOCUS_DURATIONS`), or off with `None`.
    pub(in crate::app) fn set_focus(&mut self, preset: Option<usize>, cx: &mut Context<Self>) {
        let pause_on_status = self.pause_on_status(cx);
        let auto_status = self.preferences.read(cx).settings().focus_auto_status;
        let now = crate::messages::now_secs();
        let state = &mut self.ws.self_state;
        let out = match preset {
            Some(preset) => state.start_focus(preset, auto_status, pause_on_status, now),
            None => state.stop_focus(pause_on_status, now),
        };
        self.deliver_self(self.workspace, out, cx);
    }

    /// Open Slack's "Edit your profile" dialog for the signed-in user (display name, title,
    /// phone, pronouns), persisting via `users.profile.set`.
    pub(in crate::app) fn open_profile_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let me = self.fixtures.user(&self.fixtures.self_user).cloned();
        let initial_display = me
            .as_ref()
            .and_then(|u| u.profile.display_name.clone())
            .unwrap_or_default();
        let initial_title = me
            .as_ref()
            .and_then(|u| u.profile.title.clone())
            .unwrap_or_default();
        let initial_phone = me
            .as_ref()
            .and_then(|u| u.profile.phone.clone())
            .unwrap_or_default();
        let (loaded_pronouns, loaded_fields) = self
            .profile
            .read(cx)
            .loaded_profile(&self.fixtures.self_user);
        let loaded_locks = self
            .profile
            .read(cx)
            .loaded_locked_fields(&self.fixtures.self_user);
        let locked_map = detect_locked_profile_fields(me.as_ref(), &loaded_locks);
        let initial_show_pronouns = self.preferences.read(cx).settings().show_pronouns;
        let initial_pronouns = loaded_pronouns
            .or_else(|| me.as_ref().and_then(|u| u.profile.pronouns.clone()))
            .or_else(|| {
                self.fixtures
                    .profile_extras
                    .get(&self.fixtures.self_user)
                    .and_then(|e| e.pronouns.clone())
            })
            .unwrap_or_default();
        let initial_pronouns_trimmed = initial_pronouns.trim().to_owned();
        let initial_tz = me.as_ref().and_then(|u| u.tz.clone()).unwrap_or_default();
        let initial_tz_trimmed = initial_tz.trim().to_owned();

        let this = cx.entity().downgrade();
        let origin_ws = self.workspace;
        let origin_epoch = self.workspace_epoch;
        let view = cx.new(|cx| {
            let display_in = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder("Display name");
                s.set_value(initial_display.clone(), window, cx);
                s
            });
            let title_in = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder("What I do (e.g. Developer)");
                s.set_value(initial_title.clone(), window, cx);
                s
            });
            let phone_in = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder("Phone number");
                s.set_value(initial_phone.clone(), window, cx);
                s
            });
            let pronouns_in = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder("Pronouns (optional)");
                s.set_value(initial_pronouns.clone(), window, cx);
                s
            });
            let tz_in = cx.new(|cx| {
                let mut s =
                    InputState::new(window, cx).placeholder("Time zone (e.g. Europe/Stockholm)");
                s.set_value(initial_tz.clone(), window, cx);
                s
            });
            let mut subs = Vec::with_capacity(5);
            for input in [&display_in, &title_in, &phone_in, &pronouns_in] {
                subs.push(cx.subscribe_in(
                    input,
                    window,
                    |this: &mut ProfileEditorDialogView, _, event: &InputEvent, window, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            this.save(window, cx);
                        }
                    },
                ));
            }
            subs.push(cx.subscribe_in(
                &tz_in,
                window,
                |this: &mut ProfileEditorDialogView, _, event: &InputEvent, window, cx| match event
                {
                    InputEvent::PressEnter { .. } => this.save(window, cx),
                    InputEvent::Change if this.tz_error.is_some() => {
                        this.tz_error = None;
                        cx.notify();
                    }
                    _ => {}
                },
            ));
            ProfileEditorDialogView {
                app: this,
                origin_ws,
                origin_epoch,
                display_in,
                title_in,
                phone_in,
                pronouns_in,
                tz_in,
                initial_display,
                initial_title,
                initial_phone,
                initial_pronouns,
                initial_pronouns_trimmed,
                initial_tz,
                initial_tz_trimmed,
                loaded_fields,
                loaded_locks,
                locked_map,
                show_pronouns: initial_show_pronouns,
                tz_error: None,
                _subs: subs,
            }
        });
        let initial_focus = {
            let v = view.read(cx);
            [
                (
                    &v.display_in,
                    v.lock_reason(&["display_name", "display name"]).is_some(),
                ),
                (&v.title_in, v.lock_reason(&["title"]).is_some()),
                (&v.phone_in, v.lock_reason(&["phone"]).is_some()),
                (&v.pronouns_in, v.lock_reason(&["pronouns"]).is_some()),
                (
                    &v.tz_in,
                    v.lock_reason(&["tz", "time zone", "timezone"]).is_some(),
                ),
            ]
            .into_iter()
            .find(|(_, locked)| !*locked)
            .map(|(input, _)| input.read(cx).focus_handle(cx))
            .unwrap_or_else(|| v.display_in.read(cx).focus_handle(cx))
        };
        crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, _| {
            dialog
                .title("Edit your profile")
                .w(px(460.))
                .child(view.clone())
        });
    }

    /// Slack's profile pane. Opened from an open thread it stacks over the thread, which
    /// stays loaded under it: the transcript drops the thread's tint while the profile
    /// shows, and the profile's back chevron returns to the thread.
    pub(in crate::app) fn open_profile(&mut self, user: UserId, cx: &mut Context<Self>) {
        self.close_hover_card(cx);
        let over_thread = matches!(
            self.right_pane,
            RightPane::Thread | RightPane::Profile { over_thread: true }
        );
        if !self.fixtures.sample {
            self.bridge
                .send(WorkspaceCommand::FetchUserProfile(user.clone()));
        }
        self.profile
            .update(cx, |profile, cx| profile.open(user, over_thread, cx));
        self.set_right_pane(RightPane::Profile { over_thread }, cx);
        cx.notify();
    }

    // ---------------------------------------------------------------------------
    // Slack's member profile hover card (`hover_card.rs`): dwell open, grace close.
    // ---------------------------------------------------------------------------

    /// The pointer entered a profile hover trigger (an @mention pill or an author name):
    /// dwell before showing, so a sweeping pointer never flashes the card. A user the
    /// snapshot lacks (an external member) is resolved right away, so the card has a name
    /// by the time the dwell ends.
    pub(crate) fn profile_hover_entered(
        &mut self,
        trigger: hover_card::Trigger,
        cx: &mut Context<Self>,
    ) {
        self.close_link_hover_card(cx);
        self.link_hover.trigger = None;
        let unchanged = self.profile_hover.trigger.as_ref() == Some(&trigger);
        let same_open_card = self
            .profile_hover
            .card
            .as_ref()
            .is_some_and(|card| card.key == trigger.key && card.user == trigger.user);
        self.profile_hover.grace = None;
        self.profile_hover.trigger = Some(trigger.clone());
        if self.fixtures.user(&trigger.user).is_none() {
            self.resolve_users(std::iter::once(trigger.user.clone()));
        }
        if unchanged || same_open_card {
            return;
        }
        let (key, user) = (trigger.key.clone(), trigger.user.clone());
        self.profile_hover.dwell = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(hover_card::DWELL_MS))
                .await;
            let _ = this.update(cx, |app, cx| app.hover_dwell_elapsed(&key, &user, cx));
        }));
    }

    /// The pointer left the trigger registered under `key`. A leave from any other element
    /// (the pointer crossed straight onto a newer trigger before this frame's hover diff)
    /// is stale and drops.
    pub(crate) fn profile_hover_left(&mut self, key: &SharedString, cx: &mut Context<Self>) {
        if !self
            .profile_hover
            .trigger
            .as_ref()
            .is_some_and(|trigger| trigger.key == *key)
        {
            return;
        }
        self.profile_hover.trigger = None;
        self.profile_hover.dwell = None; // left before the dwell: no card
        self.hover_card_maybe_close(cx);
    }

    /// The dwell elapsed with the pointer still on `key`'s trigger: show the card.
    pub(in crate::app) fn hover_dwell_elapsed(
        &mut self,
        key: &SharedString,
        user: &UserId,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self
            .profile_hover
            .trigger
            .clone()
            .filter(|trigger| trigger.key == *key && trigger.user == *user)
        else {
            return; // the pointer moved on (or left) before the dwell ended
        };
        self.profile_hover.card = Some(trigger);
        self.profile_hover.grace = None;
        cx.notify();
    }

    /// The grace elapsed without the pointer returning to the trigger or into the card.
    pub(in crate::app) fn hover_grace_elapsed(&mut self, cx: &mut Context<Self>) {
        if self.profile_hover.trigger.is_some() || self.profile_hover.inside {
            return; // the pointer came back before the grace closed the card
        }
        self.profile_hover.grace = None;
        if self.profile_hover.card.take().is_some() {
            cx.notify();
        }
    }

    /// The pointer entered / left the open card: entering cancels a pending close (the
    /// pointer crossed the gap from its trigger); leaving starts the grace.
    pub(in crate::app) fn hover_card_hovered(&mut self, inside: bool, cx: &mut Context<Self>) {
        if self.profile_hover.inside == inside {
            return;
        }
        self.profile_hover.inside = inside;
        if inside {
            self.profile_hover.grace = None;
        } else {
            self.hover_card_maybe_close(cx);
        }
    }

    /// Start the card's close grace, unless the pointer is still on its trigger or inside the
    /// card, or a grace is already running.
    pub(in crate::app) fn hover_card_maybe_close(&mut self, cx: &mut Context<Self>) {
        if self.profile_hover.card.is_none()
            || self.profile_hover.trigger.is_some()
            || self.profile_hover.inside
            || self.profile_hover.grace.is_some()
        {
            return;
        }
        self.profile_hover.grace = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(hover_card::GRACE_MS))
                .await;
            let _ = this.update(cx, |app, cx| app.hover_grace_elapsed(cx));
        }));
    }

    /// Close the card outright: a click outside, Escape, a conversation switch, or an
    /// action opened from it. The trigger stays, so the card does not come back until the
    /// pointer re-enters it.
    pub(in crate::app) fn close_hover_card(&mut self, cx: &mut Context<Self>) {
        let closed = self.profile_hover.card.take().is_some();
        self.profile_hover.inside = false;
        self.profile_hover.grace = None;
        self.profile_hover.dwell = None;
        let closed_link = self.close_link_hover_card_inner();
        if closed || closed_link {
            cx.notify();
        }
    }

    // -----------------------------------------------------------------------
    // Slack's interactive link hover card (`hover_card.rs`): dwell open, grace close.
    // -----------------------------------------------------------------------

    pub(crate) fn link_hover_entered(
        &mut self,
        trigger: hover_card::LinkTrigger,
        cx: &mut Context<Self>,
    ) {
        // Cancel any pending or open profile hover card so two hover cards never overlap.
        self.profile_hover.dwell = None;
        self.profile_hover.grace = None;
        self.profile_hover.inside = false;
        self.profile_hover.trigger = None;
        if self.profile_hover.card.take().is_some() {
            cx.notify();
        }
        let unchanged = self.link_hover.trigger.as_ref() == Some(&trigger);
        let same_open_card = self
            .link_hover
            .card
            .as_ref()
            .is_some_and(|card| card.key == trigger.key && card.url == trigger.url);
        self.link_hover.grace = None;
        self.link_hover.trigger = Some(trigger.clone());
        if unchanged || same_open_card {
            return;
        }
        let (key, url) = (trigger.key.clone(), trigger.url.clone());
        self.link_hover.dwell = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(hover_card::DWELL_MS))
                .await;
            let _ = this.update(cx, |app, cx| app.link_hover_dwell_elapsed(&key, &url, cx));
        }));
    }

    pub(crate) fn link_hover_left(&mut self, key: &SharedString, cx: &mut Context<Self>) {
        if !self
            .link_hover
            .trigger
            .as_ref()
            .is_some_and(|trigger| trigger.key == *key)
        {
            return;
        }
        self.link_hover.trigger = None;
        self.link_hover.dwell = None;
        self.link_hover_card_maybe_close(cx);
    }

    pub(in crate::app) fn link_hover_dwell_elapsed(
        &mut self,
        key: &SharedString,
        url: &SharedString,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = self
            .link_hover
            .trigger
            .clone()
            .filter(|trigger| trigger.key == *key && trigger.url == *url)
        else {
            return;
        };
        self.link_hover.card = Some(trigger);
        self.link_hover.grace = None;
        cx.notify();
    }

    pub(in crate::app) fn link_hover_grace_elapsed(&mut self, cx: &mut Context<Self>) {
        if self.link_hover.trigger.is_some() || self.link_hover.inside {
            return;
        }
        self.link_hover.grace = None;
        if self.link_hover.card.take().is_some() {
            cx.notify();
        }
    }

    pub(in crate::app) fn link_hover_card_hovered(&mut self, inside: bool, cx: &mut Context<Self>) {
        if self.link_hover.inside == inside {
            return;
        }
        self.link_hover.inside = inside;
        if inside {
            self.link_hover.grace = None;
        } else {
            self.link_hover_card_maybe_close(cx);
        }
    }

    pub(in crate::app) fn link_hover_card_maybe_close(&mut self, cx: &mut Context<Self>) {
        if self.link_hover.card.is_none()
            || self.link_hover.trigger.is_some()
            || self.link_hover.inside
            || self.link_hover.grace.is_some()
        {
            return;
        }
        self.link_hover.grace = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(hover_card::GRACE_MS))
                .await;
            let _ = this.update(cx, |app, cx| app.link_hover_grace_elapsed(cx));
        }));
    }

    fn close_link_hover_card_inner(&mut self) -> bool {
        let closed = self.link_hover.card.take().is_some();
        self.link_hover.inside = false;
        self.link_hover.grace = None;
        self.link_hover.dwell = None;
        closed
    }

    pub(crate) fn close_link_hover_card(&mut self, cx: &mut Context<Self>) {
        if self.close_link_hover_card_inner() {
            cx.notify();
        }
    }
}

/// Slack's `users.setPhoto` limit.
const MAX_PROFILE_PHOTO_BYTES: u64 = 10 * 1024 * 1024;

/// Why a picked profile photo was not read: over the 10 MB limit (decided on the file's size
/// before anything is read), or unreadable.
enum PhotoReadError {
    TooLarge,
    Unreadable(std::io::Error),
}

/// Read a picked profile photo off the UI thread.
async fn read_profile_photo(path: std::path::PathBuf) -> Result<Vec<u8>, PhotoReadError> {
    match std::fs::metadata(&path) {
        Ok(meta) if meta.len() > MAX_PROFILE_PHOTO_BYTES => Err(PhotoReadError::TooLarge),
        _ => match std::fs::read(&path) {
            Ok(bytes) if bytes.len() as u64 <= MAX_PROFILE_PHOTO_BYTES => Ok(bytes),
            Ok(_) => Err(PhotoReadError::TooLarge),
            Err(err) => Err(PhotoReadError::Unreadable(err)),
        },
    }
}

/// The status as `users.profile.set` takes it (`None` clears it).
fn profile_update(
    status: Option<&crate::status::UserStatus>,
) -> slackless_core::api::ProfileUpdate {
    match status {
        Some(s) => {
            let emoji = s.emoji.trim_matches(':');
            slackless_core::api::ProfileUpdate {
                status_text: Some(s.text.clone()),
                status_emoji: Some(if emoji.is_empty() {
                    String::new()
                } else {
                    format!(":{emoji}:")
                }),
                status_expiration: Some(s.expiration.unwrap_or(0)),
                ..Default::default()
            }
        }
        None => slackless_core::api::ProfileUpdate {
            status_text: Some(String::new()),
            status_emoji: Some(String::new()),
            status_expiration: Some(0),
            ..Default::default()
        },
    }
}

#[cfg(test)]
impl App {
    /// Inspect `(profile_trigger, profile_card, link_trigger, link_card)` presence in tests.
    pub(crate) fn hover_state_for_test(&self) -> (bool, bool, bool, bool) {
        (
            self.profile_hover.trigger.is_some(),
            self.profile_hover.card.is_some(),
            self.link_hover.trigger.is_some(),
            self.link_hover.card.is_some(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::gpui::test]
    fn link_hover_entered_before_dwell_cancels_pending_profile_hover_and_vice_versa(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let fx = fixtures::load();
        let peer = fx
            .people()
            .find(|u| u.id != fx.self_user && !u.is_bot)
            .expect("peer user")
            .id
            .clone();

        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fx), CoreBridge::offline(), window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");

        let profile_trigger = hover_card::Trigger {
            key: SharedString::from("mention-1"),
            user: peer,
            anchor: gpui::Bounds::default(),
        };
        let link_trigger = hover_card::LinkTrigger {
            key: SharedString::from("link-1"),
            url: SharedString::from("https://example.com/docs"),
            anchor: gpui::Bounds::default(),
            handler: None,
        };

        // 1. Start profile dwell, then enter a link trigger before DWELL_MS elapses.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.profile_hover_entered(profile_trigger.clone(), cx);
                assert!(app.profile_hover.dwell.is_some());
                assert!(app.profile_hover.trigger.is_some());
                assert!(app.profile_hover.card.is_none());
            });
        });
        vcx.executor()
            .advance_clock(Duration::from_millis(hover_card::DWELL_MS / 2));
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.link_hover_entered(link_trigger.clone(), cx);
                assert!(
                    app.profile_hover.dwell.is_none(),
                    "entering a link trigger must unconditionally cancel pending profile dwell"
                );
                assert!(app.profile_hover.trigger.is_none());
                assert!(app.profile_hover.grace.is_none());
                assert!(!app.profile_hover.inside);
                assert!(app.link_hover.dwell.is_some());
            });
        });

        // Wait past DWELL_MS: only the link hover card may open (never both overlapping).
        vcx.executor()
            .advance_clock(Duration::from_millis(hover_card::DWELL_MS + 50));
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let app = app.read(cx);
            assert!(
                app.profile_hover.card.is_none(),
                "cancelled profile dwell must not open a profile hover card"
            );
            assert!(
                app.link_hover.card.as_ref() == Some(&link_trigger),
                "link hover card must open once its dwell completes"
            );
        });

        // 2. Entering a profile trigger closes the link card and clears `link_hover.trigger`,
        //    so moving back onto the same link trigger re-arms its dwell cleanly.
        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.profile_hover_entered(profile_trigger.clone(), cx);
                assert!(app.link_hover.card.is_none());
                assert!(app.link_hover.dwell.is_none());
                assert!(
                    app.link_hover.trigger.is_none(),
                    "profile_hover_entered must clear link_hover.trigger"
                );
            });
        });

        vcx.update(|_, cx| {
            app.update(cx, |app, cx| {
                app.link_hover_entered(link_trigger.clone(), cx);
                assert!(
                    app.link_hover.dwell.is_some(),
                    "re-entering the same link trigger after profile hover must arm dwell"
                );
            });
        });
        vcx.executor()
            .advance_clock(Duration::from_millis(hover_card::DWELL_MS + 50));
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let app = app.read(cx);
            assert!(app.profile_hover.card.is_none());
            assert!(app.link_hover.card.as_ref() == Some(&link_trigger));
        });
    }

    #[::gpui::test]
    fn profile_editor_unchecking_show_pronouns_preserves_server_pronouns_and_guards_workspace_epoch(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::sync::Mutex;

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Profile, TeamId, User};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let team_id = TeamId::from("T0PROF");
        let me_id = UserId::from("U0ME");
        let (bridge, core) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Profile Co".into(),
                        domain: "profileco".into(),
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
            store
                .upsert_users(
                    &team_id,
                    &[User {
                        id: me_id.clone(),
                        name: "self.user".into(),
                        real_name: Some("Self User".into()),
                        profile: Profile {
                            display_name: Some("Self".into()),
                            pronouns: Some("they/them".into()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }],
                )
                .expect("upsert self user");
            let session = Session {
                team_id: team_id.clone(),
                user_id: me_id.clone(),
                workspace_url: "https://profileco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
        });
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

        // (a) Unchecking "Display pronouns on my profile" must NOT send `pronouns: Some("")`,
        //     and must sync `settings.show_pronouns` and `saved_settings.show_pronouns`.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                let cur = app.preferences.read(cx).settings().clone();
                assert!(cur.show_pronouns, "show_pronouns defaults to true");
                app.saved_settings = Some(cur);
                app.open_profile_editor(window, cx);
            });
            let _ = window.draw(cx);
        });
        let cb_pt = vcx
            .debug_bounds("profile-show-pronouns")
            .expect("profile-show-pronouns checkbox")
            .center();
        vcx.simulate_click(cb_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        let save_pt = vcx
            .debug_bounds("profile-edit-save")
            .expect("profile-edit-save button")
            .center();
        vcx.simulate_click(save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();

        let cmds = core.drain_commands();
        let update_cmd = cmds.iter().find_map(|c| match c {
            Command::Workspace(WorkspaceCommand::UpdateProfile { update }) => Some(update),
            _ => None,
        });
        let update = update_cmd.expect("Save Changes must emit UpdateProfile");
        assert_ne!(
            update.pronouns.as_deref(),
            Some(""),
            "unchecking Display pronouns must NOT wipe server pronouns with empty string: {update:?}"
        );
        assert!(
            update.pronouns.is_none(),
            "unchanged pronouns field should be omitted from UpdateProfile: {update:?}"
        );
        vcx.update(|_, cx| {
            let app_ref = app.read(cx);
            assert!(
                !app_ref.preferences.read(cx).settings().show_pronouns,
                "local show_pronouns setting must be unchecked"
            );
            assert_eq!(
                app_ref.saved_settings.as_ref().map(|s| s.show_pronouns),
                Some(false),
                "saved_settings.show_pronouns must stay in sync"
            );
            let (stored_pr, _) = app_ref.profile.read(cx).loaded_profile(&me_id);
            assert_eq!(
                stored_pr.as_deref(),
                Some("they/them"),
                "local profile pronouns must be retained when merely hiding display"
            );
        });

        // (b) Save Changes after a workspace_epoch change must be ignored (no UpdateProfile).
        let _ = core.drain_commands();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_profile_editor(window, cx);
            });
            let _ = window.draw(cx);
        });
        let cb_pt = vcx
            .debug_bounds("profile-show-pronouns")
            .expect("profile-show-pronouns checkbox")
            .center();
        vcx.simulate_click(cb_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            app.update(cx, |app, _| {
                app.workspace_epoch = app.workspace_epoch.wrapping_add(1);
            });
        });
        let save_pt = vcx
            .debug_bounds("profile-edit-save")
            .expect("profile-edit-save button")
            .center();
        vcx.simulate_click(save_pt, gpui::Modifiers::default());
        vcx.run_until_parked();

        let stale_cmds = core.drain_commands();
        assert!(
            !stale_cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::UpdateProfile { .. })
            )),
            "Save Changes after workspace_epoch change must NOT send UpdateProfile: {stale_cmds:?}"
        );
        vcx.update(|_, cx| {
            assert!(
                !app.read(cx).preferences.read(cx).settings().show_pronouns,
                "stale Save Changes must NOT mutate preferences after workspace_epoch change"
            );
        });
    }

    #[test]
    fn timezone_format_validation_accepts_iana_zones_and_rejects_malformed() {
        for good in [
            "Europe/Stockholm",
            "America/New_York",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+5",
            "Etc/GMT-2",
            "UTC",
            "GMT",
        ] {
            assert!(
                is_valid_timezone(good),
                "expected valid timezone {good:?} to pass"
            );
        }
        for bad in [
            "",
            "   ",
            "Stockholm",
            "not a timezone",
            "Europe/",
            "/Stockholm",
            "Europe//Stockholm",
            "Europe/Stock holm",
            "123/456",
            "A/B/C/D",
            "Europe/Stockholm!",
        ] {
            assert!(
                !is_valid_timezone(bad),
                "expected invalid timezone {bad:?} to be rejected"
            );
        }
    }

    #[::gpui::test]
    fn profile_editor_focuses_first_input_submits_on_enter_validates_and_clears_timezone(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::sync::Mutex;

        use gpui_kit::base::Root;
        use slackless_core::auth::Session;
        use slackless_core::store::Store;
        use slackless_core::types::{Profile, TeamId, User};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });

        let team_id = TeamId::from("T0PROFTZ");
        let me_id = UserId::from("U0ME");
        let (bridge, core) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "TZ Co".into(),
                        domain: "tzco".into(),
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
            store
                .upsert_users(
                    &team_id,
                    &[User {
                        id: me_id.clone(),
                        name: "me".into(),
                        real_name: Some("Self User".into()),
                        tz: Some("Europe/Stockholm".into()),
                        profile: Profile {
                            display_name: Some("Self".into()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }],
                )
                .expect("upsert self user");
            let session = Session {
                team_id: team_id.clone(),
                user_id: me_id.clone(),
                workspace_url: "https://tzco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
        });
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

        // 1. Opening focuses first input (`display_in`), and PressEnter submits immediately.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_profile_editor(window, cx));
            let _ = window.draw(cx);
            assert_eq!(
                window.focused_input(cx).map(|i| i.value(cx)),
                Some(SharedString::from("Self")),
                "Profile Editor must focus the first unlocked input (display_name) on open"
            );
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "PressEnter in Profile Editor input must save and close dialog"
            );
        });
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::UpdateProfile { update })
                    if update.tz.is_none()
            )),
            "PressEnter with unchanged tz must emit UpdateProfile without tz override: {cmds:?}"
        );

        // 2. Invalid non-empty timezone keeps dialog open with inline error, and clearing tz to
        //    empty emits `tz: Some("")` so the user can clear their timezone override.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_profile_editor(window, cx));
            let _ = window.draw(cx);
        });
        // Tab from display_name -> title -> phone -> pronouns -> tz (or update focused input via direct tabbing).
        // Use a direct view instance to verify invalid tz and clearing tz deterministically.
        let view_slot: Rc<RefCell<Option<Entity<ProfileEditorDialogView>>>> =
            Rc::new(RefCell::new(None));
        let view_in = view_slot.clone();
        let app_weak = app.downgrade();
        vcx.update(|window, cx| {
            window.close_dialog(cx);
            let view = cx.new(|cx| {
                let display_in = cx.new(|cx| InputState::new(window, cx));
                let title_in = cx.new(|cx| InputState::new(window, cx));
                let phone_in = cx.new(|cx| InputState::new(window, cx));
                let pronouns_in = cx.new(|cx| InputState::new(window, cx));
                let tz_in = cx.new(|cx| {
                    let mut s = InputState::new(window, cx);
                    s.set_value("not a tz".to_owned(), window, cx);
                    s
                });
                ProfileEditorDialogView {
                    app: app_weak,
                    origin_ws: 0,
                    origin_epoch: app.read(cx).workspace_epoch,
                    display_in,
                    title_in,
                    phone_in,
                    pronouns_in,
                    tz_in,
                    initial_display: String::new(),
                    initial_title: String::new(),
                    initial_phone: String::new(),
                    initial_pronouns: String::new(),
                    initial_pronouns_trimmed: String::new(),
                    initial_tz: "Europe/Stockholm".to_owned(),
                    initial_tz_trimmed: "Europe/Stockholm".to_owned(),
                    loaded_fields: Vec::new(),
                    loaded_locks: Vec::new(),
                    locked_map: HashMap::new(),
                    show_pronouns: true,
                    tz_error: None,
                    _subs: Vec::new(),
                }
            });
            *view_in.borrow_mut() = Some(view.clone());
            window.open_dialog(cx, move |dialog, _, _| dialog.child(view.clone()));
            let _ = window.draw(cx);
        });
        let view = view_slot
            .borrow_mut()
            .take()
            .expect("ProfileEditorDialogView");
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.save(window, cx));
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "invalid non-empty timezone must keep Profile Editor dialog open"
            );
            assert!(
                view.read(cx).tz_error.is_some(),
                "invalid non-empty timezone must set inline tz_error"
            );
        });
        assert!(
            vcx.debug_bounds("profile-tz-error").is_some(),
            "inline profile-tz-error must render on invalid timezone"
        );
        assert!(
            core.drain_commands().is_empty(),
            "invalid timezone must not emit UpdateProfile"
        );

        // Clearing `tz_in` to "" must emit `tz: Some("")` and close the dialog.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.tz_in
                    .update(cx, |s, cx| s.set_value(String::new(), window, cx));
                v.save(window, cx);
            });
            assert!(
                !window.has_active_dialog(cx),
                "clearing timezone to empty must save and close dialog"
            );
        });
        let clear_cmds = core.drain_commands();
        assert!(
            clear_cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::UpdateProfile { update })
                    if update.tz.as_deref() == Some("")
            )),
            "clearing timezone must emit UpdateProfile with tz: Some(\"\"), got {clear_cmds:?}"
        );

        // 3. Unmodified Slack timezone outside the single-segment allowlist (e.g. "Japan") must
        //    NOT block saving unrelated profile edits when the user did not change tz.
        let view2_slot: Rc<RefCell<Option<Entity<ProfileEditorDialogView>>>> =
            Rc::new(RefCell::new(None));
        let view2_in = view2_slot.clone();
        let app_weak2 = app.downgrade();
        vcx.update(|window, cx| {
            let view = cx.new(|cx| {
                let display_in = cx.new(|cx| {
                    let mut s = InputState::new(window, cx);
                    s.set_value("Renamed Self".to_owned(), window, cx);
                    s
                });
                let title_in = cx.new(|cx| InputState::new(window, cx));
                let phone_in = cx.new(|cx| InputState::new(window, cx));
                let pronouns_in = cx.new(|cx| InputState::new(window, cx));
                let tz_in = cx.new(|cx| {
                    let mut s = InputState::new(window, cx);
                    s.set_value("Japan".to_owned(), window, cx);
                    s
                });
                ProfileEditorDialogView {
                    app: app_weak2,
                    origin_ws: 0,
                    origin_epoch: app.read(cx).workspace_epoch,
                    display_in,
                    title_in,
                    phone_in,
                    pronouns_in,
                    tz_in,
                    initial_display: "Self".to_owned(),
                    initial_title: String::new(),
                    initial_phone: String::new(),
                    initial_pronouns: String::new(),
                    initial_pronouns_trimmed: String::new(),
                    initial_tz: "Japan".to_owned(),
                    initial_tz_trimmed: "Japan".to_owned(),
                    loaded_fields: Vec::new(),
                    loaded_locks: Vec::new(),
                    locked_map: HashMap::new(),
                    show_pronouns: true,
                    tz_error: None,
                    _subs: Vec::new(),
                }
            });
            *view2_in.borrow_mut() = Some(view.clone());
            window.open_dialog(cx, move |dialog, _, _| dialog.child(view.clone()));
            let _ = window.draw(cx);
        });
        let view2 = view2_slot
            .borrow_mut()
            .take()
            .expect("ProfileEditorDialogView 2");
        vcx.update(|window, cx| {
            view2.update(cx, |v, cx| v.save(window, cx));
            assert!(
                !window.has_active_dialog(cx),
                "untouched Slack timezone outside allowlist must not block unrelated profile saves"
            );
        });
        let unchanged_tz_cmds = core.drain_commands();
        assert!(
            unchanged_tz_cmds.iter().any(|c| matches!(
                c,
                Command::Workspace(WorkspaceCommand::UpdateProfile { update })
                    if update.display_name.as_deref() == Some("Renamed Self")
                        && update.tz.is_none()
            )),
            "unrelated edit with untouched tz must emit UpdateProfile without tz, got {unchanged_tz_cmds:?}"
        );
    }
}
