//! Window chrome, overlay layers, and per-kind body renderers (`Conversation`, `Thread`,
//! `Activity`, `Later`, `Canvas`, `Files`) for popped-out secondary GPUI windows.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::TitleBar;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, AnyElement, App, Context, Edges, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, anchored, deferred, div, list, px,
};
use slackless_core::types::ChannelId;
use slackless_core::{CollabCommand, WorkspaceCommand};

use crate::actions::{self, ActionHandler, ActionSet, MenuOrigin};
use crate::messages::{
    LinkHandler, message_row_in_thread_cached, message_row_linked_cached_with_kit, reply_bar,
};

use super::{JumpHandler, PopoutKind, PopoutRow, PopoutWindow};

impl PopoutWindow {
    pub(super) fn render_overlays(
        &self,
        root: gpui_kit::gpui::Stateful<gpui_kit::gpui::Div>,
        viewer_top: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let picker_overlay = self
            .picker
            .as_ref()
            .map(|(_, pos)| *pos)
            .zip(self.emoji_picker.clone());
        root.when_some(picker_overlay, |root, (pos, emoji_picker)| {
            let viewport = window.viewport_size();
            let anchor = match (pos.y > viewport.height / 2., pos.x > viewport.width / 2.) {
                (true, true) => Anchor::BottomRight,
                (true, false) => Anchor::BottomLeft,
                (false, true) => Anchor::TopRight,
                (false, false) => Anchor::TopLeft,
            };
            root.child(
                div()
                    .id("popout-picker-backdrop")
                    .debug_selector(|| "popout-picker-backdrop".to_owned())
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .absolute()
                    .inset_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.close_picker(window, cx);
                        }),
                    ),
            )
            .child(deferred(
                anchored()
                    .position(pos)
                    .anchor(anchor)
                    .snap_to_window_with_margin(Edges::all(px(8.)))
                    .child(
                        div()
                            .id("popout-picker-overlay")
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_scroll(|_, _, cx| cx.stop_propagation())
                            .child(emoji_picker),
                    ),
            ))
        })
        .when_some(self.image_viewer.clone(), |root, viewer| {
            root.child(
                div()
                    .id("popout-image-viewer-overlay")
                    .occlude()
                    .on_scroll(|_, _, cx| cx.stop_propagation())
                    .absolute()
                    .top(viewer_top)
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .child(viewer),
            )
        })
    }

    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (bg, border, muted, fg) = (
            theme.background,
            theme.border,
            theme.muted_foreground,
            theme.foreground,
        );
        let kind_label = match &self.kind {
            PopoutKind::Conversation { .. } => "Conversation",
            PopoutKind::Thread { .. } => "Thread",
            PopoutKind::Activity { .. } => "Activity · Live",
            PopoutKind::Later { .. } => "Later · Live",
            PopoutKind::Canvas { .. } => "Canvas",
            PopoutKind::Files { .. } => "Files · Live",
            PopoutKind::Huddle { .. } => "Huddle · Live",
        };
        TitleBar::new()
            .h(px(40.))
            .bg(bg)
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pr_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(fg)
                                    .child(self.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(kind_label),
                            ),
                    )
                    .child(
                        Button::new("popout-refresh")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.reload_from_store(cx))),
                    ),
            )
    }

    pub(super) fn render_messages_body(
        &mut self,
        links: LinkHandler,
        cx: &mut Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let prefs = crate::preferences::display_prefs(cx);
        self.ensure_rows_synced(prefs.show_deleted_messages);
        self.quick_reactions = Rc::new(crate::preferences::active_quick_reactions(
            &self.fixtures.quick_reactions,
            cx,
        ));
        self.active_links = Some(links);
        v_flex()
            .id("popout-messages")
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
            .child(
                list(
                    self.list_state.clone(),
                    cx.processor(|this, ix, window, cx| this.render_message_row(ix, window, cx)),
                )
                .flex_1()
                .min_h_0()
                .w_full()
                .py_3(),
            )
    }

    fn render_message_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let (channel, on_jump, is_conversation) = match &self.kind {
            PopoutKind::Conversation { channel, on_jump } => {
                (channel.clone(), on_jump.clone(), true)
            }
            PopoutKind::Thread {
                channel, on_jump, ..
            } => (channel.clone(), on_jump.clone(), false),
            _ => return div().into_any_element(),
        };
        let theme = cx.theme();
        let (bg, ring, hover_bg, saved_bg, muted) = (
            theme.background,
            theme.ring,
            theme.secondary.opacity(0.5),
            theme.warning.opacity(0.08),
            theme.muted_foreground,
        );
        let prefs = crate::preferences::display_prefs(cx);
        let view = cx.entity();

        match row {
            PopoutRow::Edit { index, ts } => {
                let Some(edit_input) = self
                    .editing
                    .as_ref()
                    .filter(|(_, edit_ts, _, _)| *edit_ts == ts)
                    .map(|(_, _, input, _)| input.clone())
                else {
                    return div().into_any_element();
                };
                div()
                    .pb_1()
                    .child(
                        v_flex()
                            .id(SharedString::from(format!("popout-edit-{index}")))
                            .mx_4()
                            .my_1()
                            .p_2p5()
                            .gap_2()
                            .rounded_md()
                            .border_1()
                            .border_color(ring)
                            .bg(bg)
                            .child(Textarea::new(&edit_input).appearance(false).bordered(false))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .justify_end()
                                    .child(
                                        Button::new("popout-edit-cancel")
                                            .debug_selector(|| "popout-edit-cancel".to_owned())
                                            .outline()
                                            .with_size(Size::XSmall)
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cancel_edit(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("popout-edit-save")
                                            .debug_selector(|| "popout-edit-save".to_owned())
                                            .primary()
                                            .with_size(Size::XSmall)
                                            .label("Save Changes")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.save_edit(Some(window), cx);
                                            })),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            PopoutRow::DeletedCollapsed { index, ts } => {
                let Some(msg) = self.messages.get(index).filter(|m| m.ts == ts) else {
                    return div().into_any_element();
                };
                let popout = view.downgrade();
                let toggle_ts = msg.ts.clone();
                let on_toggle = Rc::new(move |_: &mut Window, cx: &mut App| {
                    let _ = popout.update(cx, |win, cx| win.toggle_deleted(&toggle_ts, cx));
                });
                let author = crate::messages::author_name_with(
                    msg,
                    &self.fixtures,
                    prefs.display_names_only,
                );
                let stamp = crate::messages::format_clock_with(&msg.ts, prefs.clock_24h);
                let gutter = if prefs.compact { 28. } else { 36. };
                let sel_ts = msg.ts.clone();
                div()
                    .pb_1()
                    .child(
                        crate::messages::deleted_row(
                            crate::messages::DeletedRow {
                                key: format!("popout-deleted-collapsed-{}", msg.ts.as_str()),
                                author,
                                stamp,
                                gutter,
                                on_toggle,
                            },
                            cx,
                        )
                        .px_4()
                        .debug_selector(move || {
                            format!("popout-deleted-collapsed-{}", sel_ts.as_str())
                        }),
                    )
                    .into_any_element()
            }
            PopoutRow::Message {
                index,
                ts,
                grouped,
                deleted_expanded,
            } => {
                let Some(msg) = self.messages.get(index).filter(|m| m.ts == ts) else {
                    return div().into_any_element();
                };
                let msg_group = SharedString::from(format!("popout-msg-{index}"));
                let key = format!("popout-row-{}", msg.ts.as_str());
                let grouped_arg = grouped.then(|| msg_group.clone());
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
                    reply: is_conversation,
                    saved: is_saved,
                    pinned: msg.pinned_to.contains(&channel),
                    in_thread: !is_conversation
                        && matches!(&self.kind, PopoutKind::Thread { thread_ts, .. } if msg.ts != *thread_ts),
                };
                if crate::blockkit::needs_prepare_inputs(msg) {
                    crate::blockkit::prepare_inputs(&self.kit, msg, window, cx);
                }
                let rc_msg = self.cached_message_rc(msg);
                let hooks = self.block_kit_hooks();
                let row_body = if is_conversation {
                    message_row_linked_cached_with_kit(
                        &self.fixtures,
                        Some(&channel),
                        &rc_msg,
                        &self.body_cache,
                        Some(&handler),
                        self.active_links.as_ref(),
                        grouped_arg,
                        hooks,
                        cx,
                    )
                } else {
                    message_row_in_thread_cached(
                        &self.fixtures,
                        Some(&channel),
                        &rc_msg,
                        &self.body_cache,
                        hooks.kit,
                        Some(&handler),
                        self.active_links.as_ref(),
                        hooks.on_suggest,
                        hooks.on_workflow_details,
                        hooks.on_call_refresh,
                        grouped_arg,
                        cx,
                    )
                };
                let row_body = if deleted_expanded {
                    let popout = view.downgrade();
                    let toggle_ts = msg.ts.clone();
                    let on_toggle = Rc::new(move |_: &mut Window, cx: &mut App| {
                        let _ = popout.update(cx, |win, cx| win.toggle_deleted(&toggle_ts, cx));
                    });
                    let text_inset = if prefs.compact { 36. } else { 48. };
                    let sel_ts = msg.ts.clone();
                    v_flex()
                        .min_w_0()
                        .debug_selector(move || format!("popout-deleted-{}", sel_ts.as_str()))
                        .child(div().opacity(0.65).child(row_body))
                        .child(
                            h_flex()
                                .pl(px(text_inset))
                                .pt_0p5()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .child(div().italic().text_color(muted).child("deleted"))
                                .child(div().text_color(muted).child("\u{b7}"))
                                .child(crate::messages::deleted_hide(
                                    format!("popout-deleted-hide-{}", msg.ts.as_str()),
                                    on_toggle,
                                    cx,
                                )),
                        )
                } else {
                    row_body
                };
                let reply_bar_el = if is_conversation {
                    let ch = channel.clone();
                    let msg_ts = msg.ts.clone();
                    reply_bar(
                        &self.fixtures,
                        msg,
                        ("popout-thread-chip", index),
                        msg_group.clone(),
                        move |_, cx| on_jump(ch.clone(), Some(msg_ts.clone()), true, cx),
                        cx,
                    )
                    .map(|bar| div().pl(px(48.)).child(bar))
                } else {
                    None
                };
                let quick = Rc::clone(&self.quick_reactions);
                let hover_fixtures = self.fixtures.clone();
                let menu_handler = handler.clone();
                let row_key = key.clone();
                let keep_inside = ix == 0;
                let item =
                    actions::HoverOverlay::new(SharedString::from(key), move |hover, _, cx| {
                        let revealed = hover.revealed(cx);
                        v_flex()
                            .id(SharedString::from(row_key.clone()))
                            .group(msg_group)
                            .relative()
                            .px_4()
                            .py_0p5()
                            .when(is_saved, |row| {
                                row.bg(saved_bg).child(actions::saved_banner(cx))
                            })
                            .when(!is_saved && revealed, |row| row.bg(hover_bg))
                            .child(row_body)
                            .children(reply_bar_el)
                            .when(revealed, |row| {
                                row.child(
                                    actions::hover_toolbar(
                                        &row_key,
                                        quick.as_slice(),
                                        &hover_fixtures,
                                        set,
                                        &handler,
                                        &hover,
                                        cx,
                                    )
                                    .when(keep_inside, |bar| bar.top(px(3.))),
                                )
                            })
                            .on_hover(hover.host_on_hover())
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
                div().pb_1().child(item).into_any_element()
            }
        }
    }

    pub(super) fn render_activity_body(
        &self,
        on_jump: JumpHandler,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let theme = cx.theme();
        let (bg, border, muted, accent) = (
            theme.background,
            theme.border,
            theme.muted_foreground,
            theme.accent,
        );
        let mut list = v_flex()
            .id("popout-activity")
            .flex_1()
            .min_h_0()
            .px_4()
            .py_3()
            .gap_2()
            .overflow_y_scroll();
        if self.activity_rows.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .text_sm()
                    .text_color(muted)
                    .child("No activity items."),
            );
        } else {
            list = list.children(self.activity_rows.iter().enumerate().map(|(ix, item)| {
                let jump = on_jump.clone();
                let channel = item.channel.clone();
                let thread_ts = item.thread_ts.clone();
                let is_thread = thread_ts.is_some();
                v_flex()
                    .id(SharedString::from(format!("popout-act-{ix}")))
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(if item.unread { accent.opacity(0.2) } else { bg })
                    .cursor_pointer()
                    .hover(|el| el.bg(accent.opacity(0.28)))
                    .on_click(move |_, _, cx| {
                        jump(channel.clone(), thread_ts.clone(), is_thread, cx);
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(item.title.clone()),
                    )
                    .child(div().text_sm().child(item.body.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(item.context.clone()),
                    )
            }));
        }
        list
    }

    pub(super) fn render_later_body(
        &self,
        on_jump: JumpHandler,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let theme = cx.theme();
        let (border, muted, accent) = (theme.border, theme.muted_foreground, theme.accent);
        let mut list = v_flex()
            .id("popout-later")
            .flex_1()
            .min_h_0()
            .px_4()
            .py_3()
            .gap_2()
            .overflow_y_scroll();
        if self.later_items.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .text_sm()
                    .text_color(muted)
                    .child("No saved items."),
            );
        } else {
            list = list.children(self.later_items.iter().enumerate().map(|(ix, item)| {
                let jump = on_jump.clone();
                let channel = item.channel.clone();
                let ts = item.ts.clone();
                v_flex()
                    .id(SharedString::from(format!("popout-later-{ix}")))
                    .debug_selector(move || format!("popout-later-{ix}"))
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .cursor_pointer()
                    .hover(|el| el.bg(accent.opacity(0.22)))
                    .on_click(move |_, _, cx| {
                        jump(channel.clone(), Some(ts.clone()), false, cx);
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(item.author.clone()),
                            )
                            .child(div().text_xs().text_color(muted).child(item.label.clone())),
                    )
                    .child(div().text_sm().child(item.text.clone()))
            }));
        }
        list
    }

    pub(super) fn render_canvas_body(
        &self,
        doc: &crate::canvas::CanvasDoc,
        file_id: &Option<String>,
        channel: &Option<ChannelId>,
        open_browser_url: &Option<String>,
        on_jump: &JumpHandler,
        cx: &App,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let open_browser = open_browser_url.clone().map(|url| {
            Rc::new(move |_: &mut Window, cx: &mut App| cx.open_url(&url))
                as crate::canvas::OpenBrowserFn
        });
        let on_edit = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |op, _: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::EditCanvas {
                        file_id: fid.clone(),
                        op,
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasEditFn
        });
        let on_load_comments = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |_: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::LoadCanvasComments {
                        canvas_id: fid.clone(),
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasCommentsLoadFn
        });
        let on_post_comment = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |text, thread_ts, _: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::PostCanvasComment {
                        canvas_id: fid.clone(),
                        text,
                        thread_ts,
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasCommentPostFn
        });
        let on_resolve_comment = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |thread_ts, resolved, _: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::ResolveCanvasComment {
                        canvas_id: fid.clone(),
                        thread_ts,
                        resolved,
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasCommentResolveFn
        });
        let on_resolve_all_comments = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |_: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::ResolveAllCanvasComments {
                        canvas_id: fid.clone(),
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasCommentResolveAllFn
        });
        let on_set_access = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(
                move |req: crate::canvas::ShareAccessRequest, _: &mut Window, _: &mut App| {
                    (send)(
                        CollabCommand::SetCanvasAccess {
                            canvas_id: fid.clone(),
                            access_level: req.access_level,
                            channel_ids: req.channel_ids,
                            user_ids: req.user_ids,
                            post_permalink: req.post_permalink,
                        }
                        .into(),
                    );
                },
            ) as crate::canvas::CanvasAccessSetFn
        });
        let on_delete_access = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |channel_ids, user_ids, _: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::DeleteCanvasAccess {
                        canvas_id: fid.clone(),
                        channel_ids,
                        user_ids,
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasAccessDeleteFn
        });
        let on_delete_canvas = file_id.clone().map(|fid| {
            let send = self.send.clone();
            Rc::new(move |_: &mut Window, _: &mut App| {
                (send)(
                    CollabCommand::DeleteCanvas {
                        canvas_id: fid.clone(),
                    }
                    .into(),
                );
            }) as crate::canvas::CanvasDeleteFn
        });
        let channel_lookup = crate::canvas::channel_lookup_from_fixtures(self.fixtures.clone());
        let jump_ch = on_jump.clone();
        let on_open_channel: crate::canvas::CanvasOpenChannelFn =
            Rc::new(move |channel_id, _window, cx| {
                jump_ch(channel_id, None, false, cx);
            });
        let on_print_canvas: crate::canvas::CanvasExportFn =
            Rc::new(
                move |doc, window, cx| match crate::canvas::trigger_canvas_print(&doc) {
                    Ok(_) => actions::notify(
                        "Print canvas",
                        "Opened the print panel; its PDF menu saves a PDF.",
                        window,
                        cx,
                    ),
                    Err(err) => actions::notify("Print canvas", err, window, cx),
                },
            );
        let on_upload_file: crate::canvas::CanvasUploadFileFn = {
            let send = self.send.clone();
            let upload_channel = channel.clone();
            let is_live = file_id.is_some();
            Rc::new(move |on_done, window: &mut Window, cx: &mut App| {
                let rx = cx.prompt_for_paths(gpui_kit::gpui::PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: Some("Upload file to canvas".into()),
                });
                let send_u = send.clone();
                let ch_u = upload_channel.clone();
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
                            .and_then(|n| n.to_str())
                            .unwrap_or("attachment")
                            .to_owned();
                        // Check Slack's 1 GiB cap before reading so a huge file cannot OOM.
                        let bytes = if is_live {
                            let read_path = path.clone();
                            match cx
                                .background_executor()
                                .spawn(async move {
                                    let meta = std::fs::metadata(&read_path)?;
                                    if meta.len() > crate::composer::MAX_UPLOAD_BYTES {
                                        return Err(std::io::Error::new(
                                            std::io::ErrorKind::InvalidData,
                                            "File exceeds Slack's 1 GB upload limit.",
                                        ));
                                    }
                                    std::fs::read(&read_path)
                                })
                                .await
                            {
                                Ok(bytes) => Some(bytes).filter(|b| !b.is_empty()),
                                Err(err) => {
                                    let _ = cx.update(|window, cx| {
                                        actions::notify(
                                            "Could not read file",
                                            err.to_string(),
                                            window,
                                            cx,
                                        )
                                    });
                                    return;
                                }
                            }
                        } else {
                            None
                        };
                        let url = format!("file://{}", path.display());
                        let _ = cx.update(|window, cx| {
                            if let (Some(ch), Some(bytes)) = (ch_u.clone(), bytes) {
                                (send_u)(
                                    CollabCommand::UploadFiles {
                                        channel: ch,
                                        thread_ts: None,
                                        content: None,
                                        files: vec![slackless_core::api::UploadFile {
                                            filename: filename.clone(),
                                            bytes: bytes.into(),
                                        }],
                                        broadcast: false,
                                    }
                                    .into(),
                                );
                            }
                            on_done(
                                crate::canvas::UploadedCanvasFile {
                                    filename: filename.clone(),
                                    url,
                                },
                                window,
                                cx,
                            );
                            actions::notify(
                                "Inserted file",
                                format!("Added {filename} to canvas."),
                                window,
                                cx,
                            );
                        });
                    })
                    .detach();
            })
        };
        let user_lookup = crate::canvas::user_lookup_from_fixtures(self.fixtures.clone());
        let on_open_profile: crate::canvas::CanvasOpenProfileFn = {
            let fixtures = self.fixtures.clone();
            let send = self.send.clone();
            let is_live = file_id.is_some();
            Rc::new(move |user_id, window: &mut Window, cx: &mut App| {
                if is_live {
                    (send)(WorkspaceCommand::FetchUserProfile(user_id.clone()).into());
                }
                if let Some(team) = fixtures.own_team().filter(|t| !t.domain.is_empty()) {
                    cx.open_url(&format!(
                        "https://{}.slack.com/team/{}",
                        team.domain, user_id
                    ));
                } else {
                    let name = fixtures.user_name(&user_id).to_owned();
                    actions::notify("Profile", format!("User: {name}"), window, cx);
                }
            })
        };
        let on_open_embed: crate::canvas::CanvasOpenEmbedFn = {
            let fixtures = self.fixtures.clone();
            Rc::new(move |kind, fid, url, window: &mut Window, cx: &mut App| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                } else if let Some(team) = fixtures.own_team().filter(|t| !t.domain.is_empty())
                    && !fid.is_empty()
                {
                    let seg = match kind {
                        crate::canvas::CanvasEmbedKind::Canvas => "docs",
                        crate::canvas::CanvasEmbedKind::List => "lists",
                    };
                    cx.open_url(&format!(
                        "https://{}.slack.com/{seg}/{}/{fid}",
                        team.domain, team.id
                    ));
                } else {
                    actions::notify(
                        "Embedded link",
                        format!("Cannot open embedded item {fid}"),
                        window,
                        cx,
                    );
                }
            })
        };
        let on_open_media: crate::canvas::CanvasOpenMediaFn =
            Rc::new(move |url, _kind, window: &mut Window, cx: &mut App| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(&url);
                } else {
                    actions::notify(
                        "Media link",
                        format!("Cannot open unsupported media URL: {url}"),
                        window,
                        cx,
                    );
                }
            });
        let key = file_id.as_deref().unwrap_or("popout-canvas");
        crate::canvas::render_popout_canvas(
            key,
            doc,
            "",
            None,
            crate::canvas::CanvasActions {
                open_browser,
                on_edit,
                on_upload_file: Some(on_upload_file),
                canvas_url: open_browser_url.clone(),
                on_open_media: Some(on_open_media),
                user_lookup: Some(user_lookup),
                channel_lookup: Some(channel_lookup),
                on_open_profile: Some(on_open_profile),
                on_open_channel: Some(on_open_channel),
                on_open_embed: Some(on_open_embed),
                on_load_comments,
                on_post_comment,
                on_resolve_comment,
                on_resolve_all_comments,
                on_set_access,
                on_delete_access,
                on_delete_canvas,
                on_print_canvas: Some(on_print_canvas),
                ..Default::default()
            },
            file_id.is_none(),
            cx,
        )
    }

    pub(super) fn render_files_body(
        &self,
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let theme = cx.theme();
        let (border, muted, accent) = (theme.border, theme.muted_foreground, theme.accent);
        let mut list = v_flex()
            .id("popout-files")
            .flex_1()
            .min_h_0()
            .px_4()
            .py_3()
            .gap_2()
            .overflow_y_scroll();
        if self.files_items.is_empty() {
            list = list.child(
                div()
                    .py_6()
                    .text_sm()
                    .text_color(muted)
                    .child("No files visible."),
            );
        } else {
            list = list.children(self.files_items.iter().enumerate().map(
                |(ix, (name, meta, url))| {
                    let url_opt = url.clone();
                    v_flex()
                        .id(SharedString::from(format!("popout-file-{ix}")))
                        .gap_0p5()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(border)
                        .when_some(url_opt, |card, link| {
                            card.cursor_pointer()
                                .hover(|el| el.bg(accent.opacity(0.22)))
                                .on_click(move |_, _, cx| cx.open_url(&link))
                        })
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(name.clone()),
                        )
                        .child(div().text_xs().text_color(muted).child(meta.clone()))
                },
            ));
        }
        list
    }
}
