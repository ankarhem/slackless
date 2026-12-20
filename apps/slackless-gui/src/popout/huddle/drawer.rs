//! Right-hand companion drawers inside the Pop-out Huddle Window (Thread, Notes, Diagnostics).

use super::*;

/// Decide whether an async huddle-thread refresh should scroll to the bottom: only when the
/// thread root changed or a newer reply was appended at the tail (never on edits, reactions,
/// deletions, or unrelated parent-channel traffic).
fn should_scroll_huddle_thread(
    old_root: Option<&Ts>,
    new_root: Option<&Ts>,
    old_msgs: &[Message],
    new_msgs: &[Message],
) -> bool {
    let root_changed = old_root != new_root;
    let appended = match (old_msgs.last(), new_msgs.last()) {
        (None, Some(_)) => true,
        (Some(old_last), Some(new_last)) => new_last.ts > old_last.ts,
        _ => false,
    };
    root_changed || appended
}

impl PopoutWindow {
    pub(super) fn render_huddle_drawer(
        &self,
        drawer: HuddleDrawer,
        state: &crate::huddle_state::HuddleState,
        pal: &HuddlePalette,
        on_jump: JumpHandler,
        on_open_canvas: CanvasOpenHandler,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Div {
        let content: gpui_kit::gpui::AnyElement = match drawer {
            HuddleDrawer::Thread => self
                .render_huddle_thread_drawer(state.session(), pal, on_jump, cx)
                .into_any_element(),
            HuddleDrawer::Notes => self
                .render_huddle_notes_drawer(state.session(), pal, on_open_canvas, cx)
                .into_any_element(),
            HuddleDrawer::Captions => self
                .render_huddle_captions_drawer(state, pal, cx)
                .into_any_element(),
            HuddleDrawer::Diagnostics => self
                .render_huddle_diagnostics_drawer(state, pal, cx)
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .min_w_0()
            .bg(pal.drawer_bg)
            .border_l_1()
            .border_color(pal.drawer_border)
            .text_color(pal.drawer_fg)
            .child(content)
    }

    /// Resolve the active huddle's thread root `ts` without blocking the UI thread: prefers
    /// `snap.thread_root_ts`, falling back to the asynchronously cached store lookup.
    pub(in crate::popout) fn resolve_huddle_thread_root(
        &self,
        snap: &slackless_core::huddle::HuddleSessionSnapshot,
    ) -> Option<Ts> {
        if let Some(root) = snap
            .thread_root_ts
            .as_ref()
            .filter(|ts| !ts.as_str().trim().is_empty())
        {
            return Some(root.clone());
        }
        self.huddle_thread_root_cache.clone()
    }

    /// Asynchronously query SQLite off the UI thread for the huddle's active thread root and
    /// replies, updating `huddle_thread_root_cache` / `huddle_thread_store_msgs` and pruning
    /// echoed optimistic local replies on completion.
    pub(in crate::popout) fn refresh_huddle_thread_async(&mut self, cx: &mut Context<Self>) {
        let Some(state) = self.huddle_state_entity() else {
            return;
        };
        let (Some(store), Some(team)) = (self.store.clone(), self.team.clone()) else {
            return;
        };
        let (channel, explicit_root) = {
            let session = state.read(cx).session();
            (
                session.channel.clone(),
                session
                    .thread_root_ts
                    .as_ref()
                    .filter(|ts| !ts.as_str().trim().is_empty())
                    .cloned(),
            )
        };
        self.reload_gen = self.reload_gen.wrapping_add(1);
        let generation = self.reload_gen;
        cx.spawn(async move |this, cx| {
            let (root, store_msgs) = cx
                .background_executor()
                .spawn(async move {
                    let Ok(guard) = store.lock() else {
                        return (explicit_root, Vec::new());
                    };
                    let root = explicit_root.or_else(|| {
                        let rows = guard.channel_history(&team, &channel, None, 20).ok()?;
                        rows.into_iter().rev().find_map(|row| {
                            if row.deleted
                                || row.message.subtype
                                    != Some(slackless_core::types::MessageSubtype::HuddleThread)
                            {
                                return None;
                            }
                            let parsed =
                                slackless_core::domain::huddles::parse_huddle_room(&row.message)?;
                            parsed.live.then_some(row.message.ts)
                        })
                    });
                    let msgs = root
                        .as_ref()
                        .and_then(|r| guard.thread_replies(&team, &channel, r).ok())
                        .map(|list| {
                            list.into_iter()
                                .filter(|row| {
                                    !row.deleted
                                        && root.as_ref() != Some(&row.message.ts)
                                        && row.message.subtype
                                            != Some(
                                                slackless_core::types::MessageSubtype::HuddleThread,
                                            )
                                })
                                .map(|row| row.message)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    (root, msgs)
                })
                .await;
            let _ = this.update(cx, |win: &mut PopoutWindow, cx| {
                if win.reload_gen != generation {
                    return;
                }
                let should_scroll = should_scroll_huddle_thread(
                    win.huddle_thread_root_cache.as_ref(),
                    root.as_ref(),
                    &win.huddle_thread_store_msgs,
                    &store_msgs,
                );
                let changed = win.huddle_thread_root_cache != root
                    || win.huddle_thread_store_msgs != store_msgs;
                win.huddle_thread_root_cache = root;
                win.huddle_thread_store_msgs = store_msgs;
                win.prune_echoed_huddle_locals_from_cache();
                win.maybe_fetch_huddle_thread(cx);
                if should_scroll {
                    win.huddle_thread_scroll.scroll_to_bottom();
                }
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(in crate::popout) fn huddle_thread_messages(
        &self,
        snap: &slackless_core::huddle::HuddleSessionSnapshot,
    ) -> Vec<Message> {
        let root_ts = self.resolve_huddle_thread_root(snap);
        let mut out: Vec<Message> = match root_ts.as_ref() {
            Some(root) => {
                if self.store.is_some() && self.team.is_some() {
                    self.huddle_thread_store_msgs.clone()
                } else {
                    self.fixtures
                        .threads
                        .get(&(snap.channel.clone(), root.clone()))
                        .map(|list| {
                            list.iter()
                                .filter(|m| {
                                    m.ts != *root
                                        && m.subtype
                                            != Some(
                                                slackless_core::types::MessageSubtype::HuddleThread,
                                            )
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default()
                }
            }
            // Brand-new huddle with no thread root yet: always start empty (never pull parent
            // channel chat!).
            None => Vec::new(),
        };
        let mut matched_store = vec![false; out.len()];
        for local in &self.huddle_thread_local {
            let local_preview = self.fixtures.preview(local);
            let local_secs = parse_ts_secs(local.ts.as_str());
            let found = out.iter().enumerate().find(|(ix, m)| {
                if matched_store[*ix] {
                    return false;
                }
                if m.ts == local.ts {
                    return true;
                }
                if m.user != local.user {
                    return false;
                }
                let exact = !local.text.trim().is_empty() && m.text.trim() == local.text.trim();
                let same_preview = !local_preview.trim().is_empty()
                    && self.fixtures.preview(m).trim() == local_preview.trim();
                let close_in_time = match (parse_ts_secs(m.ts.as_str()), local_secs) {
                    (Some(ms), Some(ls)) => (ms - ls) >= -10.0 && (ms - ls) <= 30.0,
                    _ => false,
                };
                (exact || same_preview) && close_in_time
            });
            if let Some((ix, _)) = found {
                matched_store[ix] = true;
            } else {
                out.push(local.clone());
            }
        }
        out
    }

    /// Drop any optimistic local huddle replies that have already been echoed into the cached
    /// store snapshot (zero synchronous SQLite I/O on the UI thread).
    pub(in crate::popout) fn prune_echoed_huddle_locals_from_cache(&mut self) {
        if self.huddle_thread_local.is_empty() || self.huddle_thread_store_msgs.is_empty() {
            return;
        }
        let store_msgs = &self.huddle_thread_store_msgs;
        let mut matched = vec![false; store_msgs.len()];
        let fixtures = &self.fixtures;
        self.huddle_thread_local.retain(|local| {
            let local_preview = fixtures.preview(local);
            let local_secs = parse_ts_secs(local.ts.as_str());
            let found = store_msgs.iter().enumerate().find(|(ix, m)| {
                if matched[*ix] {
                    return false;
                }
                if m.ts == local.ts {
                    return true;
                }
                if m.user != local.user {
                    return false;
                }
                let exact = !local.text.trim().is_empty() && m.text.trim() == local.text.trim();
                let same_preview = !local_preview.trim().is_empty()
                    && fixtures.preview(m).trim() == local_preview.trim();
                let close_in_time = match (parse_ts_secs(m.ts.as_str()), local_secs) {
                    (Some(ms), Some(ls)) => (ms - ls) >= -10.0 && (ms - ls) <= 30.0,
                    _ => false,
                };
                (exact || same_preview) && close_in_time
            });
            if let Some((ix, _)) = found {
                matched[ix] = true;
                false
            } else {
                true
            }
        });
    }

    fn render_huddle_thread_drawer(
        &self,
        snap: &slackless_core::huddle::HuddleSessionSnapshot,
        pal: &HuddlePalette,
        on_jump: JumpHandler,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Div {
        use gpui_kit::component::button::{Button, ButtonVariants as _};
        use gpui_kit::component::menu::ContextMenuExt as _;
        use gpui_kit::component::{Icon, Size};

        use crate::actions::{ActionSet, MenuOrigin};

        let channel = snap.channel.clone();
        let channel_label = self
            .fixtures
            .conversation(&channel)
            .map(|c| self.fixtures.conversation_label(c))
            .unwrap_or_else(|| self.title.clone());
        let thread_ts = self.resolve_huddle_thread_root(snap);
        let jump_ch = channel.clone();
        let jump_ts = thread_ts.clone();
        let messages = self.huddle_thread_messages(snap);
        let hover = pal.drawer_hover;

        let jump_for_links = on_jump.clone();
        let huddle_channel = channel.clone();
        let fixtures_for_links = Arc::clone(&self.fixtures);
        let links: LinkHandler = Rc::new(move |target, _, cx| match target {
            LinkTarget::Url(url) => cx.open_url(url.as_ref()),
            LinkTarget::Channel(ch) => jump_for_links(ch.clone(), None, false, cx),
            LinkTarget::Thread { channel, thread_ts } => {
                jump_for_links(channel.clone(), Some(thread_ts.clone()), true, cx)
            }
            LinkTarget::EditHistory {
                channel: target_ch,
                ts,
            } => {
                if let Some(ch) =
                    crate::popout::resolve_edit_history_channel(target_ch, Some(&huddle_channel))
                {
                    jump_for_links(ch, Some(ts), false, cx);
                }
            }
            LinkTarget::Profile(uid) => {
                if let Some((target_ch, target_ts)) = crate::popout::resolve_profile_jump_target(
                    &fixtures_for_links,
                    &uid,
                    Some(huddle_channel.clone()),
                    None,
                ) {
                    jump_for_links(target_ch, target_ts, false, cx);
                }
            }
        });

        let view = cx.entity();
        let saved_bg = cx.theme().warning.opacity(0.08);
        let quick = crate::preferences::active_quick_reactions(&self.fixtures.quick_reactions, cx);
        let editing = self
            .editing
            .as_ref()
            .map(|(_, ts, input, _)| (ts.clone(), input.clone()));
        let mut rows: Vec<gpui_kit::gpui::AnyElement> = Vec::with_capacity(messages.len());
        let mut prev_msg: Option<&Message> = None;
        for (ix, msg) in messages.iter().enumerate() {
            if let Some((edit_ts, edit_input)) = &editing
                && *edit_ts == msg.ts
            {
                let edit_row = v_flex()
                    .id(SharedString::from(format!("huddle-thread-edit-{ix}")))
                    .mx_3()
                    .my_1()
                    .p_2p5()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().ring)
                    .bg(pal.drawer_bg)
                    .child(Textarea::new(edit_input).appearance(false).bordered(false))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child(
                                Button::new("huddle-thread-edit-cancel")
                                    .outline()
                                    .with_size(Size::XSmall)
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.editing = None;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("huddle-thread-edit-save")
                                    .primary()
                                    .with_size(Size::XSmall)
                                    .label("Save Changes")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_edit(Some(window), cx);
                                    })),
                            ),
                    );
                rows.push(edit_row.into_any_element());
                prev_msg = None;
                continue;
            }
            let msg_group = SharedString::from(format!("huddle-thread-msg-{ix}"));
            let key = format!("huddle-thread-row-{}", msg.ts.as_str());
            let grouped = prev_msg
                .filter(|prev| same_group(prev, msg))
                .map(|_| msg_group.clone());
            let is_saved = self.saved.contains(&msg.ts);
            let view_for_action = view.clone();
            let ch_for_action = channel.clone();
            let msg_for_action = msg.clone();
            let handler: ActionHandler = Rc::new(move |action, window, cx| {
                let ch = ch_for_action.clone();
                let m = msg_for_action.clone();
                view_for_action.update(cx, |this, cx| {
                    this.handle_message_action(ch, m, action, window, cx);
                });
            });
            let set = ActionSet {
                own: msg.user.as_ref() == Some(&self.fixtures.self_user),
                reply: false,
                saved: is_saved,
                pinned: msg.pinned_to.contains(&channel),
                in_thread: thread_ts.is_some(),
            };
            let row_body = message_row_in_thread(
                &self.fixtures,
                Some(&channel),
                msg,
                Some(&handler),
                Some(&links),
                grouped,
                cx,
            );
            let menu_handler = handler.clone();
            let hover_fixtures = self.fixtures.clone();
            let row_key = key.clone();
            let quick = quick.clone();
            let keep_inside = ix == 0;
            let item = actions::HoverOverlay::new(SharedString::from(key), move |ov, _, cx| {
                let revealed = ov.revealed(cx);
                v_flex()
                    .id(SharedString::from(row_key.clone()))
                    .debug_selector(|| row_key.clone())
                    .group(msg_group)
                    .relative()
                    .px_3()
                    .py_0p5()
                    .when(is_saved, |row| {
                        row.bg(saved_bg).child(actions::saved_banner(cx))
                    })
                    .when(!is_saved && revealed, |row| row.bg(hover))
                    .child(row_body)
                    .when(revealed, |row| {
                        row.child(
                            actions::hover_toolbar(
                                &row_key,
                                &quick,
                                &hover_fixtures,
                                set,
                                &handler,
                                &ov,
                                cx,
                            )
                            .when(keep_inside, |bar| bar.top(px(3.))),
                        )
                    })
                    .on_hover(ov.host_on_hover())
                    .context_menu(move |menu, window, cx| {
                        actions::actions_menu(
                            menu,
                            set,
                            &menu_handler,
                            MenuOrigin::Context,
                            window,
                            cx,
                        )
                    })
                    .into_any_element()
            });
            rows.push(item.into_any_element());
            prev_msg = Some(msg);
        }

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                h_flex()
                    .px_4()
                    .h(px(46.))
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(pal.drawer_border)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(pal.drawer_fg)
                            .child("Thread"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("huddle-drawer-thread-pop")
                                    .size(px(26.))
                                    .rounded_md()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(move |el| el.bg(hover))
                                    .child(
                                        Icon::new(IconName::EllipsisVertical)
                                            .size(px(14.))
                                            .text_color(pal.drawer_muted),
                                    )
                                    .on_click(move |_, _, cx| {
                                        on_jump(
                                            jump_ch.clone(),
                                            jump_ts.clone(),
                                            jump_ts.is_some(),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                div()
                                    .id("huddle-drawer-close")
                                    .size(px(26.))
                                    .rounded_md()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(move |el| el.bg(hover))
                                    .child(
                                        Icon::new(IconName::X)
                                            .size(px(14.))
                                            .text_color(pal.drawer_muted),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.huddle_drawer = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("huddle-drawer-thread-scroll")
                    .debug_selector(|| "huddle-drawer-thread-scroll".to_owned())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
                    .track_scroll(&self.huddle_thread_scroll)
                    .py_3()
                    .gap_1()
                    .when(rows.is_empty(), |col| {
                        col.child(
                            v_flex()
                                .px_4()
                                .gap_1p5()
                                .py_2()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(IconName::MessageSquare)
                                                .size(px(14.))
                                                .text_color(pal.drawer_fg),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(pal.drawer_fg)
                                                .child("Every huddle has a thread"),
                                        ),
                                )
                                .child(div().text_xs().text_color(pal.drawer_muted).child(
                                    format!(
                                        "Send messages, files, and links to everyone in the huddle. They're saved as a thread in {channel_label}, so you can access it even after the huddle is done."
                                    ),
                                )),
                        )
                    })
                    .children(rows),
            )
            .when_some(self.composer.clone(), |col, composer| {
                col.child(
                    div()
                        .flex_none()
                        .py_2()
                        .border_t_1()
                        .border_color(pal.drawer_border)
                        .child(composer),
                )
            })
    }

    fn render_huddle_notes_drawer(
        &self,
        snap: &slackless_core::huddle::HuddleSessionSnapshot,
        pal: &HuddlePalette,
        on_open_canvas: CanvasOpenHandler,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Div {
        use gpui_kit::component::Icon;

        let send_notes = self.send.clone();
        let notes_ch = snap.channel.clone();
        let canvas_id = snap.canvas_file_id.clone();
        let topic_title = snap
            .topic
            .clone()
            .map(|t| format!("Huddle notes: {t}"))
            .unwrap_or_else(|| "Huddle notes".to_owned());
        let hover = pal.drawer_hover;
        let p_hover = pal.primary_hover;

        v_flex()
            .flex_1()
            .min_h_0()
            .child(
                h_flex()
                    .px_4()
                    .h(px(46.))
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(pal.drawer_border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::FileText)
                                    .size(px(14.))
                                    .text_color(pal.drawer_muted),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Huddle notes"),
                            ),
                    )
                    .child(
                        div()
                            .id("huddle-drawer-notes-close")
                            .size(px(26.))
                            .rounded_md()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(move |el| el.bg(hover))
                            .child(
                                Icon::new(IconName::X)
                                    .size(px(14.))
                                    .text_color(pal.drawer_muted),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.huddle_drawer = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.drawer_fg)
                            .child(topic_title.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(pal.drawer_muted)
                            .child(if canvas_id.is_some() {
                                "A collaborative Slack canvas is attached to this huddle. Open it in the main window to edit sections and action items live."
                            } else {
                                "Start a shared Slack canvas for this huddle to capture notes, links, and follow-up tasks."
                            }),
                    )
                    .child(if let Some(fid) = canvas_id {
                        h_flex()
                            .id("huddle-drawer-open-canvas")
                            .debug_selector(|| "huddle-drawer-open-canvas".to_owned())
                            .cursor_pointer()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_center()
                            .rounded_lg()
                            .bg(pal.primary)
                            .hover(move |el| el.bg(p_hover))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.primary_fg)
                            .child(
                                Icon::new(IconName::FileText)
                                    .size(px(14.))
                                    .text_color(pal.primary_fg),
                            )
                            .child("Open huddle canvas")
                            .on_click(move |_, _, cx| on_open_canvas(fid.clone(), cx))
                    } else {
                        h_flex()
                            .id("huddle-drawer-create-canvas")
                            .cursor_pointer()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_center()
                            .rounded_lg()
                            .bg(pal.primary)
                            .hover(move |el| el.bg(p_hover))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.primary_fg)
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(px(14.))
                                    .text_color(pal.primary_fg),
                            )
                            .child("Create huddle notes canvas")
                            .on_click(move |_, window, cx| {
                                (send_notes)(
                                    CollabCommand::CreateCanvas {
                                        title: topic_title.clone(),
                                        markdown: "# Huddle notes\n\n- ".to_owned(),
                                        channel: Some(notes_ch.clone()),
                                    }
                                    .into(),
                                );
                                actions::notify(
                                    "Creating huddle notes",
                                    "Opening a shared canvas for this huddle.",
                                    window,
                                    cx,
                                );
                            })
                    }),
            )
    }

    /// Troubleshooting, Network Stats HUD & Self-Test drawer (`F-COLLAB-074`, `075`, `076`).
    fn render_huddle_diagnostics_drawer(
        &self,
        state: &crate::huddle_state::HuddleState,
        pal: &HuddlePalette,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        use gpui_kit::component::Icon;
        use slackless_core::huddle::{HuddleChime, HuddlePhase};
        #[cfg(not(test))]
        use slackless_core::huddle::{play_huddle_chime, play_speaker_test_tone};

        let snap = state.session();
        let (phase_color, phase_label) = match snap.phase {
            HuddlePhase::Connected => (pal.success, "Connected (UDP TURN Relay)"),
            HuddlePhase::Joining | HuddlePhase::Connecting => (pal.warning, "Connecting…"),
            HuddlePhase::Reconnecting => (pal.warning, "Reconnecting…"),
            HuddlePhase::Failed if snap.udp_blocked => (pal.danger, "UDP Blocked — Check Firewall"),
            HuddlePhase::Failed => (pal.danger, "Connection Failed"),
            HuddlePhase::Leaving => (pal.drawer_muted, "Leaving…"),
            HuddlePhase::Idle => (pal.drawer_muted, "Idle"),
        };
        let video_codec = snap
            .active_video_codec
            .as_deref()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                if let Some(backend) = snap
                    .perf
                    .tx_backend
                    .as_deref()
                    .filter(|b| !b.is_empty() && *b != "none")
                {
                    if backend.contains("(HW)") {
                        "video/H264 (VideoToolbox HW)".to_owned()
                    } else {
                        "video/H264 (OpenH264 SW)".to_owned()
                    }
                } else if snap.video || snap.sharing {
                    "video/H264".to_owned()
                } else {
                    "Idle (AV1 / H.264 ready)".to_owned()
                }
            });
        let tx_kb = snap.bytes_sent as f64 / 1024.0;
        let rx_kb = snap.bytes_received as f64 / 1024.0;
        let rms_pct = (state.levels().local_rms.clamp(0.0, 1.0) * 100.0) as u32;
        let audio_only = snap.audio_only;
        let send_ao = self.send.clone();
        let test_out = snap.output_device.clone();
        let chime_out = snap.output_device.clone();
        let hover = pal.drawer_hover;

        let stat_row = |label: &'static str, value: String| {
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .justify_between()
                .items_center()
                .text_xs()
                .child(div().flex_none().text_color(pal.drawer_muted).child(label))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pal.drawer_fg)
                        .child(value),
                )
        };
        let dsp_pill = |label: &'static str, on: bool| {
            div()
                .px_2()
                .py_0p5()
                .rounded_full()
                .bg(if on {
                    pal.success.opacity(0.18)
                } else {
                    pal.drawer_border.opacity(0.5)
                })
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if on { pal.success } else { pal.drawer_muted })
                .child(label)
        };

        v_flex()
            .id("huddle-drawer-diag-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .px_4()
                    .h(px(46.))
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(pal.drawer_border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Activity)
                                    .size(px(14.))
                                    .text_color(phase_color),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Connection & diagnostics"),
                            ),
                    )
                    .child(
                        div()
                            .id("huddle-drawer-diag-close")
                            .size(px(26.))
                            .rounded_md()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(move |el| el.bg(hover))
                            .child(
                                Icon::new(IconName::X)
                                    .size(px(14.))
                                    .text_color(pal.drawer_muted),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.huddle_drawer = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .p_3p5()
                    .gap_3()
                    .child(
                        v_flex()
                            .p_3()
                            .gap_1p5()
                            .rounded_xl()
                            .bg(pal.drawer_surface)
                            .border_1()
                            .border_color(pal.drawer_border)
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .pb_1()
                                    .child(div().size(px(8.)).rounded_full().bg(phase_color))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(pal.drawer_fg)
                                            .child(phase_label),
                                    ),
                            )
                            .child(stat_row("Audio codec", "Opus 48 kHz Stereo".to_owned()))
                            .child(stat_row("Video codec", video_codec))
                            .child(stat_row(
                                "Outbound (TX)",
                                format!("{} pkts ({tx_kb:.1} KB)", snap.packets_sent),
                            ))
                            .child(stat_row(
                                "Inbound (RX)",
                                format!("{} pkts ({rx_kb:.1} KB)", snap.packets_received),
                            ))
                            .child(stat_row(
                                "Signaling keepalive",
                                format!("{} pongs", snap.pongs_sent),
                            ))
                            .child(stat_row(
                                "Screen audio",
                                snap.screen_audio_device.clone().unwrap_or_else(|| {
                                    if slackless_core::huddle::system_audio_source_label().is_some()
                                    {
                                        if snap.sharing {
                                            "Off (unchecked)".to_owned()
                                        } else {
                                            "Ready (macOS Native System Audio)".to_owned()
                                        }
                                    } else {
                                        "None (install BlackHole 2ch)".to_owned()
                                    }
                                }),
                            )),
                    )
                    .child(
                        v_flex()
                            .p_3()
                            .gap_1p5()
                            .rounded_xl()
                            .bg(pal.drawer_surface)
                            .border_1()
                            .border_color(pal.drawer_border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Performance & Video Pipeline"),
                            )
                            .child(stat_row(
                                "CPU / Memory",
                                format!(
                                    "{}.{}%  ·  {} MB RSS",
                                    snap.perf.cpu_tenths_pct / 10,
                                    snap.perf.cpu_tenths_pct % 10,
                                    snap.perf.rss_mb
                                ),
                            ))
                            .when_some(snap.perf.tx_backend.clone(), |col, backend| {
                                let res = snap
                                    .perf
                                    .tx_resolution
                                    .clone()
                                    .unwrap_or_else(|| "—".to_owned());
                                col.child(stat_row("TX encoder", backend)).child(stat_row(
                                    "TX stream",
                                    format!(
                                        "{res} @ {}.{} fps · {:.1} ms · {} kbps",
                                        snap.perf.tx_fps_tenths / 10,
                                        snap.perf.tx_fps_tenths % 10,
                                        snap.perf.tx_encode_us as f64 / 1000.0,
                                        snap.perf.tx_kbps
                                    ),
                                ))
                            })
                            .when_some(snap.perf.rx_backend.clone(), |col, backend| {
                                let res = snap
                                    .perf
                                    .rx_resolution
                                    .clone()
                                    .unwrap_or_else(|| "—".to_owned());
                                col.child(stat_row("RX decoder", backend)).child(stat_row(
                                    "RX stream",
                                    format!(
                                        "{res} @ {}.{} fps · {:.1} ms · {} kbps",
                                        snap.perf.rx_fps_tenths / 10,
                                        snap.perf.rx_fps_tenths % 10,
                                        snap.perf.rx_decode_us as f64 / 1000.0,
                                        snap.perf.rx_kbps
                                    ),
                                ))
                            }),
                    )
                    .child(
                        v_flex()
                            .p_3()
                            .gap_2()
                            .rounded_xl()
                            .bg(pal.drawer_surface)
                            .border_1()
                            .border_color(pal.drawer_border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Sonora Audio Processing"),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(dsp_pill("AEC3", snap.aec))
                                    .child(dsp_pill("Noise Supp", snap.ns))
                                    .child(dsp_pill("Auto Gain", snap.agc)),
                            ),
                    )
                    .child(
                        v_flex()
                            .p_3()
                            .gap_2()
                            .rounded_xl()
                            .bg(pal.drawer_surface)
                            .border_1()
                            .border_color(pal.drawer_border)
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(pal.drawer_fg)
                                                    .child("Audio-only mode"),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(pal.drawer_muted)
                                                    .child("Pause video to save bandwidth"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("huddle-diag-audio-only")
                                            .cursor_pointer()
                                            .px_2p5()
                                            .py_1()
                                            .rounded_full()
                                            .bg(if audio_only {
                                                pal.warning
                                            } else {
                                                pal.drawer_border
                                            })
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if audio_only {
                                                pal.warning_fg
                                            } else {
                                                pal.drawer_fg
                                            })
                                            .child(if audio_only { "On" } else { "Off" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let next = !audio_only;
                                                (send_ao)(
                                                    HuddleControlCommand::SetAudioOnly(next).into(),
                                                );
                                                if this.fixtures.sample
                                                    && let Some(dock) = this.huddle_state_entity()
                                                {
                                                    dock.update(cx, |d, cx| {
                                                        d.set_audio_only_local(next, cx)
                                                    });
                                                }
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .p_3()
                            .gap_2()
                            .rounded_xl()
                            .bg(pal.drawer_surface)
                            .border_1()
                            .border_color(pal.drawer_border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Audio self-test"),
                            )
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(stat_row("Microphone level", format!("{rms_pct}%")))
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(6.))
                                            .rounded_full()
                                            .bg(pal.drawer_border)
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .h_full()
                                                    .w(px((2.8 * rms_pct as f32).clamp(4., 260.)))
                                                    .rounded_full()
                                                    .bg(pal.success),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .pt_1()
                                    .child(
                                        div()
                                            .id("huddle-diag-test-tone")
                                            .flex_1()
                                            .cursor_pointer()
                                            .py_1p5()
                                            .rounded_lg()
                                            .bg(pal.drawer_bg)
                                            .border_1()
                                            .border_color(pal.drawer_border)
                                            .hover(move |el| el.bg(hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.drawer_fg)
                                            .child("Test speaker")
                                            .on_click(move |_, _, _| {
                                                #[cfg(not(test))]
                                                {
                                                    let out = test_out.clone();
                                                    std::thread::spawn(move || {
                                                        let _ =
                                                            play_speaker_test_tone(out.as_deref());
                                                    });
                                                }
                                                #[cfg(test)]
                                                let _ = &test_out;
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("huddle-diag-test-chime")
                                            .flex_1()
                                            .cursor_pointer()
                                            .py_1p5()
                                            .rounded_lg()
                                            .bg(pal.drawer_bg)
                                            .border_1()
                                            .border_color(pal.drawer_border)
                                            .hover(move |el| el.bg(hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(pal.drawer_fg)
                                            .child("Test chime")
                                            .on_click(move |_, _, _| {
                                                #[cfg(not(test))]
                                                {
                                                    let out = chime_out.clone();
                                                    std::thread::spawn(move || {
                                                        let _ = play_huddle_chime(
                                                            HuddleChime::Join,
                                                            out.as_deref(),
                                                        );
                                                    });
                                                }
                                                #[cfg(test)]
                                                let _ = (&chime_out, HuddleChime::Join);
                                            }),
                                    ),
                            ),
                    )
                    .child({
                        let trace_status = self.huddle_trace_status;
                        let trace_file = slackless_core::huddle::default_trace_path()
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "huddle-last.jsonl".to_owned());
                        v_flex()
                            .p_3()
                            .gap_2()
                            .rounded_xl()
                            .bg(pal.drawer_surface)
                            .border_1()
                            .border_color(pal.drawer_border)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Flight recorder"),
                            )
                            .child(div().text_xs().text_color(pal.drawer_muted).child(format!(
                                "Sanitized SDP & codec milestones (saved to {trace_file})"
                            )))
                            .child(
                                div()
                                    .id("huddle-diag-copy-trace")
                                    .debug_selector(|| "huddle-diag-copy-trace".to_owned())
                                    .cursor_pointer()
                                    .py_1p5()
                                    .rounded_lg()
                                    .bg(pal.drawer_bg)
                                    .border_1()
                                    .border_color(pal.drawer_border)
                                    .hover(move |el| el.bg(hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(pal.drawer_fg)
                                    .child(trace_status.unwrap_or("Copy huddle trace"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let jsonl =
                                            slackless_core::huddle::last_huddle_trace_jsonl();
                                        if jsonl.is_empty() {
                                            this.huddle_trace_status =
                                                Some("No trace recorded yet");
                                        } else {
                                            cx.write_to_clipboard(
                                                gpui_kit::gpui::ClipboardItem::new_string(jsonl),
                                            );
                                            this.huddle_trace_status = Some("Copied huddle trace!");
                                        }
                                        cx.notify();
                                    })),
                            )
                    }),
            )
    }

    fn render_huddle_captions_drawer(
        &self,
        state: &crate::huddle_state::HuddleState,
        pal: &HuddlePalette,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Div {
        use gpui_kit::component::Icon;

        let captions_enabled = state.session().captions_enabled;
        let hover = pal.drawer_hover;
        let send_toggle = self.send.clone();
        let send_enable = self.send.clone();
        let latest_lang = state
            .captions()
            .iter()
            .rev()
            .find_map(|line| line.lang.as_deref())
            .map(|l| l.to_ascii_uppercase());

        let body: gpui_kit::gpui::AnyElement = if state.captions().is_empty() {
            v_flex()
                .flex_1()
                .min_h_0()
                .p_4()
                .gap_3()
                .items_center()
                .justify_center()
                .child(
                    Icon::new(IconName::Captions)
                        .size(px(28.))
                        .text_color(pal.drawer_muted),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.drawer_fg)
                        .child(if captions_enabled {
                            "Listening for speech…"
                        } else {
                            "Live captions are off"
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(pal.drawer_muted)
                        .text_center()
                        .child(if captions_enabled {
                            "Transcripts will appear here as teammates speak."
                        } else {
                            "Turn on live captions to follow the conversation in this panel without covering video tiles."
                        }),
                )
                .when(!captions_enabled, |col| {
                    let primary_hover = pal.primary_hover;
                    col.child(
                        div()
                            .id("huddle-drawer-captions-enable")
                            .cursor_pointer()
                            .px_3()
                            .py_1p5()
                            .rounded_lg()
                            .bg(pal.primary)
                            .hover(move |el| el.bg(primary_hover))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.primary_fg)
                            .child("Turn on live captions")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                (send_enable)(HuddleCommand::SetCaptions(true).into());
                                if this.fixtures.sample
                                    && let Some(dock) = this.huddle_state_entity()
                                {
                                    dock.update(cx, |d, cx| d.set_captions_local(true, cx));
                                }
                                cx.notify();
                            })),
                    )
                })
                .into_any_element()
        } else {
            struct CaptionTurn<'a> {
                uid: &'a slackless_core::types::UserId,
                lines: Vec<(usize, &'a str, bool)>,
            }
            let total = state.captions().len();
            let mut groups: Vec<CaptionTurn<'_>> = Vec::new();
            for (
                idx,
                CaptionLine {
                    user: uid,
                    text,
                    partial: is_partial,
                    ..
                },
            ) in state.captions().iter().enumerate()
            {
                if let Some(prev) = groups.last_mut()
                    && prev.uid == uid
                {
                    prev.lines.push((idx, text.as_str(), *is_partial));
                } else {
                    groups.push(CaptionTurn {
                        uid,
                        lines: vec![(idx, text.as_str(), *is_partial)],
                    });
                }
            }

            let mut turns = v_flex().w_full().min_w_0().p_3p5().gap_3();
            for CaptionTurn { uid, lines } in groups {
                let who = self.fixtures.user_name(uid).to_owned();
                let mut turn_body = v_flex().flex_1().min_w_0().gap_1().child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.drawer_muted)
                        .child(who),
                );
                for (idx, text, is_partial) in lines {
                    let is_latest = idx + 1 == total;
                    let text_color = if is_partial {
                        pal.drawer_muted
                    } else if is_latest {
                        pal.drawer_fg
                    } else {
                        pal.drawer_fg.opacity(0.82)
                    };
                    turn_body = turn_body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(text_color)
                            .when(is_partial, |el| el.italic())
                            .child(text.to_owned()),
                    );
                }
                turns = turns.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_start()
                        .gap_2p5()
                        .child(
                            div()
                                .flex_none()
                                .mt(px(2.))
                                .child(crate::avatars::user_chip(&self.fixtures, uid, 24.)),
                        )
                        .child(turn_body),
                );
            }
            div()
                .id("huddle-drawer-captions-scroll")
                .debug_selector(|| "huddle-drawer-captions-scroll".to_owned())
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scroll()
                .child(turns)
                .into_any_element()
        };

        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(
                h_flex()
                    .flex_none()
                    .h(px(46.))
                    .px_3p5()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(pal.drawer_border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().size(px(7.)).rounded_full().bg(if captions_enabled {
                                pal.success
                            } else {
                                pal.drawer_muted
                            }))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.drawer_fg)
                                    .child("Live captions"),
                            )
                            .when_some(latest_lang, |row, code| {
                                row.child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(pal.drawer_surface)
                                        .border_1()
                                        .border_color(pal.drawer_border)
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.drawer_muted)
                                        .child(code),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("huddle-drawer-captions-toggle")
                                    .cursor_pointer()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(pal.drawer_surface)
                                    .border_1()
                                    .border_color(pal.drawer_border)
                                    .hover(move |el| el.bg(hover))
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if captions_enabled {
                                        pal.drawer_fg
                                    } else {
                                        pal.link
                                    })
                                    .child(if captions_enabled { "Pause" } else { "Start" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let next = !captions_enabled;
                                        (send_toggle)(HuddleCommand::SetCaptions(next).into());
                                        if this.fixtures.sample
                                            && let Some(dock) = this.huddle_state_entity()
                                        {
                                            dock.update(cx, |d, cx| d.set_captions_local(next, cx));
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("huddle-drawer-captions-close")
                                    .size(px(26.))
                                    .rounded_md()
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(move |el| el.bg(hover))
                                    .child(
                                        Icon::new(IconName::X)
                                            .size(px(14.))
                                            .text_color(pal.drawer_muted),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.huddle_drawer = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(ts: &str, text: &str) -> Message {
        Message {
            ts: Ts::from(ts),
            text: text.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn should_scroll_huddle_thread_only_on_append_or_root_change() {
        let root_a = Ts::from("1700000000.000100");
        let root_b = Ts::from("1700000500.000100");
        let m1 = msg("1700000001.000100", "hello");
        let m2 = msg("1700000002.000100", "world");

        // Initial root discovery / root switch scrolls.
        assert!(should_scroll_huddle_thread(
            None,
            Some(&root_a),
            &[],
            std::slice::from_ref(&m1),
        ));
        assert!(should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_b),
            std::slice::from_ref(&m1),
            std::slice::from_ref(&m1),
        ));

        // First message or newer tail message appended scrolls.
        assert!(should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            &[],
            std::slice::from_ref(&m1),
        ));
        assert!(should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            std::slice::from_ref(&m1),
            &[m1.clone(), m2.clone()],
        ));

        // Identical snapshot (unrelated parent-channel update) must not scroll.
        assert!(!should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            &[m1.clone(), m2.clone()],
            &[m1.clone(), m2.clone()],
        ));

        // Edit or reaction on the last message (same ts) must not scroll.
        let mut edited = m2.clone();
        edited.text = "world (edited)".to_owned();
        assert!(!should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            &[m1.clone(), m2.clone()],
            &[m1.clone(), edited],
        ));

        // Deleting the last message or an earlier message must not scroll.
        assert!(!should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            &[m1.clone(), m2.clone()],
            std::slice::from_ref(&m1),
        ));
        assert!(!should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            std::slice::from_ref(&m1),
            &[],
        ));
        assert!(!should_scroll_huddle_thread(
            Some(&root_a),
            Some(&root_a),
            &[m1, m2.clone()],
            std::slice::from_ref(&m2),
        ));
    }
}
