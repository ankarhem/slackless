//! User-group management dialogs (`Members`, `Edit`, `Disable` / `Enable`) wired to
//! `WorkspaceCommand::{LoadUsergroupUsers, UpdateUsergroupUsers, UpdateUsergroup,
//! DisableUsergroup, EnableUsergroup}` and `Event::UsergroupUsersLoaded`.

use gpui_kit::gpui::Global;
use slackless_core::types::{UserId, Usergroup, UsergroupId};

use super::super::*;
use crate::avatars::user_chip;
use crate::directory::{
    UsergroupAction, cached_usergroup_members, record_usergroup_disabled, record_usergroup_edit,
    record_usergroup_enabled, record_usergroup_members, set_usergroup_action_handler,
};
use crate::directory_rows::usergroup_embedded_users;

/// Tracks the currently open User Group Members modal (if any) so `Event::UsergroupUsersLoaded`
/// refreshes it live without requiring a full dialog reopen.
#[derive(Default)]
struct ActiveUsergroupMembersModal(Option<gpui::WeakEntity<UsergroupMembersModal>>);

impl Global for ActiveUsergroupMembersModal {}

struct UsergroupMembersModal {
    app: gpui::WeakEntity<App>,
    fixtures: Arc<Fixtures>,
    group: Usergroup,
    members: Vec<UserId>,
    loading: bool,
    dirty: bool,
    filter: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl UsergroupMembersModal {
    fn new(
        app: gpui::WeakEntity<App>,
        fixtures: Arc<Fixtures>,
        group: Usergroup,
        initial_members: Vec<UserId>,
        loading: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search workspace members to add or remove…")
        });
        // Focused once the dialog is up, so the dialog hands focus back on close.
        let focus = filter.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        let subscriptions = vec![cx.subscribe(
            &filter,
            |_: &mut UsergroupMembersModal, _, _: &gpui_kit::component::input::InputEvent, cx| {
                cx.notify();
            },
        )];
        Self {
            app,
            fixtures,
            group,
            members: dedup_user_ids(initial_members),
            loading,
            dirty: false,
            filter,
            _subscriptions: subscriptions,
        }
    }

    fn apply_loaded_users(&mut self, users: Vec<UserId>, cx: &mut Context<Self>) {
        self.loading = false;
        if !self.dirty {
            self.members = dedup_user_ids(users);
        }
        cx.notify();
    }

    fn toggle_member(&mut self, uid: &UserId, cx: &mut Context<Self>) {
        toggle_member_id(&mut self.members, uid);
        self.dirty = true;
        cx.notify();
    }

    fn remove_member(&mut self, uid: &UserId, cx: &mut Context<Self>) {
        if let Some(pos) = self.members.iter().position(|id| id == uid) {
            self.members.remove(pos);
            self.dirty = true;
            cx.notify();
        }
    }
}

fn dedup_user_ids(ids: Vec<UserId>) -> Vec<UserId> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn toggle_member_id(list: &mut Vec<UserId>, uid: &UserId) -> bool {
    if let Some(pos) = list.iter().position(|id| id == uid) {
        list.remove(pos);
        false
    } else {
        list.push(uid.clone());
        true
    }
}

fn filtered_workspace_candidates(
    fixtures: &Fixtures,
    needle: &str,
) -> Vec<(UserId, String, String)> {
    let needle = needle.trim().to_lowercase();
    let mut candidates: Vec<(UserId, String, String)> = fixtures
        .people()
        .filter(|u| !u.deleted && !u.is_bot && u.id.as_str() != "USLACKBOT")
        .filter_map(|u| {
            let name = fixtures.name_of(u).to_owned();
            let handle = u.name.clone();
            let title = u.profile.title.as_deref().unwrap_or_default();
            if !needle.is_empty()
                && !name.to_lowercase().contains(&needle)
                && !handle.to_lowercase().contains(&needle)
                && !title.to_lowercase().contains(&needle)
            {
                return None;
            }
            Some((u.id.clone(), name, handle))
        })
        .collect();
    candidates.sort_by_key(|a| a.1.to_lowercase());
    candidates
}

impl Render for UsergroupMembersModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, bg, fg, hover, accent, border, chip_bg, chip_hover) = (
            theme.muted_foreground,
            theme.background,
            theme.foreground,
            theme.accent,
            theme.sidebar_accent,
            theme.border,
            theme.secondary,
            theme.secondary_hover,
        );
        let needle = self.filter.read(cx).value().to_string();
        let candidates = filtered_workspace_candidates(&self.fixtures, &needle);
        let fixtures = self.fixtures.clone();
        let member_count = self.members.len();
        let member_word = if member_count == 1 {
            "member"
        } else {
            "members"
        };

        let member_chips: Vec<_> = self
            .members
            .iter()
            .enumerate()
            .map(|(ix, uid)| {
                let uid_rm = uid.clone();
                let label = fixtures.user_name(uid).to_owned();
                h_flex()
                    .id(("ug-modal-member-chip", ix))
                    .items_center()
                    .gap_1()
                    .pl_1p5()
                    .pr_1()
                    .py_0p5()
                    .rounded_full()
                    .bg(chip_bg)
                    .text_xs()
                    .text_color(fg)
                    .child(user_chip(&fixtures, uid, 18.))
                    .child(label)
                    .child(
                        div()
                            .id(("ug-modal-member-rm", ix))
                            .px_1()
                            .rounded_full()
                            .cursor_pointer()
                            .text_color(muted)
                            .hover(move |el| el.bg(chip_hover).text_color(fg))
                            .child("×")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_member(&uid_rm, cx);
                            })),
                    )
            })
            .collect();

        let picker_rows: Vec<_> = candidates
            .into_iter()
            .take(50)
            .enumerate()
            .map(|(ix, (uid, name, handle))| {
                let is_member = self.members.contains(&uid);
                let uid_click = uid.clone();
                h_flex()
                    .id(("ug-modal-candidate", ix))
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_2p5()
                    .py_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(is_member, |r| r.bg(accent.opacity(0.16)))
                    .hover(move |r| r.bg(hover))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .flex_1()
                            .child(user_chip(&fixtures, &uid, 22.))
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(if is_member {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(fg)
                                    .child(name),
                            )
                            .when(!handle.is_empty(), |r| {
                                r.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("@{handle}")),
                                )
                            }),
                    )
                    .child(if is_member {
                        Icon::new(IconName::Check)
                            .size(px(14.))
                            .text_color(accent)
                            .into_any_element()
                    } else {
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Add")
                            .into_any_element()
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_member(&uid_click, cx);
                    }))
            })
            .collect();

        let footer_summary = if self.loading {
            format!("{member_count} {member_word} · syncing from Slack…")
        } else if self.dirty {
            format!("{member_count} {member_word} · unsaved changes")
        } else {
            format!("{member_count} {member_word}")
        };

        v_flex()
            .gap_3()
            .p_4()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(format!("Current members ({member_count})")),
                            )
                            .when(self.loading, |row| {
                                row.child(div().text_xs().text_color(muted).child("Refreshing…"))
                            }),
                    )
                    .child(
                        div()
                            .id("ug-modal-current-members")
                            .max_h(px(108.))
                            .overflow_y_scroll()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .bg(bg)
                            .child(if member_chips.is_empty() {
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(if self.loading {
                                        "Loading members from Slack…"
                                    } else {
                                        "No members selected yet. Pick teammates below."
                                    })
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(member_chips)
                                    .into_any_element()
                            }),
                    ),
            )
            .child(crate::ui::forms::single_line_search_box(&self.filter, cx).bg(bg))
            .child(
                v_flex()
                    .id("ug-modal-picker-list")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .gap_0p5()
                    .when(picker_rows.is_empty(), |col| {
                        col.child(
                            div()
                                .py_4()
                                .text_center()
                                .text_xs()
                                .text_color(muted)
                                .child("No matching workspace members."),
                        )
                    })
                    .children(picker_rows),
            )
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .pt_1()
                    .child(div().text_xs().text_color(muted).child(footer_summary))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                preferences::form_button(
                                    Button::new("ug-members-cancel").outline().label("Cancel"),
                                    cx,
                                )
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                preferences::form_button(
                                    Button::new("ug-members-save")
                                        .primary()
                                        .label("Save members"),
                                    cx,
                                )
                                .debug_selector(|| "ug-members-save".to_owned())
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        let group_id = this.group.id.clone();
                                        let group_name = this.group.name.clone();
                                        let users = this.members.clone();
                                        let app = this.app.clone();
                                        window.close_dialog(cx);
                                        let _ = app.update(cx, |app, cx| {
                                            app.save_usergroup_members(
                                                group_id, group_name, users, window, cx,
                                            );
                                        });
                                    },
                                )),
                            ),
                    ),
            )
    }
}

/// Slack's documented maximum number of default channels per user group (`F-COLLAB-1166`).
const MAX_DEFAULT_CHANNELS: usize = 100;

fn usergroup_default_channels(group: &Usergroup) -> Vec<ChannelId> {
    group
        .extra
        .get("prefs")
        .and_then(|p| p.get("channels"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(ChannelId::from)
                .collect()
        })
        .unwrap_or_default()
}

fn filtered_channel_candidates(
    fixtures: &Fixtures,
    needle: &str,
    member_only: bool,
) -> Vec<(ChannelId, String, bool)> {
    let needle = needle.trim().to_lowercase();
    let mut out: Vec<(ChannelId, String, bool)> = fixtures
        .channels
        .iter()
        .filter(|c| !c.is_archived && !c.is_im && !c.is_mpim && (!member_only || c.is_member))
        .filter_map(|c| {
            let label = fixtures.conversation_label(c);
            if !needle.is_empty() && !label.to_lowercase().contains(&needle) {
                return None;
            }
            Some((c.id.clone(), label, c.is_private))
        })
        .collect();
    out.sort_by_key(|a| a.1.to_lowercase());
    out
}

struct UsergroupDetailsInput {
    name: String,
    handle: String,
    description: String,
    channels: Option<Vec<ChannelId>>,
}

/// Shared Create / Edit User Group modal supporting name, `@handle`, description, default
/// channels (`F-COLLAB-1163`, `1166`), and initial members on creation (`F-COLLAB-1165`).
struct UsergroupFormModal {
    app: gpui::WeakEntity<App>,
    fixtures: Arc<Fixtures>,
    editing_id: Option<UsergroupId>,
    name_in: Entity<InputState>,
    handle_in: Entity<InputState>,
    desc_in: Entity<TextareaState>,
    channel_filter: Entity<InputState>,
    initial_channels: Vec<ChannelId>,
    channels: Vec<ChannelId>,
    member_filter: Option<Entity<InputState>>,
    members: Vec<UserId>,
    _subscriptions: Vec<Subscription>,
}

impl UsergroupFormModal {
    fn new(
        app: gpui::WeakEntity<App>,
        fixtures: Arc<Fixtures>,
        editing: Option<Usergroup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name_in = cx.new(|cx| {
            let mut st =
                InputState::new(window, cx).placeholder("Group name (e.g. Checkout Engineers)");
            if let Some(g) = &editing {
                st.set_value(g.name.clone(), window, cx);
            }
            st
        });
        let handle_in = cx.new(|cx| {
            let mut st =
                InputState::new(window, cx).placeholder("Handle without @ (e.g. checkout-eng)");
            if let Some(g) = &editing {
                st.set_value(g.handle.clone(), window, cx);
            }
            st
        });
        let desc_in = cx.new(|cx| {
            let mut st = TextareaState::new(window, cx)
                .placeholder("Purpose / description (optional)")
                .auto_grow(1, 2);
            if let Some(desc) = editing.as_ref().and_then(|g| g.description.as_ref()) {
                st.set_value(desc.clone(), window, cx);
            }
            st
        });
        let channel_filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search default channels to add\u{2026}")
        });
        let mut subscriptions = vec![cx.subscribe(
            &channel_filter,
            |_, _, _: &gpui_kit::component::input::InputEvent, cx| cx.notify(),
        )];
        let member_filter = if editing.is_none() {
            let mf = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Search initial members (optional)\u{2026}")
            });
            subscriptions.push(cx.subscribe(
                &mf,
                |_, _, _: &gpui_kit::component::input::InputEvent, cx| cx.notify(),
            ));
            Some(mf)
        } else {
            None
        };
        // Focused once the dialog is up, so the dialog hands focus back on close.
        let focus = name_in.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        let channels = editing
            .as_ref()
            .map(usergroup_default_channels)
            .unwrap_or_default();
        let editing_id = editing.map(|g| g.id);
        Self {
            app,
            fixtures,
            editing_id,
            name_in,
            handle_in,
            desc_in,
            channel_filter,
            initial_channels: channels.clone(),
            channels,
            member_filter,
            members: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    fn toggle_channel(&mut self, id: &ChannelId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.channels.iter().position(|c| c == id) {
            self.channels.remove(pos);
        } else if self.channels.len() >= MAX_DEFAULT_CHANNELS {
            notify(
                "Default channel limit reached",
                format!("User groups can have at most {MAX_DEFAULT_CHANNELS} default channels."),
                window,
                cx,
            );
            return;
        } else {
            self.channels.push(id.clone());
        }
        cx.notify();
    }
}

impl Render for UsergroupFormModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, bg, fg, hover, border, chip_bg, chip_hover) = (
            theme.muted_foreground,
            theme.background,
            theme.foreground,
            theme.accent,
            theme.border,
            theme.secondary,
            theme.secondary_hover,
        );
        let is_edit = self.editing_id.is_some();
        let labeled_field = |label: String, input: Div| {
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child(label),
                )
                .child(input.bg(bg))
        };

        let ch_needle = self.channel_filter.read(cx).value().to_string();
        let ch_candidates = filtered_channel_candidates(&self.fixtures, &ch_needle, false);
        let ch_chips: Vec<_> = self
            .channels
            .iter()
            .enumerate()
            .map(|(ix, cid)| {
                let label = self
                    .fixtures
                    .conversation(cid)
                    .map(|c| self.fixtures.conversation_label(c))
                    .unwrap_or_else(|| cid.to_string());
                let rm_id = cid.clone();
                h_flex()
                    .id(("ug-form-ch-chip", ix))
                    .debug_selector(move || format!("ug-form-ch-chip-{ix}"))
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_0p5()
                    .rounded_full()
                    .bg(chip_bg)
                    .text_xs()
                    .text_color(fg)
                    .child(label)
                    .child(
                        div()
                            .id(("ug-form-ch-rm", ix))
                            .debug_selector(move || format!("ug-form-ch-rm-{ix}"))
                            .px_1()
                            .rounded_full()
                            .cursor_pointer()
                            .text_color(muted)
                            .hover(move |el| el.bg(chip_hover).text_color(fg))
                            .child("\u{d7}")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_channel(&rm_id, window, cx);
                            })),
                    )
            })
            .collect();
        let ch_rows: Vec<_> = ch_candidates
            .into_iter()
            .take(25)
            .enumerate()
            .map(|(ix, (cid, label, is_private))| {
                let selected = self.channels.contains(&cid);
                let toggle_id = cid.clone();
                h_flex()
                    .id(("ug-form-ch-pick", ix))
                    .debug_selector(move || format!("ug-form-ch-pick-{ix}"))
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(move |el| el.bg(hover))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .text_color(fg)
                            .child(
                                Icon::new(if is_private {
                                    IconName::Lock
                                } else {
                                    IconName::Hash
                                })
                                .size(px(12.))
                                .text_color(muted),
                            )
                            .child(label),
                    )
                    .when(selected, |row| {
                        row.child(Icon::new(IconName::Check).size(px(12.)).text_color(fg))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.toggle_channel(&toggle_id, window, cx);
                    }))
            })
            .collect();

        let members_section = self.member_filter.as_ref().map(|mf| {
            let needle = mf.read(cx).value().to_string();
            let candidates = filtered_workspace_candidates(&self.fixtures, &needle);
            let fixtures = self.fixtures.clone();
            let chips: Vec<_> = self
                .members
                .iter()
                .enumerate()
                .map(|(ix, uid)| {
                    let uid_rm = uid.clone();
                    let label = fixtures.user_name(uid).to_owned();
                    h_flex()
                        .id(("ug-create-mem-chip", ix))
                        .items_center()
                        .gap_1()
                        .pl_1p5()
                        .pr_1()
                        .py_0p5()
                        .rounded_full()
                        .bg(chip_bg)
                        .text_xs()
                        .text_color(fg)
                        .child(user_chip(&fixtures, uid, 16.))
                        .child(label)
                        .child(
                            div()
                                .id(("ug-create-mem-rm", ix))
                                .px_1()
                                .rounded_full()
                                .cursor_pointer()
                                .text_color(muted)
                                .hover(move |el| el.bg(chip_hover).text_color(fg))
                                .child("\u{d7}")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    toggle_member_id(&mut this.members, &uid_rm);
                                    cx.notify();
                                })),
                        )
                })
                .collect();
            let rows: Vec<_> = candidates
                .into_iter()
                .take(25)
                .enumerate()
                .map(|(ix, (uid, name, handle))| {
                    let selected = self.members.contains(&uid);
                    let toggle_uid = uid.clone();
                    h_flex()
                        .id(("ug-create-mem-pick", ix))
                        .items_center()
                        .justify_between()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(move |el| el.bg(hover))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .text_color(fg)
                                .child(user_chip(&fixtures, &uid, 18.))
                                .child(name)
                                .child(div().text_color(muted).child(format!("@{handle}"))),
                        )
                        .when(selected, |row| {
                            row.child(Icon::new(IconName::Check).size(px(12.)).text_color(fg))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            toggle_member_id(&mut this.members, &toggle_uid);
                            cx.notify();
                        }))
                })
                .collect();
            v_flex()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(muted)
                        .child(format!("Initial members ({} selected)", self.members.len())),
                )
                .when(!chips.is_empty(), |col| {
                    col.child(div().flex().flex_wrap().gap_1().children(chips))
                })
                .child(crate::ui::forms::single_line_input_box(mf, cx).bg(bg))
                .child(
                    v_flex()
                        .id("ug-create-mem-list")
                        .max_h(px(110.))
                        .overflow_y_scroll()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .p_1()
                        .children(rows),
                )
        });

        v_flex()
            .gap_3()
            .p_4()
            .max_h(px(580.))
            .child(
                v_flex()
                    .id("ug-form-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_3()
                    .child(labeled_field(
                        "Name".to_owned(),
                        crate::ui::forms::single_line_input_box(&self.name_in, cx),
                    ))
                    .child(labeled_field(
                        "Handle (@handle)".to_owned(),
                        crate::ui::forms::single_line_input_box(&self.handle_in, cx),
                    ))
                    .child(labeled_field(
                        "Description".to_owned(),
                        preferences::text_input_box(&self.desc_in, true, cx),
                    ))
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child(format!(
                                        "Default channels ({} / {MAX_DEFAULT_CHANNELS})",
                                        self.channels.len()
                                    )),
                            )
                            .when(!ch_chips.is_empty(), |col| {
                                col.child(div().flex().flex_wrap().gap_1().children(ch_chips))
                            })
                            .child(
                                crate::ui::forms::single_line_input_box(&self.channel_filter, cx)
                                    .bg(bg),
                            )
                            .child(
                                v_flex()
                                    .id("ug-form-ch-list")
                                    .max_h(px(110.))
                                    .overflow_y_scroll()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .p_1()
                                    .children(ch_rows),
                            ),
                    )
                    .when_some(members_section, |col, section| col.child(section)),
            )
            .child(
                h_flex()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .justify_end()
                    .gap_2()
                    .child(
                        preferences::form_button(
                            Button::new("ug-form-cancel").outline().label("Cancel"),
                            cx,
                        )
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        preferences::form_button(
                            Button::new("ug-form-submit").primary().label(if is_edit {
                                "Save changes"
                            } else {
                                "Create group"
                            }),
                            cx,
                        )
                        .debug_selector(|| "ug-form-submit".to_owned())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let name = this.name_in.read(cx).value().trim().to_owned();
                            let handle = this
                                .handle_in
                                .read(cx)
                                .value()
                                .trim()
                                .trim_start_matches('@')
                                .to_owned();
                            let description = this.desc_in.read(cx).value().trim().to_owned();
                            if name.is_empty() {
                                return;
                            }
                            let channels = if this.editing_id.is_some() {
                                (this.channels != this.initial_channels)
                                    .then(|| this.channels.clone())
                            } else {
                                Some(this.channels.clone())
                            };
                            let input = UsergroupDetailsInput {
                                name,
                                handle,
                                description,
                                channels,
                            };
                            let members = this.members.clone();
                            let editing_id = this.editing_id.clone();
                            window.close_dialog(cx);
                            let _ = this.app.update(cx, |app, cx| {
                                if let Some(id) = editing_id {
                                    app.save_usergroup_details(id, input, window, cx);
                                } else {
                                    app.create_usergroup_action(input, members, window, cx);
                                }
                            });
                        })),
                    ),
            )
    }
}

/// Modal picker to bulk-invite every member of a user group into a chosen channel (`F-COLLAB-1167`).
struct AddUsergroupToChannelModal {
    app: gpui::WeakEntity<App>,
    fixtures: Arc<Fixtures>,
    group: Usergroup,
    filter: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl AddUsergroupToChannelModal {
    fn new(
        app: gpui::WeakEntity<App>,
        fixtures: Arc<Fixtures>,
        group: Usergroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search channels\u{2026}"));
        // Focused once the dialog is up, so the dialog hands focus back on close.
        let focus = filter.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        let subscriptions = vec![cx.subscribe(
            &filter,
            |_, _, _: &gpui_kit::component::input::InputEvent, cx| cx.notify(),
        )];
        Self {
            app,
            fixtures,
            group,
            filter,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for AddUsergroupToChannelModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, bg, fg, hover, border) = (
            theme.muted_foreground,
            theme.background,
            theme.foreground,
            theme.accent,
            theme.border,
        );
        let needle = self.filter.read(cx).value().to_string();
        let candidates = filtered_channel_candidates(&self.fixtures, &needle, true);
        let rows: Vec<_> = candidates
            .into_iter()
            .take(50)
            .enumerate()
            .map(|(ix, (cid, label, is_private))| {
                let target_ch = cid.clone();
                h_flex()
                    .id(("ug-invite-ch-row", ix))
                    .when(ix == 0, |el| {
                        el.debug_selector(|| "ug-invite-ch-row-0".to_owned())
                    })
                    .items_center()
                    .justify_between()
                    .px_2p5()
                    .py_1p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(move |el| el.bg(hover))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .text_sm()
                            .text_color(fg)
                            .child(
                                Icon::new(if is_private {
                                    IconName::Lock
                                } else {
                                    IconName::Hash
                                })
                                .size(px(14.))
                                .text_color(muted),
                            )
                            .child(label),
                    )
                    .child(div().text_xs().text_color(muted).child("Invite"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let group = this.group.clone();
                        let ch = target_ch.clone();
                        window.close_dialog(cx);
                        let _ = this.app.update(cx, |app, cx| {
                            app.invite_usergroup_to_channel_action(&group, ch, window, cx);
                        });
                    }))
            })
            .collect();

        v_flex()
            .gap_3()
            .p_4()
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Pick a channel to invite all members of this user group into."),
            )
            .child(crate::ui::forms::single_line_input_box(&self.filter, cx).bg(bg))
            .child(
                v_flex()
                    .id("ug-invite-ch-list")
                    .h(px(260.))
                    .overflow_y_scroll()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .p_1()
                    .when(rows.is_empty(), |col| {
                        col.child(
                            div()
                                .p_3()
                                .text_xs()
                                .text_color(muted)
                                .child("No matching channels."),
                        )
                    })
                    .children(rows),
            )
            .child(
                h_flex().justify_end().child(
                    preferences::form_button(
                        Button::new("ug-invite-ch-cancel").outline().label("Cancel"),
                        cx,
                    )
                    .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

impl App {
    /// Install the GPUI global router connecting Directory user-group row actions (`Members`,
    /// `Edit`, `Disable`, `Enable`) back to this [`App`] instance.
    pub(super) fn ensure_usergroup_router(&self, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        set_usergroup_action_handler(
            move |action, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    app.handle_usergroup_action(action, window, cx);
                });
            },
            cx,
        );
    }

    /// Handle a user-group action dispatched from the Directory's User groups tab.
    pub(in crate::app) fn handle_usergroup_action(
        &mut self,
        action: UsergroupAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            UsergroupAction::Create => {
                self.open_create_usergroup_dialog(window, cx);
            }
            UsergroupAction::InspectMembers(group) => {
                self.open_usergroup_members_dialog(group, window, cx);
            }
            UsergroupAction::Edit(group) => {
                self.open_edit_usergroup_dialog(group, window, cx);
            }
            UsergroupAction::AddToChannel(group) => {
                self.open_add_usergroup_to_channel_dialog(group, window, cx);
            }
            UsergroupAction::Disable(group) => {
                self.disable_usergroup_action(group, window, cx);
            }
            UsergroupAction::Enable(group) => {
                self.enable_usergroup_action(group, window, cx);
            }
        }
    }

    /// Open the User Group Members viewer/editor modal, immediately fetching fresh membership via
    /// `WorkspaceCommand::LoadUsergroupUsers` and allowing add/remove + save via
    /// `WorkspaceCommand::UpdateUsergroupUsers`.
    pub(in crate::app) fn open_usergroup_members_dialog(
        &mut self,
        group: Usergroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        let initial_members = cached_usergroup_members(&ws_id, &group.id, cx)
            .unwrap_or_else(|| usergroup_embedded_users(&group));
        let loading = !self.fixtures.sample;
        if !self.fixtures.sample {
            self.bridge
                .send(WorkspaceCommand::LoadUsergroupUsers(group.id.clone()));
        }
        let title = if group.handle.is_empty() {
            format!("{} · Members", group.name)
        } else {
            format!("{} (@{}) · Members", group.name, group.handle)
        };
        let app_weak = cx.weak_entity();
        let fixtures = self.fixtures.clone();
        let modal = cx.new(|cx| {
            UsergroupMembersModal::new(
                app_weak,
                fixtures,
                group,
                initial_members,
                loading,
                window,
                cx,
            )
        });
        cx.set_global(ActiveUsergroupMembersModal(Some(modal.downgrade())));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title(title.clone()).w(px(500.)).child(modal.clone())
        });
    }

    /// Open the Create User Group modal with default channels (`F-COLLAB-1163`, `1166`) and
    /// initial members (`F-COLLAB-1165`).
    pub(in crate::app) fn open_create_usergroup_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app_weak = cx.weak_entity();
        let fixtures = self.fixtures.clone();
        let modal = cx.new(|cx| UsergroupFormModal::new(app_weak, fixtures, None, window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Create user group")
                .w(px(500.))
                .child(modal.clone())
        });
    }

    /// Open the Edit User Group details modal (`usergroups.update`, including default channels).
    pub(in crate::app) fn open_edit_usergroup_dialog(
        &mut self,
        group: Usergroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app_weak = cx.weak_entity();
        let fixtures = self.fixtures.clone();
        let modal =
            cx.new(|cx| UsergroupFormModal::new(app_weak, fixtures, Some(group), window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Edit user group")
                .w(px(500.))
                .child(modal.clone())
        });
    }

    /// Open a channel picker modal to bulk-invite every member of `group` into a channel
    /// (`usergroups.users.list` -> `conversations.invite`, `F-COLLAB-1167`).
    pub(in crate::app) fn open_add_usergroup_to_channel_dialog(
        &mut self,
        group: Usergroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let title = if group.handle.is_empty() {
            format!("Add {} to a channel", group.name)
        } else {
            format!("Add @{} to a channel", group.handle)
        };
        let app_weak = cx.weak_entity();
        let fixtures = self.fixtures.clone();
        let modal =
            cx.new(|cx| AddUsergroupToChannelModal::new(app_weak, fixtures, group, window, cx));
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title(title.clone()).w(px(460.)).child(modal.clone())
        });
    }

    fn create_usergroup_action(
        &mut self,
        input: UsergroupDetailsInput,
        users: Vec<UserId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let UsergroupDetailsInput {
            name,
            handle,
            description,
            channels,
        } = input;
        if self.fixtures.sample {
            self.announce_usergroup_created(&name, &handle, window, cx);
        } else {
            self.bridge.send(WorkspaceCommand::CreateUsergroup {
                name,
                handle,
                description,
                channels: channels.unwrap_or_default(),
                users,
            });
        }
    }

    /// "User group created", once the group exists: live, on `Event::UsergroupCreated` after
    /// Slack accepted it, so a refused create shows only its error.
    pub(in crate::app) fn announce_usergroup_created(
        &self,
        name: &str,
        handle: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let label = if handle.is_empty() {
            name.to_owned()
        } else {
            format!("{name} (@{handle})")
        };
        notify("User group created", label, window, cx);
    }

    fn save_usergroup_details(
        &mut self,
        id: UsergroupId,
        input: UsergroupDetailsInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let UsergroupDetailsInput {
            name,
            handle,
            description,
            channels,
        } = input;
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        let desc_opt = (!description.is_empty()).then_some(description.clone());
        record_usergroup_edit(
            ws_id,
            id.clone(),
            name.clone(),
            handle.clone(),
            desc_opt,
            cx,
        );
        if !self.fixtures.sample {
            self.bridge.send(WorkspaceCommand::UpdateUsergroup {
                usergroup: id.to_string(),
                name: name.clone(),
                handle: handle.clone(),
                description,
                channels,
            });
        }
        self.directory.update(cx, |_, cx| cx.notify());
        notify(
            "User group updated",
            if handle.is_empty() {
                name
            } else {
                format!("{name} (@{handle})")
            },
            window,
            cx,
        );
    }

    fn invite_usergroup_to_channel_action(
        &mut self,
        group: &Usergroup,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ch_label = self
            .fixtures
            .conversation(&channel)
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| channel.to_string());
        if !self.fixtures.sample {
            self.bridge.send(ChannelCommand::InviteUsergroupToChannel {
                channel,
                usergroup: group.id.clone(),
            });
        }
        let group_label = if group.handle.is_empty() {
            group.name.clone()
        } else {
            format!("@{}", group.handle)
        };
        notify(
            "Adding user group to channel",
            format!("Inviting members of {group_label} to {ch_label}."),
            window,
            cx,
        );
    }

    fn save_usergroup_members(
        &mut self,
        usergroup: UsergroupId,
        group_name: String,
        users: Vec<UserId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = users.len();
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        record_usergroup_members(ws_id, usergroup.clone(), users.clone(), cx);
        if !self.fixtures.sample {
            self.bridge
                .send(WorkspaceCommand::UpdateUsergroupUsers { usergroup, users });
        }
        self.directory.update(cx, |_, cx| cx.notify());
        notify(
            "Members updated",
            format!(
                "{group_name} now has {count} {}.",
                if count == 1 { "member" } else { "members" }
            ),
            window,
            cx,
        );
    }

    fn disable_usergroup_action(
        &mut self,
        group: Usergroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = group.id.clone();
        let label = if group.handle.is_empty() {
            group.name.clone()
        } else {
            format!("{} (@{})", group.name, group.handle)
        };
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        record_usergroup_disabled(ws_id, group, cx);
        if !self.fixtures.sample {
            self.bridge.send(WorkspaceCommand::DisableUsergroup(id));
        }
        self.directory.update(cx, |_, cx| cx.notify());
        notify("User group disabled", label, window, cx);
    }

    fn enable_usergroup_action(
        &mut self,
        group: Usergroup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = group.id.clone();
        let label = if group.handle.is_empty() {
            group.name.clone()
        } else {
            format!("{} (@{})", group.name, group.handle)
        };
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        record_usergroup_enabled(&ws_id, &id, cx);
        if !self.fixtures.sample {
            self.bridge.send(WorkspaceCommand::EnableUsergroup(id));
        }
        self.directory.update(cx, |_, cx| cx.notify());
        notify("User group enabled", label, window, cx);
    }

    /// Fold an incoming `Event::UsergroupUsersLoaded` into the live user-group membership cache,
    /// refreshing any open Members dialog and the Directory view immediately.
    pub(in crate::app) fn on_usergroup_users_loaded(
        &mut self,
        usergroup: UsergroupId,
        users: Vec<UserId>,
        cx: &mut Context<Self>,
    ) {
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        record_usergroup_members(ws_id, usergroup.clone(), users.clone(), cx);
        let active_modal = cx
            .try_global::<ActiveUsergroupMembersModal>()
            .and_then(|slot| slot.0.as_ref())
            .and_then(|weak| weak.upgrade());
        if let Some(modal) = active_modal {
            modal.update(cx, |m, cx| {
                if m.group.id == usergroup {
                    m.apply_loaded_users(users, cx);
                }
            });
        }
        self.directory.update(cx, |_, cx| cx.notify());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_and_dedup_user_ids_behave_cleanly() {
        let mut members = dedup_user_ids(vec![
            UserId::from("U1"),
            UserId::from("U2"),
            UserId::from("U1"),
        ]);
        assert_eq!(members, vec![UserId::from("U1"), UserId::from("U2")]);

        assert!(toggle_member_id(&mut members, &UserId::from("U3")));
        assert_eq!(
            members,
            vec![UserId::from("U1"), UserId::from("U2"), UserId::from("U3")]
        );

        assert!(!toggle_member_id(&mut members, &UserId::from("U2")));
        assert_eq!(members, vec![UserId::from("U1"), UserId::from("U3")]);
    }

    #[test]
    fn filtered_workspace_candidates_excludes_bots_and_matches_name_or_handle() {
        let fx = crate::fixtures::load();
        let all = filtered_workspace_candidates(&fx, "");
        assert!(!all.is_empty());
        assert!(all.iter().all(|(id, _, _)| id.as_str() != "USLACKBOT"));

        let first = &all[0];
        let by_name = filtered_workspace_candidates(&fx, &first.1);
        assert!(by_name.iter().any(|(id, _, _)| id == &first.0));

        let by_handle = filtered_workspace_candidates(&fx, &first.2);
        assert!(by_handle.iter().any(|(id, _, _)| id == &first.0));
    }

    #[gpui_kit::gpui::test]
    fn usergroup_form_and_members_modals_toggle_limit_and_preserve_dirty_edits(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::AppContext as _;
        use gpui_kit::base::Root;
        use gpui_kit::component::WindowExt as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let peer = fx
            .people()
            .find(|u| !u.is_bot && !u.deleted)
            .map(|u| u.id.clone())
            .expect("peer");
        let ch0 = fx.channels[0].id.clone();

        // 1. UsergroupFormModal (create mode): channel toggle + MAX_DEFAULT_CHANNELS guard + initial member chips.
        let form_slot: Rc<RefCell<Option<Entity<UsergroupFormModal>>>> =
            Rc::new(RefCell::new(None));
        let form_in = form_slot.clone();
        let fx_form = fx.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let modal = cx.new(|cx| {
                UsergroupFormModal::new(gpui::WeakEntity::new_invalid(), fx_form, None, window, cx)
            });
            *form_in.borrow_mut() = Some(modal.clone());
            Root::new(modal, window, cx)
        });
        let form = form_slot.borrow_mut().take().expect("UsergroupFormModal");
        vcx.update(|window, cx| {
            form.update(cx, |m, cx| {
                m.members.push(peer.clone());
                m.toggle_channel(&ch0, window, cx);
                assert_eq!(m.channels, vec![ch0.clone()]);
                m.toggle_channel(&ch0, window, cx);
                assert!(m.channels.is_empty());
                for i in 0..MAX_DEFAULT_CHANNELS {
                    m.toggle_channel(&ChannelId::from(format!("C_UG_{i}")), window, cx);
                }
                assert_eq!(m.channels.len(), MAX_DEFAULT_CHANNELS);
                let before_notif = window.notifications(cx).len();
                m.toggle_channel(&ChannelId::from("C_UG_OVER"), window, cx);
                assert_eq!(m.channels.len(), MAX_DEFAULT_CHANNELS);
                assert!(window.notifications(cx).len() > before_notif);
            });
            let _ = window.draw(cx);
        });

        // 2. UsergroupMembersModal: apply_loaded_users updates when clean, preserves edits when dirty,
        //    and toggle_member / remove_member mutate membership cleanly.
        let group = Usergroup {
            id: UsergroupId::from("S0TESTUG"),
            name: "Oncall".into(),
            handle: "oncall".into(),
            ..Default::default()
        };
        let mem_slot: Rc<RefCell<Option<Entity<UsergroupMembersModal>>>> =
            Rc::new(RefCell::new(None));
        let mem_in = mem_slot.clone();
        let fx_mem = fx.clone();
        let (_root2, vcx2) = cx.add_window_view(move |window, cx| {
            let modal = cx.new(|cx| {
                UsergroupMembersModal::new(
                    gpui::WeakEntity::new_invalid(),
                    fx_mem,
                    group,
                    Vec::new(),
                    true,
                    window,
                    cx,
                )
            });
            *mem_in.borrow_mut() = Some(modal.clone());
            Root::new(modal, window, cx)
        });
        let mem = mem_slot.borrow_mut().take().expect("UsergroupMembersModal");
        vcx2.update(|window, cx| {
            let _ = window.draw(cx);
            mem.update(cx, |m, cx| {
                m.apply_loaded_users(vec![peer.clone(), peer.clone()], cx);
                assert!(!m.loading);
                assert_eq!(m.members, vec![peer.clone()]);

                let extra = UserId::from("U_EXTRA_UG");
                m.toggle_member(&extra, cx);
                assert!(m.dirty);
                assert_eq!(m.members, vec![peer.clone(), extra.clone()]);

                // Server refresh while dirty must not overwrite user's local changes.
                m.apply_loaded_users(vec![UserId::from("U_STALE")], cx);
                assert_eq!(m.members, vec![peer.clone(), extra.clone()]);

                m.remove_member(&extra, cx);
                assert_eq!(m.members, vec![peer.clone()]);
            });
            let _ = window.draw(cx);
        });
    }
}
