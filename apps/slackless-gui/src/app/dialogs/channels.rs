//! Channel creation, member invitations, channel details, and cleanup dialogs.

use super::super::*;

/// Validate an external Slack Connect recipient email address: non-empty local part,
/// single `@`, non-empty domain containing `.` (with non-empty labels), and no whitespace.
fn is_valid_share_email(raw: &str) -> bool {
    let email = raw.trim();
    if email.is_empty() || email.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return false;
    }
    if !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') {
        return false;
    }
    domain.split('.').all(|label| !label.is_empty())
}

/// Stateful body for the "Create a channel" dialog so typing in the name input
/// immediately re-renders the normalized `#slug` preview without clicking elsewhere.
struct CreateChannelDialogView {
    app: gpui::WeakEntity<App>,
    name_state: Entity<InputState>,
    purpose_state: Entity<TextareaState>,
    is_private: bool,
    is_sample: bool,
    _sub: Subscription,
}

impl CreateChannelDialogView {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let slug =
            channel_details::normalize_channel_slug(self.name_state.read(cx).value().as_ref());
        if slug.is_empty() {
            actions::notify(
                "Enter a channel name",
                "Channel names use lowercase letters, numbers, and hyphens.",
                window,
                cx,
            );
            return;
        }
        let purpose = self.purpose_state.read(cx).value().trim().to_owned();
        let is_private = self.is_private;
        let app = self.app.clone();
        window.close_dialog(cx);
        let _ = app.update(cx, |app, cx| {
            if app.fixtures.sample {
                actions::notify(
                    "Needs a live workspace",
                    "Sign in to a Slack workspace to create new channels.",
                    window,
                    cx,
                );
                return;
            }
            app.bridge.send(ChannelCommand::CreateChannel {
                name: slug.clone(),
                is_private,
                purpose: (!purpose.is_empty()).then_some(purpose),
            });
            actions::notify("Creating channel", format!("#{slug}"), window, cx);
        });
    }
}

impl Render for CreateChannelDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = preferences::control_metrics(cx);
        let theme = cx.theme();
        let (input_border, muted, bg, fg, accent) = (
            theme.input,
            theme.muted_foreground,
            theme.background,
            theme.foreground,
            theme.sidebar_accent,
        );
        let private_now = self.is_private;
        let raw_name = self.name_state.read(cx).value().to_string();
        let slug = channel_details::normalize_channel_slug(&raw_name);
        let slug_empty = slug.is_empty();
        let is_sample = self.is_sample;
        let preview = if slug_empty {
            String::new()
        } else if private_now {
            format!("Will create private channel #{slug}")
        } else {
            format!("Will create public channel #{slug}")
        };
        let slug_dbg = slug.clone();

        v_flex()
            .gap_3()
            .p_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted)
                            .child("Name"),
                    )
                    .child(crate::ui::forms::single_line_input_box(&self.name_state, cx).bg(bg))
                    .when(!preview.is_empty(), |col| {
                        col.child(
                            div()
                                .debug_selector(move || format!("create-ch-preview-{slug_dbg}"))
                                .text_xs()
                                .text_color(muted)
                                .child(preview),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted)
                            .child("Visibility"),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .id("create-ch-public")
                                    .flex_1()
                                    .h(m.height)
                                    .items_center()
                                    .gap_2()
                                    .px_3()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(if !private_now { accent } else { input_border })
                                    .cursor_pointer()
                                    .text_sm()
                                    .text_color(fg)
                                    .child(Icon::new(IconName::Hash).size(px(14.)))
                                    .child("Public")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.is_private = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                h_flex()
                                    .id("create-ch-private")
                                    .flex_1()
                                    .h(m.height)
                                    .items_center()
                                    .gap_2()
                                    .px_3()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(if private_now { accent } else { input_border })
                                    .cursor_pointer()
                                    .text_sm()
                                    .text_color(fg)
                                    .child(Icon::new(IconName::Lock).size(px(14.)))
                                    .child("Private")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.is_private = true;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted)
                            .child("Description"),
                    )
                    .child(preferences::text_input_box(&self.purpose_state, true, cx).bg(bg)),
            )
            .when(is_sample, |col| {
                col.child(
                    div()
                        .debug_selector(|| "create-ch-sample-notice".to_owned())
                        .px_2p5()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(input_border)
                        .text_xs()
                        .text_color(muted)
                        .child(
                            "Sample workspace — sign in to a live workspace to create channels.",
                        ),
                )
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        preferences::form_button(
                            Button::new("create-ch-cancel").outline().label("Cancel"),
                            cx,
                        )
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        preferences::form_button(
                            Button::new("create-ch-submit")
                                .primary()
                                .disabled(slug_empty)
                                .label("Create"),
                            cx,
                        )
                        .debug_selector(|| "create-ch-submit".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// Stateful body for the "Add people" dialog so typing in the search filter immediately
/// re-filters candidates and row selection updates live.
struct AddPeopleDialogView {
    app: gpui::WeakEntity<App>,
    channel: ChannelId,
    is_dm: bool,
    existing: HashSet<UserId>,
    candidates: Vec<(UserId, String, String)>,
    filter_state: Entity<InputState>,
    selected: Vec<UserId>,
    _sub: Subscription,
}

impl Render for AddPeopleDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, bg, fg, hover, accent) = (
            theme.muted_foreground,
            theme.background,
            theme.foreground,
            theme.accent,
            theme.sidebar_accent,
        );
        let needle = self.filter_state.read(cx).value().trim().to_lowercase();
        let rows: Vec<_> = self
            .candidates
            .iter()
            .filter(|(_, _, key)| needle.is_empty() || key.contains(&needle))
            .take(25)
            .enumerate()
            .map(|(ix, (uid, name, _))| {
                let on = self.selected.contains(uid);
                let uid_click = uid.clone();
                h_flex()
                    .id(("add-people-row", ix))
                    .debug_selector(move || format!("add-people-row-{ix}"))
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(on, |r| r.bg(accent.opacity(0.18)))
                    .hover(|r| r.bg(hover))
                    .child(div().text_sm().text_color(fg).child(name.clone()))
                    .when(on, |r| {
                        r.child(Icon::new(IconName::Check).size(px(14.)).text_color(accent))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(pos) = this.selected.iter().position(|id| id == &uid_click) {
                            this.selected.remove(pos);
                        } else {
                            this.selected.push(uid_click.clone());
                        }
                        cx.notify();
                    }))
            })
            .collect();
        let count = self.selected.len();
        let is_dm = self.is_dm;

        v_flex()
            .gap_3()
            .p_4()
            .child(crate::ui::forms::single_line_search_box(&self.filter_state, cx).bg(bg))
            .child(
                v_flex()
                    .id("add-people-list")
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .gap_0p5()
                    .when(rows.is_empty(), |col| {
                        col.child(
                            div()
                                .debug_selector(|| "add-people-empty".to_owned())
                                .py_4()
                                .text_center()
                                .text_xs()
                                .text_color(muted)
                                .child("No matching people to add."),
                        )
                    })
                    .children(rows),
            )
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().text_color(muted).child(if count == 0 {
                        "Select one or more people".to_owned()
                    } else {
                        format!("{count} selected")
                    }))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                preferences::form_button(
                                    Button::new("add-people-cancel").outline().label("Cancel"),
                                    cx,
                                )
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                preferences::form_button(
                                    Button::new("add-people-confirm")
                                        .debug_selector(|| "add-people-confirm".to_owned())
                                        .primary()
                                        .disabled(count == 0)
                                        .label(if is_dm { "Open group DM" } else { "Add" }),
                                    cx,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        let chosen = this.selected.clone();
                                        if chosen.is_empty() {
                                            return;
                                        }
                                        let is_dm = this.is_dm;
                                        let existing = this.existing.clone();
                                        let ch = this.channel.clone();
                                        let app = this.app.clone();
                                        window.close_dialog(cx);
                                        let _ = app.update(cx, |app, cx| {
                                            if is_dm {
                                                let mut users: Vec<UserId> = existing
                                                    .iter()
                                                    .filter(|id| **id != app.fixtures.self_user)
                                                    .cloned()
                                                    .collect();
                                                for u in chosen {
                                                    if !users.contains(&u) {
                                                        users.push(u);
                                                    }
                                                }
                                                app.bridge.send(ChannelCommand::OpenDm { users });
                                            } else {
                                                let n = chosen.len();
                                                app.bridge.send(ChannelCommand::InviteToChannel {
                                                    channel: ch,
                                                    users: chosen,
                                                });
                                                actions::notify(
                                                    "Added people",
                                                    format!(
                                                        "Invited {n} {} to channel",
                                                        if n == 1 { "person" } else { "people" }
                                                    ),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        });
                                    },
                                )),
                            ),
                    ),
            )
    }
}

impl App {
    /// Open Slack's "Create a channel" dialog (`conversations.create` + optional purpose).
    pub(in crate::app) fn open_create_channel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let is_sample = self.fixtures.sample;
        let view = cx.new(|cx| {
            let name_state =
                cx.new(|cx| InputState::new(window, cx).placeholder("e.g. plan-budget"));
            let purpose_state = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder("What is this channel about? (optional)")
                    .auto_grow(1, 3)
            });
            let _sub = cx.subscribe_in(
                &name_state,
                window,
                |this: &mut CreateChannelDialogView, _, event: &InputEvent, window, cx| match event
                {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    _ => {}
                },
            );
            CreateChannelDialogView {
                app: this,
                name_state,
                purpose_state,
                is_private: false,
                is_sample,
                _sub,
            }
        });
        let initial_focus = view.read(cx).name_state.read(cx).focus_handle(cx);
        crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, _| {
            dialog
                .title("Create a channel")
                .w(px(460.))
                .child(view.clone())
        });
    }

    /// Open a colleague multi-picker dialog to invite people into a channel (`conversations.invite`)
    /// or add people to a DM / start a group DM (`conversations.open`).
    pub(in crate::app) fn open_add_people(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let fixtures = self.fixtures.clone();
        let conv = fixtures.conversation(&channel).cloned();
        let is_dm = conv.as_ref().is_some_and(|c| c.is_im || c.is_mpim);
        let mut existing: HashSet<UserId> = HashSet::new();
        if let Some(c) = &conv {
            if is_dm || c.is_member {
                existing.insert(fixtures.self_user.clone());
            }
            if is_dm && let Some(u) = &c.user {
                existing.insert(u.clone());
            }
            existing.extend(c.members.iter().cloned());
        }
        if let Some((open_ch, members)) = &self.open_members
            && *open_ch == channel
        {
            existing.extend(members.iter().cloned());
        }
        let candidates: Vec<(UserId, String, String)> = fixtures
            .people()
            .filter(|u| !u.deleted && !u.is_bot && u.id.as_str() != "USLACKBOT")
            .filter(|u| !existing.contains(&u.id))
            .map(|u| {
                let name = fixtures.name_of(u).to_owned();
                let key = format!("{} {}", name.to_lowercase(), u.name.to_lowercase());
                (u.id.clone(), name, key)
            })
            .collect();
        let title = if is_dm {
            "Add people to this DM".to_owned()
        } else {
            format!("Add people to {}", self.label(&channel))
        };
        let view = cx.new(|cx| {
            let filter_state =
                cx.new(|cx| InputState::new(window, cx).placeholder("Search people by name…"));
            let _sub = cx.subscribe(&filter_state, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
            AddPeopleDialogView {
                app: this,
                channel,
                is_dm,
                existing,
                candidates,
                filter_state,
                selected: Vec::new(),
                _sub,
            }
        });
        let initial_focus = view.read(cx).filter_state.read(cx).focus_handle(cx);
        crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, _| {
            dialog.title(title.clone()).w(px(440.)).child(view.clone())
        });
    }

    /// Slack's channel details dialog, opened by clicking the channel name in the header or
    /// its members chip: the About and Members tabs over the channel's record and member
    /// list. A creator missing from the snapshot resolves through the core, like any other
    /// unknown person.
    pub(in crate::app) fn open_channel_details(
        &mut self,
        channel: &ChannelId,
        tab: channel_details::DetailsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self.fixtures.conversation(channel).cloned() else {
            return;
        };
        if let Some(creator) = &conversation.creator {
            self.resolve_users(std::iter::once(creator.clone()));
        }
        // Live mode without a member list yet keeps the Members tab on its placeholder until
        // `Event::ConversationInfo` lands.
        let stored = self.member_ids(channel, &conversation).to_vec();
        let loading = stored.is_empty() && self.bridge.store().is_some();
        let following = self
            .preferences
            .read(cx)
            .settings()
            .follow_all_threads_channels
            .iter()
            .any(|id| id == channel.as_str());
        self.details.update(cx, |details, cx| {
            details.open(
                self.fixtures.clone(),
                channel.clone(),
                stored,
                loading,
                tab,
                cx,
            );
            details.set_follow_all_threads(following, cx);
        });
        let is_mpim = conversation.kind() == ConversationKind::Mpim;
        if !is_mpim {
            self.bridge.send(ChannelCommand::FetchChannelManagers {
                channel: channel.clone(),
            });
        }
        // Slack's title row is derived dynamically from `details` so optimistic renames update
        // the dialog header immediately without closing and reopening the modal.
        let details = self.details.clone();
        let focus_find_people = Rc::new(Cell::new(tab == channel_details::DetailsTab::Members));
        window.open_dialog(cx, move |dialog, window, cx| {
            // Slack puts the caret in "Find people" as the dialog opens on the Members tab; the
            // About tab has no such field.
            if focus_find_people.replace(false) {
                details.read(cx).find_people_focus(cx).focus(window, cx);
            }
            let (title_icon, title_name) = details.read(cx).dialog_title();
            let title_dbg = title_name.clone();
            let mut title = h_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1p5()
                .text_size(px(22.))
                .font_weight(FontWeight::BOLD);
            if let Some(icon) = title_icon {
                title = title.child(Icon::new(icon).flex_none());
            }
            title = title.child(
                div()
                    .debug_selector(move || format!("details-dialog-title-{title_dbg}"))
                    .min_w_0()
                    .truncate()
                    .child(title_name),
            );
            // Slack's 580pt dialog: its rules run edge to edge, so the content pads itself and
            // the title row carries the close X.
            let title_row = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .px(px(28.))
                .child(title)
                .child(
                    Button::new("details-close")
                        .ghost()
                        .icon(IconName::Close)
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                );
            dialog
                .title(title_row)
                .w(px(580.))
                .px_0()
                .pb_0()
                .close_button(false)
                .child(details.clone())
        });
    }

    /// The channel details dialog's actions.
    pub(in crate::app) fn details_event(
        &mut self,
        event: &ChannelDetailsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ChannelDetailsEvent::Leave(channel) => {
                window.close_dialog(cx);
                self.leave(channel.clone(), window, cx);
            }
            ChannelDetailsEvent::Rename { channel, name } => {
                self.bridge.send(ChannelCommand::RenameChannel {
                    channel: channel.clone(),
                    name: name.clone(),
                });
                window.refresh();
                actions::notify("Renamed channel", format!("#{name}"), window, cx);
            }
            ChannelDetailsEvent::Archive(channel) => {
                window.close_dialog(cx);
                let this = cx.weak_entity();
                let ch = channel.clone();
                let label = self.label(&ch);
                crate::ui::ConfirmDialog::new(
                    format!("Archive {label}?"),
                    "Archiving stops new messages from being posted. Message history remains searchable and the channel can be unarchived later.",
                    "Archive channel",
                )
                .danger()
                .open(window, cx, move |window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        app.bridge
                            .send(ChannelCommand::ArchiveChannel(ch.clone()));
                        actions::notify("Channel archived", app.label(&ch), window, cx);
                    });
                });
            }
            ChannelDetailsEvent::Unarchive(channel) => {
                window.close_dialog(cx);
                self.bridge
                    .send(ChannelCommand::UnarchiveChannel(channel.clone()));
                actions::notify("Channel unarchived", self.label(channel), window, cx);
            }
            ChannelDetailsEvent::ToggleFollowThreads(channel) => {
                let id = channel.as_str().to_owned();
                let mut enabled = false;
                self.preferences.update(cx, |prefs, cx| {
                    let mut next = prefs.settings().clone();
                    if let Some(pos) = next
                        .follow_all_threads_channels
                        .iter()
                        .position(|c| c == &id)
                    {
                        next.follow_all_threads_channels.remove(pos);
                        enabled = false;
                    } else {
                        next.follow_all_threads_channels.push(id.clone());
                        enabled = true;
                    }
                    prefs.load_settings(next, window, cx);
                });
                self.apply_preferences(window, cx);
                actions::notify(
                    if enabled {
                        "Following all new threads"
                    } else {
                        "Stopped following all threads"
                    },
                    self.label(channel),
                    window,
                    cx,
                );
            }
            ChannelDetailsEvent::Delete(channel) => {
                window.close_dialog(cx);
                let this = cx.weak_entity();
                let ch = channel.clone();
                let label = self.label(&ch);
                crate::ui::ConfirmDialog::new(
                    format!("Delete {label}?"),
                    "Deleting permanently removes this channel and its message history for everyone in the workspace. Requires workspace admin permissions.",
                    "Delete permanently",
                )
                .danger()
                .open(window, cx, move |window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if !app.fixtures.sample {
                            app.bridge.send(ChannelCommand::DeleteChannel(ch.clone()));
                        }
                        actions::notify("Delete requested", app.label(&ch), window, cx);
                    });
                });
            }
            ChannelDetailsEvent::ConvertToPrivate(channel) => {
                window.close_dialog(cx);
                let this = cx.weak_entity();
                let ch = channel.clone();
                let label = self.label(&ch);
                crate::ui::ConfirmDialog::new(
                    format!("Convert {label} to private?"),
                    "Members stay in the conversation, and only invited people will be able to find or view it going forward.",
                    "Convert to private",
                )
                .open(window, cx, move |window, cx| {
                    let _ = this.update(cx, |app, cx| {
                        if !app.fixtures.sample {
                            app.bridge
                                .send(ChannelCommand::ConvertChannelToPrivate(ch.clone()));
                        }
                        actions::notify("Converted to private", app.label(&ch), window, cx);
                    });
                });
            }
            ChannelDetailsEvent::AddPeople(channel) => {
                window.close_dialog(cx);
                self.open_add_people(channel.clone(), window, cx);
            }
            ChannelDetailsEvent::SetTopic { channel, topic } => {
                self.bridge.send(ChannelCommand::SetChannelTopic {
                    channel: channel.clone(),
                    topic: topic.clone(),
                });
            }
            ChannelDetailsEvent::SetPurpose { channel, purpose } => {
                self.bridge.send(ChannelCommand::SetChannelPurpose {
                    channel: channel.clone(),
                    purpose: purpose.clone(),
                });
            }
            ChannelDetailsEvent::StartHuddle(channel) => {
                window.close_dialog(cx);
                self.start_huddle_in(channel.clone(), window, cx);
            }
            ChannelDetailsEvent::SetNotifyLevel { channel, level } => {
                self.bridge.send(ChannelCommand::SetNotifyLevel {
                    channel: channel.clone(),
                    level: *level,
                });
            }
            ChannelDetailsEvent::OpenProfile(user) => {
                window.close_dialog(cx);
                self.open_profile(user.clone(), cx);
            }
            ChannelDetailsEvent::Export { channel, markdown } => {
                window.close_dialog(cx);
                self.export_channel_transcript(channel.clone(), *markdown, window, cx);
            }
            ChannelDetailsEvent::Backfill(channel) => {
                window.close_dialog(cx);
                self.start_channel_backfill(channel.clone(), window, cx);
            }
            ChannelDetailsEvent::ShareExternally(channel) => {
                window.close_dialog(cx);
                self.open_share_channel_external_dialog(channel.clone(), window, cx);
            }
        }
    }

    /// Open a Slack Connect external-channel invitation dialog (`conversations.inviteShared`).
    pub(in crate::app) fn open_share_channel_external_dialog(
        &mut self,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = self
            .fixtures
            .conversation(&channel)
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| channel.to_string());
        let email_in = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("External collaborator email (e.g. partner@company.com)")
        });
        let limited = Rc::new(Cell::new(true));
        let initial_focus = email_in.read(cx).focus_handle(cx);
        let app_weak = cx.weak_entity();
        crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, cx| {
            let theme = cx.theme();
            let (muted, bg, border) = (theme.muted_foreground, theme.background, theme.border);
            let is_limited = limited.get();
            let limited_toggle = Rc::clone(&limited);
            let limited_submit = Rc::clone(&limited);
            let email_submit = email_in.clone();
            let ch_submit = channel.clone();
            let app_submit = app_weak.clone();
            dialog
                .title(format!("Share {label} externally"))
                .w(px(440.))
                .child(
                    v_flex()
                        .gap_3()
                        .p_4()
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Send a Slack Connect channel invitation to an external organization."),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(muted)
                                        .child("Recipient email"),
                                )
                                .child(crate::ui::forms::single_line_input_box(&email_in, cx).bg(bg)),
                        )
                        .child(
                            h_flex()
                                .id("connect-invite-limited")
                                .debug_selector(|| "connect-invite-limited".to_owned())
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .cursor_pointer()
                                .child(
                                    div()
                                        .text_xs()
                                        .child("Limit external permissions (posting only; cannot invite others)"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(muted)
                                        .child(if is_limited { "Limited" } else { "Full" }),
                                )
                                .on_click(move |_, window, _| {
                                    limited_toggle.set(!limited_toggle.get());
                                    window.refresh();
                                }),
                        )
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    preferences::form_button(
                                        Button::new("connect-invite-cancel")
                                            .outline()
                                            .label("Cancel"),
                                        cx,
                                    )
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    preferences::form_button(
                                        Button::new("connect-invite-send")
                                            .debug_selector(|| "connect-invite-send".to_owned())
                                            .primary()
                                            .label("Send invitation"),
                                        cx,
                                    )
                                    .on_click(move |_, window, cx| {
                                        let email = email_submit.read(cx).value().trim().to_owned();
                                        if !is_valid_share_email(&email) {
                                            notify(
                                                "Invalid email",
                                                "Enter a valid email address to send a Slack Connect invitation.",
                                                window,
                                                cx,
                                            );
                                            return;
                                        }
                                        let external_limited = limited_submit.get();
                                        let ch = ch_submit.clone();
                                        window.close_dialog(cx);
                                        let _ = app_submit.update(cx, |app, cx| {
                                            if app.fixtures.sample {
                                                notify(
                                                    "Slack Connect invitation sent",
                                                    format!("Invited {email} (demo mode)."),
                                                    window,
                                                    cx,
                                                );
                                            } else {
                                                app.bridge.send(ChannelCommand::InviteSharedChannel {
                                                    channel: ch,
                                                    email,
                                                    external_limited,
                                                });
                                            }
                                        });
                                    }),
                                ),
                        ),
                )
        });
    }

    /// Open a dialog to accept an incoming Slack Connect channel invitation
    /// (`conversations.acceptSharedInvite`).
    pub(in crate::app) fn open_accept_connect_invite_dialog(
        &mut self,
        invite_id: String,
        suggested_name: String,
        default_private: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name_in = cx.new(|cx| {
            let mut st = InputState::new(window, cx).placeholder("channel-name");
            st.set_value(suggested_name, window, cx);
            st
        });
        let private = Rc::new(Cell::new(default_private));
        let initial_focus = name_in.read(cx).focus_handle(cx);
        let app_weak = cx.weak_entity();
        crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, cx| {
            let theme = cx.theme();
            let (muted, bg, border) = (theme.muted_foreground, theme.background, theme.border);
            let is_priv = private.get();
            let priv_toggle = Rc::clone(&private);
            let priv_submit = Rc::clone(&private);
            let name_submit = name_in.clone();
            let id_submit = invite_id.clone();
            let app_submit = app_weak.clone();
            dialog
                .title("Accept Slack Connect invitation")
                .w(px(420.))
                .child(
                    v_flex()
                        .gap_3()
                        .p_4()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(muted)
                                        .child("Channel name in your workspace"),
                                )
                                .child(crate::ui::forms::single_line_input_box(&name_in, cx).bg(bg)),
                        )
                        .child(
                            h_flex()
                                .id("connect-accept-private")
                                .items_center()
                                .justify_between()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .cursor_pointer()
                                .child(
                                    div()
                                        .text_xs()
                                        .child("Make channel private in your workspace"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(muted)
                                        .child(if is_priv { "Private" } else { "Public" }),
                                )
                                .on_click(move |_, window, _| {
                                    priv_toggle.set(!priv_toggle.get());
                                    window.refresh();
                                }),
                        )
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    preferences::form_button(
                                        Button::new("connect-accept-cancel")
                                            .outline()
                                            .label("Cancel"),
                                        cx,
                                    )
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                                )
                                .child(
                                    preferences::form_button(
                                        Button::new("connect-accept-go")
                                            .primary()
                                            .label("Accept invitation"),
                                        cx,
                                    )
                                    .debug_selector(|| "connect-accept-go".to_owned())
                                    .on_click(
                                        move |_, window, cx| {
                                            let channel_name = name_submit
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .trim_start_matches('#')
                                                .to_owned();
                                            if channel_name.is_empty() {
                                                notify(
                                                    "Channel name required",
                                                    "Enter a channel name to accept this Slack Connect invitation.",
                                                    window,
                                                    cx,
                                                );
                                                return;
                                            }
                                            let is_private = priv_submit.get();
                                            let invite_id = id_submit.clone();
                                            window.close_dialog(cx);
                                            let _ = app_submit.update(cx, |app, cx| {
                                                if app.fixtures.sample {
                                                    notify(
                                                        "Invitation accepted",
                                                        format!(
                                                            "Joined #{channel_name} (demo mode)."
                                                        ),
                                                        window,
                                                        cx,
                                                    );
                                                } else {
                                                    app.bridge.send(
                                                        ChannelCommand::AcceptSharedInvite {
                                                            invite_id,
                                                            channel_name,
                                                            is_private,
                                                        },
                                                    );
                                                }
                                            });
                                        },
                                    ),
                                ),
                        ),
                )
        });
    }

    /// "Clean up inactive channels" bulk-leave assistant (`F-CORE-023`, `F-SHELL-070`): lists
    /// joined non-general channels ordered by inactivity so users can leave stale channels at once.
    pub(in crate::app) fn open_inactive_channels_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = crate::messages::now_secs();
        let mut rows: Vec<(ChannelId, String, bool, Option<i64>)> = self
            .fixtures
            .channels
            .iter()
            .filter(|c| !c.is_general && !c.is_archived && !c.is_im && !c.is_mpim && c.is_member)
            .map(|c| {
                let latest_ts = self
                    .fixtures
                    .latest
                    .get(&c.id)
                    .and_then(|m| m.ts.secs())
                    .or_else(|| {
                        c.updated
                            .map(|u| if u > 10_000_000_000 { u / 1000 } else { u })
                    });
                let age_days = latest_ts.map(|ts| ((now - ts).max(0)) / 86_400);
                let name = c
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        self.fixtures
                            .conversation_label(c)
                            .trim_start_matches('#')
                            .trim()
                            .to_owned()
                    });
                (c.id.clone(), name, c.is_private, age_days)
            })
            .collect();
        // Sort oldest / most inactive first (channels with no recent history at the top).
        rows.sort_by(|a, b| match (a.3, b.3) {
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (Some(da), Some(db)) => db.cmp(&da),
            (None, None) => a.1.cmp(&b.1),
        });
        // Pre-select channels quiet for 30+ days so cleanup takes one click.
        let initial: HashSet<ChannelId> = rows
            .iter()
            .filter(|(_, _, _, days)| days.is_none_or(|d| d >= 30))
            .take(10)
            .map(|(id, _, _, _)| id.clone())
            .collect();
        let selected = cx.new(|_| initial);
        let this = cx.weak_entity();
        let rows = Arc::new(rows);
        window.open_dialog(cx, move |dialog, _, cx| {
            let (border, muted, hover, link) = (
                cx.theme().border,
                cx.theme().muted_foreground,
                cx.theme().accent,
                cx.theme().link,
            );
            let sel_count = selected.read(cx).len();
            let sel_for_leave = selected.clone();
            let this_leave = this.clone();
            let mut list = v_flex()
                .id("cleanup-channels-list")
                .max_h(px(340.))
                .overflow_y_scroll()
                .gap_1();
            if rows.is_empty() {
                list = list.child(
                    div()
                        .py_6()
                        .text_sm()
                        .text_color(muted)
                        .child("You have no joined channels eligible for cleanup."),
                );
            } else {
                for (ix, (ch_id, label, is_private, age_days)) in rows.iter().take(80).enumerate() {
                    let checked = selected.read(cx).contains(ch_id);
                    let sel_row = selected.clone();
                    let ch_toggle = ch_id.clone();
                    let age_text = match age_days {
                        None => "No recent activity".to_owned(),
                        Some(0) => "Active today".to_owned(),
                        Some(1) => "Quiet 1 day".to_owned(),
                        Some(d) => format!("Quiet {d} days"),
                    };
                    let icon = if *is_private {
                        IconName::Lock
                    } else {
                        IconName::Hash
                    };
                    list = list.child(
                        h_flex()
                            .id(("cleanup-ch-row", ix))
                            .debug_selector(move || format!("cleanup-ch-row-{ix}"))
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(if checked { link.opacity(0.5) } else { border })
                            .cursor_pointer()
                            .hover(move |el| el.bg(hover))
                            .on_click(move |_, window, cx| {
                                sel_row.update(cx, |set, cx| {
                                    if !set.remove(&ch_toggle) {
                                        set.insert(ch_toggle.clone());
                                    }
                                    cx.notify();
                                });
                                window.refresh();
                            })
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .min_w_0()
                                    .child(
                                        Icon::new(if checked {
                                            IconName::Check
                                        } else {
                                            IconName::Circle
                                        })
                                        .size(px(14.))
                                        .text_color(if checked { link } else { muted }),
                                    )
                                    .child(Icon::new(icon).size(px(13.)).text_color(muted))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .truncate()
                                            .child(label.clone()),
                                    ),
                            )
                            .child(div().text_xs().text_color(muted).child(age_text)),
                    );
                }
            }
            dialog
                .title("Clean up inactive channels")
                .w(px(500.))
                .child(
                    v_flex()
                        .gap_3()
                        .p_4()
                        .child(div().text_xs().text_color(muted).child(
                            "Select quiet channels to leave in bulk. Channels with 30+ days of inactivity are pre-selected.",
                        ))
                        .child(list)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("{sel_count} selected")),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            preferences::form_button(
                                                Button::new("cleanup-cancel")
                                                    .outline()
                                                    .label("Cancel"),
                                                cx,
                                            )
                                            .on_click(|_, window, cx| window.close_dialog(cx)),
                                        )
                                        .child(
                                            preferences::form_button(
                                                Button::new("cleanup-leave")
                                                    .debug_selector(|| "cleanup-leave".to_owned())
                                                    .danger()
                                                    .disabled(sel_count == 0)
                                                    .label(format!("Leave selected ({sel_count})")),
                                                cx,
                                            )
                                            .on_click(move |_, window, cx| {
                                                    let targets: Vec<ChannelId> = sel_for_leave
                                                        .read(cx)
                                                        .iter()
                                                        .cloned()
                                                        .collect();
                                                    window.close_dialog(cx);
                                                    let _ = this_leave.update(cx, |app, cx| {
                                                        let count = targets.len();
                                                        for ch in targets {
                                                            app.leave(ch, window, cx);
                                                        }
                                                        if count > 0 {
                                                            actions::notify(
                                                                "Left inactive channels",
                                                                format!(
                                                                    "Left {count} channel{}",
                                                                    if count == 1 { "" } else { "s" }
                                                                ),
                                                                window,
                                                                cx,
                                                            );
                                                        }
                                                    });
                                                }),
                                        ),
                                ),
                        ),
                )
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
    use slackless_core::types::{TeamId, User};

    use super::*;

    fn mount_app(
        fixtures: Fixtures,
        bridge: CoreBridge,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<App>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            theme::init(cx);
        });
        let slot: Rc<RefCell<Option<Entity<App>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let app = App::new(Arc::new(fixtures), bridge, window, cx);
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        (app, vcx)
    }

    #[::gpui::test]
    fn create_channel_slug_preview_and_add_people_filter_rerender_while_typing(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fx = fixtures::load();
        let target_ch = fx.channels[0].id.clone();
        let self_user = fx.self_user.clone();
        fx.users_mut().clear();
        fx.users_mut().extend([
            User {
                id: self_user,
                name: "me".into(),
                real_name: Some("Self User".into()),
                ..Default::default()
            },
            User {
                id: UserId::from("U_ZARA_UNIQ"),
                name: "zara.quinn".into(),
                real_name: Some("Zara Quinn".into()),
                ..Default::default()
            },
            User {
                id: UserId::from("U_MILO_UNIQ"),
                name: "milo.hart".into(),
                real_name: Some("Milo Hart".into()),
                ..Default::default()
            },
        ]);
        let (app, vcx) = mount_app(fx, CoreBridge::offline(), cx);

        // 1. Create channel dialog: typing updates the `#slug` preview without clicking anything.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_create_channel(window, cx));
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("create-ch-preview-plan-budget").is_none(),
            "slug preview must be absent before typing"
        );
        vcx.simulate_input("Plan Budget");
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("create-ch-preview-plan-budget").is_some(),
            "typing in Create Channel must immediately re-render the normalized #plan-budget preview"
        );
        vcx.update(|window, cx| window.close_dialog(cx));

        // 2. Add people dialog: typing immediately filters candidate rows without clicking anything.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_add_people(target_ch.clone(), window, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("add-people-row-0").is_some()
                && vcx.debug_bounds("add-people-row-1").is_some(),
            "both candidates must initially render in Add People"
        );
        vcx.simulate_input("zara");
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("add-people-row-0").is_some(),
            "matching candidate must stay visible after typing filter"
        );
        assert!(
            vcx.debug_bounds("add-people-row-1").is_none(),
            "non-matching candidate must disappear immediately after typing filter"
        );
        vcx.simulate_input("_nomatch");
        vcx.run_until_parked();
        assert!(
            vcx.debug_bounds("add-people-row-0").is_none()
                && vcx.debug_bounds("add-people-empty").is_some(),
            "unmatched filter must immediately show the empty state"
        );
    }

    #[::gpui::test]
    fn channel_details_start_huddle_closes_dialog_and_targets_dialog_channel(
        cx: &mut gpui::TestAppContext,
    ) {
        let team_id = TeamId::from("T0HUD");
        let c1 = ChannelId::from("C0ONE");
        let c2 = ChannelId::from("C0TWO");
        let (bridge, core) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Huddle Co".into(),
                        domain: "huddleco".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            for (id, name) in [(&c1, "general"), (&c2, "ops")] {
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
            let session = Session {
                team_id: team_id.clone(),
                user_id: UserId::from("U0ME"),
                workspace_url: "https://huddleco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
        });
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (app, vcx) = mount_app(fx, bridge, cx);
        let _ = core.drain_commands();

        // Active channel is C1; open Channel Details for C2 and click Huddle.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.select(c1.clone(), cx);
                assert_eq!(app.channel, c1);
                app.open_channel_details(&c2, channel_details::DetailsTab::About, window, cx);
            });
            let _ = window.draw(cx);
            assert!(
                window.has_active_dialog(cx),
                "Channel Details dialog must be open"
            );
        });
        let _ = core.drain_commands();

        let huddle_pt = vcx
            .debug_bounds("details-huddle")
            .expect("details-huddle button")
            .center();
        vcx.simulate_click(huddle_pt, gpui::Modifiers::default());
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "clicking Huddle in Channel Details must close the dialog"
            );
            assert_eq!(
                app.read(cx)
                    .huddle_session
                    .as_ref()
                    .map(|s| s.channel.clone()),
                Some(c2.clone()),
                "huddle session must target C2 rather than active channel C1"
            );
        });
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Huddle(HuddleCommand::Join { channel, .. }) if channel == &c2
            )),
            "StartHuddle from C2's details must emit HuddleCommand::Join for C2, got: {cmds:?}"
        );
        assert!(
            !cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Huddle(HuddleCommand::Join { channel, .. }) if channel == &c1
            )),
            "StartHuddle must NOT target active channel C1, got: {cmds:?}"
        );
    }

    #[test]
    fn share_channel_email_validation_rejects_malformed_addresses() {
        for bad in [
            "",
            "   ",
            "@",
            "a@",
            "@b.com",
            "a b@c.com",
            "a\tb@c.com",
            "a@b@c.com",
            "a@localhost",
            "a@.com",
            "a@b.",
            "a@b..com",
        ] {
            assert!(
                !is_valid_share_email(bad),
                "expected malformed email {bad:?} to be rejected"
            );
        }
        for good in [
            "partner@company.com",
            "first.last+tag@sub.company.co.uk",
            "  ops@example.io ",
        ] {
            assert!(
                is_valid_share_email(good),
                "expected valid email {good:?} to be accepted"
            );
        }
    }

    #[::gpui::test]
    fn create_channel_enter_submit_disabled_empty_add_people_disabled_and_details_live_title(
        cx: &mut gpui::TestAppContext,
    ) {
        let team_id = TeamId::from("T0DLG");
        let c1 = ChannelId::from("C0GEN");
        let u_peer = UserId::from("U0PEER");
        let (bridge, core) = cx.update(|cx| {
            let mut store = Store::open_in_memory().expect("in-memory store");
            store
                .upsert_team(
                    &team_id,
                    &Team {
                        id: team_id.clone(),
                        name: "Dialog Co".into(),
                        domain: "dialogco".into(),
                        ..Default::default()
                    },
                )
                .expect("upsert team");
            store
                .upsert_conversation(
                    &team_id,
                    &Conversation {
                        id: c1.clone(),
                        name: Some("ops".into()),
                        is_channel: true,
                        is_member: true,
                        ..Default::default()
                    },
                )
                .expect("upsert channel");
            store
                .upsert_users(
                    &team_id,
                    &[
                        User {
                            id: UserId::from("U0ME"),
                            name: "me".into(),
                            real_name: Some("Self".into()),
                            ..Default::default()
                        },
                        User {
                            id: u_peer.clone(),
                            name: "peer".into(),
                            real_name: Some("Peer User".into()),
                            ..Default::default()
                        },
                    ],
                )
                .expect("upsert users");
            let session = Session {
                team_id: team_id.clone(),
                user_id: UserId::from("U0ME"),
                workspace_url: "https://dialogco.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: "xoxd-test".into(),
            };
            CoreBridge::test_harness(session, Arc::new(Mutex::new(store)), cx)
        });
        let fx = bridge.snapshot(&HashMap::new()).expect("snapshot");
        let (app, vcx) = mount_app(fx, bridge, cx);
        let _ = core.drain_commands();

        // 1. Create Channel: disabled submit with empty slug, Enter submits once slug is non-empty.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_create_channel(window, cx));
            let _ = window.draw(cx);
        });
        let create_pt = vcx
            .debug_bounds("create-ch-submit")
            .expect("create-ch-submit button")
            .center();
        vcx.simulate_click(create_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                window.has_active_dialog(cx),
                "disabled Create button must not close dialog when slug is empty"
            );
        });
        assert!(core.drain_commands().is_empty());

        vcx.simulate_input("Release Ops");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                !window.has_active_dialog(cx),
                "PressEnter in Create Channel name input must submit and close dialog"
            );
        });
        let cmds = core.drain_commands();
        assert!(
            cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Channel(ChannelCommand::CreateChannel { name, .. }) if name == "release-ops"
            )),
            "PressEnter must emit ChannelCommand::CreateChannel('release-ops'), got {cmds:?}"
        );

        // 2. Add People: confirm button disabled when 0 selected; clicking does nothing until a row is picked.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| app.open_add_people(c1.clone(), window, cx));
            let _ = window.draw(cx);
        });
        let confirm_pt = vcx
            .debug_bounds("add-people-confirm")
            .expect("add-people-confirm button")
            .center();
        vcx.simulate_click(confirm_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                window.has_active_dialog(cx),
                "disabled Add button must keep dialog open when 0 people are selected"
            );
        });
        assert!(core.drain_commands().is_empty());
        let row_pt = vcx
            .debug_bounds("add-people-row-0")
            .expect("add-people-row-0")
            .center();
        vcx.simulate_click(row_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        let confirm_pt = vcx
            .debug_bounds("add-people-confirm")
            .expect("add-people-confirm button")
            .center();
        vcx.simulate_click(confirm_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        let invite_cmds = core.drain_commands();
        assert!(
            invite_cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Channel(ChannelCommand::InviteToChannel { channel, users })
                    if channel == &c1 && users.as_slice() == std::slice::from_ref(&u_peer)
            )),
            "clicking Add after selecting a person must emit InviteToChannel, got {invite_cmds:?}"
        );

        // 3. Channel Details: renaming updates dialog header title dynamically while open.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_channel_details(&c1, channel_details::DetailsTab::About, window, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("details-dialog-title-# ops").is_some(),
            "Channel Details header must initially render # ops"
        );
        let edit_pt = vcx
            .debug_bounds("details-edit-Name")
            .expect("details-edit-Name")
            .center();
        vcx.simulate_click(edit_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_input("2");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        let new_title = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(window.has_active_dialog(cx));
            app.read(cx).details.read(cx).dialog_title().1
        });
        assert_ne!(
            new_title.as_ref(),
            "# ops",
            "PressEnter after typing into focused Name draft must rename channel"
        );
        assert!(
            new_title.contains('2'),
            "renamed title must include typed character, got {new_title:?}"
        );
        let title_sel: &'static str =
            Box::leak(format!("details-dialog-title-{new_title}").into_boxed_str());
        assert!(
            vcx.debug_bounds(title_sel).is_some(),
            "renaming channel in Channel Details must immediately update the dialog header title"
        );
        vcx.update(|window, cx| window.close_dialog(cx));

        // 4. External Share: rejects malformed emails without closing dialog, accepts valid email.
        let _ = core.drain_commands();
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.open_share_channel_external_dialog(c1.clone(), window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_input("a b@c.com");
        vcx.run_until_parked();
        let send_pt = vcx
            .debug_bounds("connect-invite-send")
            .expect("connect-invite-send")
            .center();
        vcx.simulate_click(send_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            assert!(
                window.has_active_dialog(cx),
                "malformed external-share email must keep dialog open"
            );
        });
        assert!(
            core.drain_commands().is_empty(),
            "malformed email must not emit InviteSharedChannel"
        );
    }
}
