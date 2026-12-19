//! Global title bar, history navigation, search pill, and conversation header menus.

use super::super::*;
use super::chrome_icon;

impl App {
    /// The huddle button's chevron: Slack's huddle & third-party calling app menu
    /// (`F-COLLAB-078..085`, `F-COLLAB-092..094`).
    pub(in crate::app) fn huddle_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let link = self.huddle_link();
        let start = if self.huddle_here() {
            "Show huddle"
        } else {
            "Start huddle"
        };
        let is_live = self
            .ws
            .active_huddles
            .get(&self.channel)
            .is_some_and(|users| !users.is_empty());
        let chevron_color = if is_live {
            cx.theme().success
        } else {
            cx.theme().muted_foreground
        };
        Button::new("hdr-huddle-menu")
            .debug_selector(|| "hdr-huddle-menu".to_owned())
            .ghost()
            .with_size(Size::XSmall)
            .h(px(26.))
            .w(px(20.))
            .p_0()
            .rounded_none()
            .rounded_r_sm()
            .child(
                Icon::new(IconName::ChevronDown)
                    .text_color(chevron_color)
                    .size(px(12.)),
            )
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, cx| {
                let this_huddle = this.clone();
                let link = link.clone();
                menu = menu
                    .item(
                        PopupMenuItem::new(start)
                            .icon(IconName::Headphones)
                            .on_click(move |_, window, cx| {
                                let _ =
                                    this_huddle.update(cx, |app, cx| app.start_huddle(window, cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Copy huddle link")
                            .icon(IconName::Link)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(link.clone()))
                            }),
                    );
                let calling_apps = this
                    .upgrade()
                    .map(|app| app.read(cx).calling_apps())
                    .unwrap_or_default();
                if !calling_apps.is_empty() {
                    menu = menu.separator().label("Calling apps");
                    for calling_app in &calling_apps {
                        let app_v = calling_app.clone();
                        let this_v = this.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("Start {} call", calling_app.name))
                                .icon(IconName::Video)
                                .on_click(move |_, window, cx| {
                                    let _ = this_v.update(cx, |app, cx| {
                                        app.launch_calling_app(
                                            &app_v,
                                            slackless_core::domain::calling::CallMode::Video,
                                            "",
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        );
                        if calling_app.supports_audio_only {
                            let app_a = calling_app.clone();
                            let this_a = this.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("{} audio call", calling_app.name))
                                    .icon(IconName::Phone)
                                    .on_click(move |_, window, cx| {
                                        let _ = this_a.update(cx, |app, cx| {
                                            app.launch_calling_app(
                                                &app_a,
                                                slackless_core::domain::calling::CallMode::Audio,
                                                "",
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            );
                        }
                    }
                    let this_dialog = this.clone();
                    menu = menu.separator().item(
                        PopupMenuItem::new("More calling options\u{2026}")
                            .icon(IconName::PhoneCall)
                            .on_click(move |_, window, cx| {
                                let _ = this_dialog.update(cx, |app, cx| {
                                    app.open_calling_app_dialog(window, cx);
                                });
                            }),
                    );
                }
                menu
            })
    }

    /// The header bell: Slack's "Notify you about…" menu for this conversation, checked at
    /// its current level; the icon is a crossed-out bell while muted.
    pub(in crate::app) fn notify_menu(
        &self,
        conversation: Option<&Conversation>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let channel = conversation.map(|c| c.id.clone());
        let level = channel
            .as_ref()
            .and_then(|c| self.fixtures.notify_levels.get(c).copied())
            .unwrap_or(NotifyLevel::Everything);
        let icon = if level == NotifyLevel::Muted {
            IconName::BellOff
        } else {
            IconName::Bell
        };
        Button::new("hdr-bell")
            .debug_selector(|| "hdr-bell".to_owned())
            .ghost()
            .with_size(Size::Small)
            .icon(icon)
            .disabled(channel.is_none())
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                menu = menu.label("Notify you about…");
                for (choice, label) in [
                    (NotifyLevel::Everything, "All new posts"),
                    (NotifyLevel::Mentions, "Just mentions"),
                    (NotifyLevel::Muted, "Mute and hide"),
                ] {
                    let (this, channel) = (this.clone(), channel.clone());
                    menu = menu.item(PopupMenuItem::new(label).checked(choice == level).on_click(
                        move |_, _, cx| {
                            let Some(channel) = channel.clone() else {
                                return;
                            };
                            let _ = this.update(cx, |app, _| {
                                app.bridge.send(ChannelCommand::SetNotifyLevel {
                                    channel,
                                    level: choice,
                                })
                            });
                        },
                    ));
                }
                menu
            })
    }

    /// The header's ⋮ menu: what slackless can do for this conversation (Slack's menu minus
    /// the workflow, template, split-view and window items it has no backend for).
    pub(in crate::app) fn conversation_menu(
        &self,
        conversation: Option<&Conversation>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let channel = conversation.map(|c| c.id.clone());
        let channel_name = conversation
            .filter(|c| {
                matches!(
                    c.kind(),
                    ConversationKind::PublicChannel | ConversationKind::PrivateChannel
                )
            })
            .and_then(|c| c.name.as_deref())
            .map(|name| format!("#{name}"));
        let can_leave = can_leave_channel(conversation);
        let peer = conversation
            .filter(|c| c.kind() == ConversationKind::Im)
            .and_then(|c| c.user.clone());
        let mpim_channel = conversation
            .filter(|c| c.kind() == ConversationKind::Mpim)
            .map(|c| c.id.clone());
        let link = channel.as_ref().map(|id| self.conversation_link(id));
        Button::new("hdr-more")
            .debug_selector(|| "hdr-more".to_owned())
            .ghost()
            .with_size(Size::Small)
            .icon(IconName::EllipsisVertical)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                if let Some(user) = peer.clone() {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new("View full profile")
                            .icon(IconName::CircleUser)
                            .on_click(move |_, _, cx| {
                                let _ =
                                    this.update(cx, |app, cx| app.open_profile(user.clone(), cx));
                            }),
                    );
                }
                if let Some(mpim_ch) = mpim_channel.clone() {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new("View members")
                            .icon(IconName::Users)
                            .on_click(move |_, window, cx| {
                                let _ = this.update(cx, |app, cx| {
                                    app.open_channel_details(
                                        &mpim_ch,
                                        channel_details::DetailsTab::Members,
                                        window,
                                        cx,
                                    );
                                });
                            }),
                    );
                }
                if let Some(link) = link.clone() {
                    let label = if channel_name.is_some() {
                        "Copy link to channel"
                    } else {
                        "Copy link to conversation"
                    };
                    menu = menu.item(PopupMenuItem::new(label).icon(IconName::Link).on_click(
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(link.clone()))
                        },
                    ));
                }
                if let Some(name) = channel_name.clone() {
                    menu = menu.item(
                        PopupMenuItem::new("Copy channel name")
                            .icon(IconName::Copy)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))
                            }),
                    );
                }
                if let Some(ch_id) = channel.clone() {
                    let this_sum = this.clone();
                    let this_md = this.clone();
                    let this_json = this.clone();
                    let this_bf = this.clone();
                    let this_storage = this.clone();
                    let ch_bf = ch_id.clone();
                    menu = menu
                        .separator()
                        .item(
                            PopupMenuItem::new("Summarize channel")
                                .icon(IconName::Sparkles)
                                .on_click(move |_, window, cx| {
                                    let _ = this_sum.update(cx, |app, cx| {
                                        app.open_summary_for_channel(window, cx);
                                    });
                                }),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new("Backfill channel history")
                                .icon(IconName::RotateCcw)
                                .on_click(move |_, window, cx| {
                                    let _ = this_bf.update(cx, |app, cx| {
                                        app.start_channel_backfill(ch_bf.clone(), window, cx);
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Archive & storage\u{2026}")
                                .icon(IconName::HardDrive)
                                .on_click(move |_, window, cx| {
                                    let _ = this_storage.update(cx, |app, cx| {
                                        app.open_storage_dialog(window, cx);
                                    });
                                }),
                        )
                        .separator()
                        .item(
                            PopupMenuItem::new("Export transcript (Markdown…)")
                                .icon(IconName::Download)
                                .on_click(move |_, window, cx| {
                                    let _ = this_md.update(cx, |app, cx| {
                                        app.export_conversation_transcript(true, window, cx)
                                    });
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Export transcript (JSON…)")
                                .icon(IconName::FileCode)
                                .on_click(move |_, window, cx| {
                                    let _ = this_json.update(cx, |app, cx| {
                                        app.export_conversation_transcript(false, window, cx)
                                    });
                                }),
                        );
                }
                if can_leave && let (Some(_), Some(channel)) = (&channel_name, channel.clone()) {
                    let this = this.clone();
                    menu = menu.separator().item(
                        PopupMenuItem::new("Leave channel")
                            .icon(IconName::LogOut)
                            .on_click(move |_, window, cx| {
                                let _ = this
                                    .update(cx, |app, cx| app.leave(channel.clone(), window, cx));
                            }),
                    );
                }
                menu
            })
    }

    /// The global bar (gpui-kit `TitleBar`): history navigation on the left, the wide
    /// centered search pill, and the workspace chip, theme toggle and help on the right —
    /// the reference screenshot's top row.
    pub(in crate::app) fn global_bar(&mut self, cx: &mut Context<Self>) -> TitleBar {
        // The top bar sits directly over `title_bar` chrome (which may be dark-tinted even in
        // Light mode under Aubergine/Jade/Clementine/etc. or Darker sidebars), so all icons,
        // text, and translucent pill washes derive from `sidebar_foreground`.
        let chrome_fg = cx.theme().sidebar_foreground;
        let chrome_muted = chrome_fg.opacity(0.75);
        let pill = chrome_fg.opacity(0.14);
        let chrome_hover = chrome_fg.opacity(0.12);

        let this = cx.entity().downgrade();
        let recent = self.recent_entries();
        let nav = h_flex()
            .debug_selector(|| "top-bar-nav".to_owned())
            .flex_none()
            .items_center()
            .gap_1()
            .text_color(chrome_fg)
            .child(
                Button::new("nav-back")
                    .ghost()
                    .with_size(Size::Small)
                    .icon(Icon::new(IconName::ArrowLeft).text_color(chrome_muted))
                    .tooltip("Back")
                    .disabled(self.back.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.go_back(window, cx))),
            )
            .child(
                Button::new("nav-forward")
                    .ghost()
                    .with_size(Size::Small)
                    .icon(Icon::new(IconName::ArrowRight).text_color(chrome_muted))
                    .tooltip("Forward")
                    .disabled(self.forward.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.go_forward(window, cx))),
            )
            .child(
                Button::new("nav-history")
                    .ghost()
                    .with_size(Size::Small)
                    .icon(Icon::new(IconName::Clock).text_color(chrome_muted))
                    .tooltip("History")
                    .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                        menu = menu.label("Recent");
                        for (id, label, icon) in &recent {
                            let (this, id) = (this.clone(), id.clone());
                            menu =
                                menu.item(PopupMenuItem::new(label.clone()).icon(*icon).on_click(
                                    move |_, _, cx| {
                                        let _ =
                                            this.update(cx, |app, cx| app.select(id.clone(), cx));
                                    },
                                ));
                        }
                        menu
                    }),
            );

        // The dropdown hangs under the pill: capture its window bounds as it paints
        // (stored only, never notified — the panel's rows are computed on open and query
        // change, never per frame).
        let menu = self.search_menu.downgrade();
        let search_pill = div()
            .debug_selector(|| "top-bar-search-pill".to_owned())
            .flex_shrink_1()
            .w(px(820.))
            .min_w(px(120.))
            .overflow_hidden()
            .on_children_prepainted(move |children, _, cx| {
                if let Some(bounds) = children.first() {
                    let _ = menu.update(cx, |menu, _| menu.set_pill_bounds(*bounds));
                }
            })
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .h(px(26.))
                    .items_center()
                    .gap_2()
                    .px_2()
                    .rounded(px(6.))
                    .bg(pill)
                    .text_color(chrome_fg)
                    // Like Slack, a click anywhere on the pill focuses search (and never
                    // drags the window, as the rest of the title bar does) and opens the
                    // dropdown under it.
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            window.prevent_default();
                            this.search.read(cx).focus_handle(cx).focus(window, cx);
                            this.open_search_menu(cx);
                        }),
                    )
                    .child(
                        Icon::new(IconName::Search)
                            .flex_none()
                            .text_color(chrome_muted)
                            .size(px(14.)),
                    )
                    .child(
                        // While the dropdown is open the field renders inside the panel;
                        // when closed, show the query or placeholder directly in chrome colors so
                        // Light mode + tinted dark chrome never shows low-contrast dark placeholder text.
                        {
                            let current = self.search.read(cx).value().to_string();
                            let empty = current.is_empty();
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .text_color(if empty { chrome_muted } else { chrome_fg })
                                .when(!self.search_menu_open, |field| {
                                    field.child(if empty {
                                        SEARCH_PLACEHOLDER.to_owned()
                                    } else {
                                        current
                                    })
                                })
                        },
                    ),
            );

        // Slack's top-right status button: the status emoji (a plain face while none is set)
        // and a chevron, opening the status picker. The avatar lives at the rail's foot.
        let status_art = match self.ws.self_state.status.as_ref() {
            Some(status) => status.resolve_emoji(&self.fixtures).element(px(14.)),
            None => div().text_sm().child("\u{1F642}").into_any_element(),
        };
        let status_button = h_flex()
            .id("status-button")
            .flex_none()
            .items_center()
            .gap_1()
            .px_1p5()
            .h(px(26.))
            .rounded(px(6.))
            .border_1()
            .border_color(chrome_fg.opacity(0.14))
            .bg(chrome_fg.opacity(0.06))
            .cursor_pointer()
            .hover(move |el| el.bg(chrome_hover))
            .child(status_art)
            .child(
                Icon::new(IconName::ChevronDown)
                    .text_color(chrome_muted)
                    .size(px(12.)),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_status_picker(window, cx)));

        let stealth_active = self.preferences.read(cx).settings().stealth_mode;
        let stealth_pill = stealth_active.then(|| {
            let warn = cx.theme().warning;
            h_flex()
                .id("stealth-mode-pill")
                .debug_selector(|| "stealth-mode-pill".to_owned())
                .flex_none()
                .items_center()
                .gap_1()
                .px_2()
                .h(px(24.))
                .rounded_full()
                .border_1()
                .border_color(warn.opacity(0.5))
                .bg(warn.opacity(0.18))
                .cursor_pointer()
                .hover(move |el| el.bg(warn.opacity(0.28)))
                .tooltip(|window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(
                        "Stealth mode active: typing, read receipts & active presence suppressed. Click to turn off.",
                    )
                    .build(window, cx)
                })
                .child(Icon::new(IconName::Eye).text_color(warn).size(px(12.)))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(chrome_fg)
                        .child("Stealth"),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.preferences.update(cx, |prefs, cx| {
                        prefs.set_stealth_mode(false, cx);
                    });
                    this.apply_preferences(window, cx);
                    notify(
                        "Stealth mode off",
                        "Typing indicators, read receipts, and active presence resumed.",
                        window,
                        cx,
                    );
                }))
        });

        let outbox_badge = crate::outbox::top_bar_outbox_badge(
            &self.ws.outbox,
            &self.fixtures,
            chrome_fg,
            crate::outbox::TopBarOutboxActions {
                on_flush: {
                    let this = cx.weak_entity();
                    Rc::new(move |_window, cx| {
                        let _ = this.update(cx, |app, _| {
                            app.bridge.send(MessagingCommand::FlushOutbox);
                        });
                    })
                },
                on_open: {
                    let this = cx.weak_entity();
                    Rc::new(move |channel, thread_ts, _window, cx| {
                        let _ = this.update(cx, |app, cx| {
                            app.select(channel.clone(), cx);
                            if let Some(root_ts) = thread_ts {
                                app.open_thread(channel, root_ts, cx);
                            }
                        });
                    })
                },
                on_retry: {
                    let this = cx.weak_entity();
                    Rc::new(move |id, _window, cx| {
                        let _ = this.update(cx, |app, _| {
                            app.bridge.send(MessagingCommand::RetryOutboxItem(id));
                        });
                    })
                },
                on_discard: {
                    let this = cx.weak_entity();
                    Rc::new(move |id, _window, cx| {
                        let _ = this.update(cx, |app, _| {
                            app.bridge.send(MessagingCommand::DiscardOutboxItem(id));
                        });
                    })
                },
            },
            cx,
        );

        let rail_toggle = chrome_icon(
            "toggle-workspace-rail",
            IconName::PanelLeft,
            chrome_muted,
            chrome_hover,
        )
        .tooltip(|window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(if cfg!(target_os = "macos") {
                "Toggle workspace switcher (\u{2318}\u{21E7}S)"
            } else {
                "Toggle workspace switcher (Ctrl+Shift+S)"
            })
            .build(window, cx)
        })
        .on_click(cx.listener(|this, _, window, cx| this.toggle_workspace_rail(window, cx)));

        let right_controls = h_flex()
            .debug_selector(|| "top-bar-right-controls".to_owned())
            .flex_none()
            .items_center()
            .gap_1()
            .children(outbox_badge)
            .children(stealth_pill)
            .child(status_button)
            .child(
                chrome_icon(
                    "help",
                    IconName::CircleQuestionMark,
                    chrome_muted,
                    chrome_hover,
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_shortcuts(window, cx))),
            );

        // Slack's 40px top bar: workspace-rail toggle next to the traffic lights, the history
        // arrows hugging the left of a search pill centred in the window, and the right-side
        // badges/status/help pinned to the right edge inside their own flex slot so `search_pill`
        // shrinks cleanly on narrow windows instead of colliding with controls.
        TitleBar::new()
            .h(px(40.))
            .bg(gpui_kit::gpui::transparent_black())
            .border_b_0()
            .child(
                // `TitleBar`'s internal `#bar` has default `min-width: auto` / `overflow: visible`.
                // Giving this row an explicit `px(0.)` flex-basis (definite even when `#bar` is
                // measured under `min-content`) + `overflow_hidden()` keeps `#bar`'s intrinsic
                // minimum width at its padding instead of inflating to `search_pill`'s 820px width
                // and pushing `right_controls` off-screen on narrow windows.
                h_flex()
                    .flex_1()
                    .flex_basis(px(0.))
                    .min_w_0()
                    .overflow_hidden()
                    .h_full()
                    .items_center()
                    .pl_1()
                    .pr_2()
                    .child(
                        h_flex()
                            .debug_selector(|| "top-bar-left-slot".to_owned())
                            .flex_1()
                            .h_full()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .pr_2()
                            .child(rail_toggle)
                            .child(nav),
                    )
                    .child(search_pill)
                    .child(
                        h_flex()
                            .debug_selector(|| "top-bar-right-slot".to_owned())
                            .flex_1()
                            .h_full()
                            .items_center()
                            .justify_end()
                            .pl_2()
                            .child(right_controls),
                    ),
            )
    }
}

/// Whether the conversation header's `⋮` menu should offer `"Leave channel"`.
pub(in crate::app) fn can_leave_channel(conversation: Option<&Conversation>) -> bool {
    conversation.is_some_and(|c| c.is_member && !c.is_general && !c.is_archived)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui_kit::base::Root;
    use gpui_kit::gpui::size;
    use slackless_core::store::{OutboxItem, OutboxKind, OutboxStatus};
    use slackless_core::types::TeamId;

    use super::*;

    #[::gpui::test]
    fn top_bar_right_controls_do_not_overlap_search_pill_on_narrow_windows(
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
                Arc::new(crate::fixtures::load()),
                CoreBridge::offline(),
                window,
                cx,
            );
            *slot_in.borrow_mut() = Some(app.clone());
            Root::new(app, window, cx)
        });
        let app = slot.borrow_mut().take().expect("App");
        vcx.run_until_parked();

        // Enable both optional top-bar badges (outbox + stealth) so right_controls is at maximum width.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.preferences
                    .update(cx, |prefs, cx| prefs.set_stealth_mode(true, cx));
                let ch = a.channel.clone();
                a.ws.outbox = vec![OutboxItem {
                    id: 1,
                    workspace_id: TeamId::from("T0SAMPLE"),
                    channel_id: ch,
                    thread_ts: None,
                    kind: OutboxKind::Message,
                    payload_json: r#"{"text":"queued message"}"#.to_owned(),
                    status: OutboxStatus::Pending,
                    attempts: 0,
                    last_error: None,
                    created_at: 1_700_000_000,
                    updated_at: 1_700_000_000,
                }];
                cx.notify();
            });
        });

        // Narrow widths: search_pill must shrink cleanly without overlapping nav or right_controls.
        for width in [720., 900.] {
            vcx.simulate_resize(size(px(width), px(640.)));
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let nav = vcx.debug_bounds("top-bar-nav").expect("top-bar-nav bounds");
            let pill = vcx
                .debug_bounds("top-bar-search-pill")
                .expect("top-bar-search-pill bounds");
            let right = vcx
                .debug_bounds("top-bar-right-controls")
                .expect("top-bar-right-controls bounds");
            let stealth = vcx
                .debug_bounds("stealth-mode-pill")
                .expect("stealth-mode-pill bounds");

            assert!(
                pill.size.width >= px(120.),
                "search_pill must respect its minimum width at {width}px: {pill:?}"
            );
            assert!(
                nav.right() <= pill.left() + px(0.5),
                "nav must not overlap search_pill at {width}px (nav={nav:?}, pill={pill:?})"
            );
            assert!(
                pill.right() <= right.left() + px(0.5),
                "search_pill must not overlap right controls at {width}px (pill={pill:?}, right={right:?})"
            );
            assert!(
                pill.right() <= stealth.left() + px(0.5),
                "search_pill must not overlap stealth pill at {width}px (pill={pill:?}, stealth={stealth:?})"
            );
            assert!(
                right.right() <= px(width) + px(1.),
                "right controls must stay inside the {width}px viewport (right={right:?})"
            );
        }

        // Wide width with all optional right-side badges active: `search_pill` reaches 820px
        // without overflowing or colliding, and centers once both flex slots fit comfortably.
        vcx.simulate_resize(size(px(1440.), px(800.)));
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let nav = vcx.debug_bounds("top-bar-nav").expect("top-bar-nav bounds");
        let pill = vcx
            .debug_bounds("top-bar-search-pill")
            .expect("top-bar-search-pill bounds");
        let right = vcx
            .debug_bounds("top-bar-right-controls")
            .expect("top-bar-right-controls bounds");
        assert!(
            (pill.size.width - px(820.)).abs() <= px(1.),
            "search_pill should reach 820px on 1440px windows: {pill:?}"
        );
        assert!(
            nav.right() <= pill.left() + px(0.5),
            "nav must not overlap search_pill at 1440px (nav={nav:?}, pill={pill:?})"
        );
        assert!(
            pill.right() <= right.left() + px(0.5),
            "search_pill must not overlap right controls at 1440px (pill={pill:?}, right={right:?})"
        );
        assert!(
            right.right() <= px(1440.) + px(1.),
            "right controls must stay inside the 1440px viewport (right={right:?})"
        );

        vcx.simulate_resize(size(px(1600.), px(800.)));
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let left_slot = vcx
            .debug_bounds("top-bar-left-slot")
            .expect("top-bar-left-slot bounds");
        let pill = vcx
            .debug_bounds("top-bar-search-pill")
            .expect("top-bar-search-pill bounds");
        let right_slot = vcx
            .debug_bounds("top-bar-right-slot")
            .expect("top-bar-right-slot bounds");
        assert!(
            (pill.size.width - px(820.)).abs() <= px(1.),
            "search_pill should reach 820px on 1600px windows: {pill:?}"
        );
        assert!(
            (left_slot.size.width - right_slot.size.width).abs() <= px(2.),
            "search_pill should stay centered between left and right flex slots on wide windows (left={left_slot:?}, right={right_slot:?})"
        );

        // Standard 1440px chrome (without optional outbox/stealth badges): centered at 820px.
        vcx.update(|_, cx| {
            app.update(cx, |a, cx| {
                a.preferences
                    .update(cx, |prefs, cx| prefs.set_stealth_mode(false, cx));
                a.ws.outbox.clear();
                cx.notify();
            });
        });
        vcx.simulate_resize(size(px(1440.), px(800.)));
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let left_slot = vcx
            .debug_bounds("top-bar-left-slot")
            .expect("top-bar-left-slot bounds");
        let pill = vcx
            .debug_bounds("top-bar-search-pill")
            .expect("top-bar-search-pill bounds");
        let right_slot = vcx
            .debug_bounds("top-bar-right-slot")
            .expect("top-bar-right-slot bounds");
        assert!(
            (pill.size.width - px(820.)).abs() <= px(1.),
            "search_pill should reach 820px on standard 1440px windows: {pill:?}"
        );
        assert!(
            (left_slot.size.width - right_slot.size.width).abs() <= px(2.),
            "search_pill should stay centered between left and right flex slots on standard 1440px windows (left={left_slot:?}, right={right_slot:?})"
        );
    }
}
