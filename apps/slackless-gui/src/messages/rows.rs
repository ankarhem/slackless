//! Message row rendering: transcript rows, cards, reply bars, headers, and compact
//! membership lines; the day / unread dividers and the deleted-message placeholder live in
//! [`super::shell`].

use super::render::is_deleted_ghost;
use super::*;

/// One transcript row: optional date/new-messages divider above the (possibly grouped)
/// message card with its reactions, "N replies" link, hover action bar and context menu.
pub(super) fn transcript_row(
    store: &MessageData,
    ix: usize,
    this: &Entity<MessageList>,
    now: &CivilTime,
    cx: &App,
) -> AnyElement {
    let messages = &store.messages;
    let fixtures = &store.fixtures;
    let message = &messages[ix];
    let prefs = crate::preferences::display_prefs(cx);
    // Like Slack, a deleted message leaves no row unless Preferences show deleted messages, and
    // the rows around it read as if it never was: no day divider or grouping of its own.
    // A deleted thread root with replies stays, so its thread is still reachable.
    let hidden = |m: &Message| {
        !prefs.show_deleted_messages && is_deleted_ghost(m) && m.reply_count.unwrap_or(0) == 0
    };
    if hidden(message) {
        return div()
            .id(SharedString::from(format!(
                "transcript-hidden-{}",
                message.ts.as_str()
            )))
            .into_any_element();
    }
    let previous = messages[..ix].iter().rev().find(|m| !hidden(m));
    // Like Slack, a run of joins (or of leaves) reads as its first line, "<name> and N others
    // left #channel."; the rest of the run keeps a row (and so its scroll position) that takes
    // no space: the row gap below rides only rows that show something.
    if previous.is_some_and(|prev| membership_run(prev, message)) {
        return div()
            .id(SharedString::from(format!(
                "transcript-folded-{}",
                message.ts.as_str()
            )))
            .into_any_element();
    }

    let date_break = previous.is_none_or(|prev| day_index(&prev.ts) != day_index(&message.ts));
    // Like Slack, your own messages never count as new: `first_unread_ix` is precomputed once
    // when messages or `last_read` change so row rendering is O(1).
    let new_break = store.first_unread_ix == Some(ix);
    let grouped =
        !date_break && !new_break && previous.is_some_and(|prev| same_group(prev, message));
    let editing = store.editing.as_ref() == Some(&message.ts);
    let saved = store.saved.contains(&message.ts);
    let loading_label = (ix == 0).then_some(store.loading_jump).flatten();
    let deleted_ghost = is_deleted_ghost(message);
    let needs_row_wrapper = loading_label.is_some() || date_break || new_break || deleted_ghost;

    let author_key = author_key(message);
    // Every link in this row's text routes out as one event; the root resolves it.
    let links: LinkHandler = {
        let this = this.clone();
        let row_channel = store.channel.clone();
        Rc::new(move |target, _window, cx| {
            let target = match target {
                LinkTarget::EditHistory { channel, ts } if channel.as_str().is_empty() => {
                    LinkTarget::EditHistory {
                        channel: row_channel.clone(),
                        ts,
                    }
                }
                other => other,
            };
            this.update(cx, |_, cx| cx.emit(MessageListEvent::OpenLink(target)));
        })
    };

    let build_row_wrapper = || {
        let mut row = v_flex()
            .id(SharedString::from(format!(
                "transcript-row-{}",
                message.ts.as_str()
            )))
            .min_w_0()
            .pb(px(if prefs.compact { 0. } else { ROW_GAP }))
            .when_some(loading_label, |row, label| {
                row.child(loading_history_row(label, cx))
            })
            .when(deleted_ghost, |row| {
                let ts = message.ts.clone();
                row.debug_selector(move || format!("deleted-{}", ts.as_str()))
            });
        if date_break {
            let label = message
                .ts
                .secs()
                .map(|secs| date_label(&CivilTime::from_unix(secs), now))
                .unwrap_or_else(|| message.ts.as_str().to_owned());
            let key = format!("day-{}", message.ts.as_str());
            row = row.child(
                date_divider(label, key.clone(), Some(this.downgrade()), cx)
                    .debug_selector(move || key),
            );
        }
        if new_break {
            row = row.child(new_messages_divider(cx).debug_selector(|| "new-divider".to_owned()));
        }
        row
    };
    if is_membership(message) {
        let author = author_name(message, fixtures);
        let others = messages[ix + 1..]
            .iter()
            .filter(|next| !hidden(next))
            .take_while(|next| membership_run(message, next))
            .count();
        return build_row_wrapper()
            .child(membership_line(message, &author, others, store, &links, cx))
            .into_any_element();
    }

    let key = format!("msg-{}", message.ts.as_str());
    let handler: ActionHandler = {
        let this = this.clone();
        let ts = message.ts.clone();
        Rc::new(move |action, window, cx| {
            this.update(cx, |list, cx| list.run_action(&ts, action, window, cx));
        })
    };
    let image_open: ImageClick = {
        let this = this.clone();
        let ts = message.ts.clone();
        Rc::new(move |origin, _window, cx| {
            this.update(cx, |list, cx| list.open_image(&ts, &origin, cx));
        })
    };

    let avatar_size = message_avatar_size(prefs.compact);
    let row_gap_x = if prefs.compact { px(8.) } else { px(12.) };
    let author = author_name_with(message, fixtures, prefs.display_names_only);
    let stamp = format_clock_with(&message.ts, prefs.clock_24h);
    let deleted_expanded = !deleted_ghost
        || (prefs.show_deleted_messages ^ store.toggled_deleted.contains(&message.ts));
    // "Show" and "Hide" on a deleted message toggle whether it stands expanded.
    let deleted_toggle = deleted_ghost.then(|| {
        let (list, ts) = (this.clone(), message.ts.clone());
        Rc::new(move |_: &mut Window, cx: &mut App| {
            list.update(cx, |list, cx| list.toggle_deleted(&ts, cx))
        })
    });

    // Minimal clickable placeholder row when a deleted message is collapsed (either because
    // "Expand deleted messages by default" is off, or because the user clicked Hide on it).
    if let Some(on_toggle) = deleted_toggle
        .clone()
        .filter(|_| !deleted_expanded && !editing)
    {
        return build_row_wrapper()
            .child(
                deleted_row(
                    DeletedRow {
                        key: format!("deleted-collapsed-{}", message.ts.as_str()),
                        author,
                        stamp,
                        gutter: avatar_size,
                        on_toggle,
                    },
                    cx,
                )
                .ml(px(-GUTTER))
                .mr(px(-GUTTER))
                .px(px(GUTTER)),
            )
            .into_any_element();
    }

    let mut body = v_flex()
        .flex_1()
        .min_w_0()
        .gap(px(if prefs.compact { 0. } else { 2. }))
        .text_sm();
    if !grouped && !editing {
        let mut header = message_header(
            message,
            &author,
            stamp.clone(),
            fixtures,
            Some(&handler),
            cx,
        );
        if let Some(on_toggle) = &deleted_toggle {
            let muted = cx.theme().muted_foreground;
            header = header
                .child(
                    div()
                        .text_xs()
                        .italic()
                        .text_color(muted)
                        .child("\u{b7} deleted"),
                )
                .child(deleted_hide(
                    format!("deleted-hide-{}", message.ts.as_str()),
                    on_toggle.clone(),
                    cx,
                ));
        }
        body = body.child(header);
    }
    if editing {
        body = body.child(store.edit_composer.clone());
    } else {
        let on_suggest: crate::blockkit::SuggestHandler = {
            let this = this.clone();
            let channel = store.channel.clone();
            let message_ts = message.ts.clone();
            let bot = message
                .bot_id
                .clone()
                .unwrap_or_else(|| slackless_core::types::BotId::from("B01"));
            let app_id = message
                .bot_profile
                .as_ref()
                .and_then(|p| p.app_id.clone())
                .unwrap_or_default();
            let team = message.bot_profile.as_ref().and_then(|p| p.team_id.clone());
            let is_ephemeral = message.is_ephemeral;
            Rc::new(move |request, cx| {
                this.update(cx, |_, cx| {
                    cx.emit(MessageListEvent::BlockSuggestions {
                        channel: channel.clone(),
                        message_ts: message_ts.clone(),
                        bot: bot.clone(),
                        app_id: app_id.clone(),
                        team: team.clone(),
                        is_ephemeral,
                        request,
                    });
                });
            })
        };
        let on_wf: crate::blockkit::WorkflowDetailsHandler = {
            let this = this.clone();
            Rc::new(move |req, _window, cx| {
                this.update(cx, |_, cx| cx.emit(MessageListEvent::WorkflowDetails(req)));
            })
        };
        let on_call: crate::blockkit::CallRefreshHandler = {
            let this = this.clone();
            Rc::new(move |call_id, cx| {
                this.update(cx, |_, cx| {
                    cx.emit(MessageListEvent::RefreshCallInfo { call_id });
                });
            })
        };
        let kcx = KitCx::new(fixtures, Some(&store.kit), &message.ts)
            .with_links(links.clone())
            .opening_images(image_open)
            .dispatching_actions(handler.clone())
            .with_suggestions(on_suggest)
            .with_workflow_details(on_wf)
            .with_call_refresh(on_call);
        // The root as loaded here, so an edit to it shows as in Slack; else the copy the
        // broadcast carries.
        let broadcast_root = message
            .root
            .as_deref()
            .filter(|_| message.subtype == Some(MessageSubtype::ThreadBroadcast))
            .map(|root| {
                messages
                    .binary_search_by(|m| m.ts.cmp(&root.ts))
                    .ok()
                    .and_then(|idx| messages.get(idx))
                    .map_or(root, Rc::as_ref)
            });
        if let Some(root) = broadcast_root.filter(|_| !grouped) {
            // Slack's broadcast reference opens the thread.
            let (open, channel, thread_ts) =
                (links.clone(), store.channel.clone(), root.ts.clone());
            body = body.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "broadcast-{}",
                        message.ts.as_str()
                    )))
                    .debug_selector(|| format!("broadcast-{}", message.ts.as_str()))
                    .min_w_0()
                    .gap_1()
                    .cursor_pointer()
                    .hover(|el| el.underline())
                    .text_color(cx.theme().muted_foreground)
                    .child(div().flex_none().child("replied to a thread:"))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().link)
                            .child(fixtures.preview(root)),
                    )
                    .on_click(move |_, window, cx| {
                        open(
                            LinkTarget::Thread {
                                channel: channel.clone(),
                                thread_ts: thread_ts.clone(),
                            },
                            window,
                            cx,
                        )
                    }),
            );
        }
        body = body.child(
            div()
                .min_w_0()
                .when(deleted_ghost, |el| el.opacity(0.65))
                .child(message_body_cached(
                    message,
                    Some(&store.channel),
                    &store.bodies,
                    &store.fixtures,
                    &kcx,
                    cx,
                )),
        );
        if prefs.inline_media {
            if let Some(files) = crate::files::attachments_in_channel(
                fixtures,
                Some(&store.channel),
                message,
                kcx.image_open.as_ref(),
                kcx.links.as_ref(),
                cx,
            ) {
                body = body.child(files);
            }
        } else if !message.files.is_empty() {
            body = body.child(hidden_files_placeholder(message, cx));
        }
        body = body.children(actions::reaction_chips(
            &key,
            &message.reactions,
            fixtures,
            Some(&handler),
            cx,
        ));
        if let Some(bar) = reply_bar(
            fixtures,
            message,
            SharedString::from(format!("thread-{}", message.ts.as_str())),
            "msg".into(),
            {
                let reply = handler.clone();
                move |window, cx| reply(MessageAction::ReplyInThread, window, cx)
            },
            cx,
        ) {
            let selector = format!("replies-{}", message.ts.as_str());
            body = body.child(bar.debug_selector(move || selector));
        }
    }

    let grouped_hover_stamp = (grouped && !editing).then(|| stamp.clone());
    let static_gutter = if grouped && !editing {
        None
    } else {
        let av = avatar_gutter(
            AvatarGutterSpec {
                fixtures,
                message,
                author_key: &author_key,
                author: &author,
                key: &key,
                size: avatar_size,
                handler: Some(&handler),
            },
            cx,
        );
        Some(if deleted_ghost {
            div().flex_none().opacity(0.65).child(av).into_any_element()
        } else {
            av
        })
    };

    let set = ActionSet {
        own: message.user.as_ref() == Some(&fixtures.self_user),
        reply: true,
        saved,
        pinned: message.pinned_to.contains(&store.channel),
        in_thread: false,
    };
    let keyword_hit = !set.own && crate::preferences::matches_highlight_keyword(&message.text, cx);
    let theme = cx.theme();
    let hover_bg = theme.secondary.opacity(0.5);
    let saved_bg = theme.warning.opacity(0.08);
    let keyword_bg = theme.warning.opacity(0.11);
    let keyword_bar = theme.warning;
    let thread_open = !saved && store.open_thread.as_ref() == Some(&message.ts);
    let highlighted = store.highlighted.as_ref() == Some(&message.ts);
    let active_row = store.active.as_ref() == Some(&message.ts);
    let is_ephemeral = message.is_ephemeral;
    let thread_bg = crate::theme::thread_root(cx);
    let editing_bg = crate::theme::editing_row(cx);
    let hover_fixtures = store.fixtures.clone();
    let menu_handler = handler.clone();
    let row_key = key.clone();
    let card = actions::HoverOverlay::new(SharedString::from(key.clone()), move |hover, _, cx| {
        let revealed = hover.revealed(cx);
        let gutter = match static_gutter {
            Some(gutter) => gutter,
            None => div()
                .w(px(avatar_size))
                .flex_none()
                .flex()
                .items_start()
                .justify_center()
                .pt_0p5()
                .opacity(if revealed { 1. } else { 0. })
                .group_hover("msg", |slot| slot.opacity(1.))
                .child(
                    div()
                        .whitespace_nowrap()
                        .when(prefs.compact, |el| el.text_size(px(10.)))
                        .when(!prefs.compact, |el| el.text_xs())
                        .text_color(cx.theme().muted_foreground)
                        .child(grouped_hover_stamp.unwrap_or_default()),
                )
                .into_any_element(),
        };
        div()
            .id(SharedString::from(row_key.clone()))
            .group("msg")
            .relative()
            .min_w_0()
            .ml(px(-GUTTER))
            .mr(px(-GUTTER))
            .px(px(GUTTER))
            .when(!needs_row_wrapper && !prefs.compact, |card| {
                card.mb(px(ROW_GAP))
            })
            .when(editing, |card| card.py_2().bg(editing_bg))
            .when(!editing, |card| {
                card.py(px(if prefs.compact { 1. } else { 2. }))
                    .when(saved, |card| {
                        card.bg(saved_bg).child(actions::saved_banner(cx))
                    })
                    .when(!saved && !deleted_ghost && keyword_hit, |card| {
                        card.bg(keyword_bg).border_l_2().border_color(keyword_bar)
                    })
                    .when(is_ephemeral, |card| {
                        card.child(actions::ephemeral_banner(&row_key, Some(&handler), cx))
                    })
                    // Slack highlights a jumped-to message with the same yellow wash it puts
                    // behind an open thread's root (`.c-message--highlight`, #f2c74433).
                    .when(thread_open || highlighted, |card| card.bg(thread_bg))
                    .when(!highlighted && !thread_open && active_row, |card| {
                        card.bg(hover_bg)
                    })
                    .when(
                        !saved && !keyword_hit && !highlighted && !thread_open && revealed,
                        |card| card.bg(hover_bg),
                    )
            })
            .child(
                h_flex()
                    .items_start()
                    .gap(row_gap_x)
                    .min_w_0()
                    .child(gutter)
                    .child(body),
            )
            .when(!editing && revealed, |card| {
                let quick =
                    crate::preferences::active_quick_reactions(&hover_fixtures.quick_reactions, cx);
                card.child(actions::hover_toolbar(
                    &row_key,
                    &quick,
                    &hover_fixtures,
                    set,
                    &handler,
                    &hover,
                    cx,
                ))
            })
            .on_hover(hover.host_on_hover())
            .context_menu(move |menu, window, cx| {
                actions::actions_menu(
                    menu,
                    set,
                    &menu_handler,
                    actions::MenuOrigin::Context,
                    window,
                    cx,
                )
            })
            .into_any_element()
    })
    .on_revealed({
        let (this, ts) = (this.clone(), message.ts.clone());
        move |revealed, _, cx| {
            this.update(cx, |list, cx| {
                if revealed {
                    list.set_focused(&ts, cx);
                } else {
                    list.clear_focused(&ts, cx);
                }
            });
        }
    });
    if needs_row_wrapper {
        build_row_wrapper().child(card).into_any_element()
    } else {
        card.into_any_element()
    }
}

/// Slack's thread summary bar (`.c-message__reply_bar`): the repliers' 24px faces and bold
/// link reply count, 4px under the message. Hovering the enclosing message row (`row_group`)
/// raises it into a card (`surface`, 13% foreground ring) with `"Last reply …"` and a right
/// chevron, which stays while the pointer is on the bar itself (`"View thread"` only when the
/// thread carries no last-reply time).
/// Shared between [`MessageList`] and [`crate::unreads::UnreadsView`] so thread replies render
/// identically everywhere.
pub(crate) fn reply_bar(
    fixtures: &Fixtures,
    message: &Message,
    id: impl Into<gpui_kit::gpui::ElementId>,
    row_group: SharedString,
    on_open: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<gpui_kit::gpui::Stateful<Div>> {
    let reply_count = message.reply_count.filter(|&count| count > 0)?;
    let faces = message
        .reply_users
        .iter()
        .take(4)
        .map(|user| crate::avatars::user_chip(fixtures, user, 24.));
    let label = if reply_count == 1 {
        "1 reply".to_owned()
    } else {
        format!("{reply_count} replies")
    };
    let clock_24h = crate::preferences::display_prefs(cx).clock_24h;
    let last_reply = message
        .latest_reply
        .as_ref()
        .and_then(|ts| super::time::last_reply_stamp(ts, clock_24h))
        .map(|when| super::time::reply_bar_meta_text(reply_count, Some(&when)));
    let theme = cx.theme();
    let (surface, edge, muted, link) = (
        theme.background,
        theme.foreground.opacity(0.13),
        theme.muted_foreground,
        theme.link,
    );
    let hover_meta = div()
        .min_w_0()
        .ml_1()
        .text_color(muted)
        .whitespace_nowrap()
        .opacity(0.)
        .group_hover(row_group.clone(), |line| line.opacity(1.))
        .child(last_reply.unwrap_or_else(|| super::time::reply_bar_meta_text(reply_count, None)));
    Some(
        h_flex()
            .id(id.into())
            .max_w(px(600.))
            .h(px(34.))
            // 4px under the message; under reaction pills Slack pulls the bar up into
            // the space their row keeps below them, leaving the same 4px.
            .mt(if message.reactions.is_empty() {
                px(4.)
            } else {
                px(4.) - actions::REACTIONS_BOTTOM
            })
            .ml(px(-5.))
            .p_1()
            .gap_1()
            .items_center()
            .rounded(px(6.))
            .border_1()
            .border_color(edge.opacity(0.))
            .text_size(px(13.))
            .cursor_pointer()
            .group_hover(row_group.clone(), move |bar| {
                bar.bg(surface).border_color(edge)
            })
            .children(faces)
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::BOLD)
                    .text_color(link)
                    .child(label),
            )
            .child(hover_meta)
            .child(
                div()
                    .ml_auto()
                    .opacity(0.)
                    .group_hover(row_group, |arrow| arrow.opacity(1.))
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(px(16.))
                            .text_color(muted),
                    ),
            )
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_open(window, cx);
            }),
    )
}

/// Two consecutive messages group into one card when they share an author, land on the same
/// day within [`GROUP_WINDOW_SECS`], and carry the same thread-ness (and thread root when
/// broadcast).
pub(crate) fn same_group(prev: &Message, message: &Message) -> bool {
    if is_deleted_ghost(prev)
        || is_deleted_ghost(message)
        || is_membership(prev)
        || is_membership(message)
    {
        return false;
    }
    let same_author = match (&prev.user, &message.user) {
        (Some(a), Some(b)) => a == b,
        (None, None) => {
            (prev.bot_id.is_some() || prev.username.is_some())
                && prev.bot_id == message.bot_id
                && prev.username == message.username
        }
        _ => false,
    };
    let close = match (prev.ts.secs(), message.ts.secs()) {
        (Some(prev_secs), Some(secs)) => secs.saturating_sub(prev_secs) <= GROUP_WINDOW_SECS,
        _ => false,
    };
    same_author
        && close
        && prev.is_thread_reply() == message.is_thread_reply()
        && (!prev.is_thread_reply() || prev.thread_ts == message.thread_ts)
}

fn author_key(message: &Message) -> String {
    message
        .user
        .as_ref()
        .map(|user| user.as_str().to_owned())
        .or_else(|| message.username.clone())
        .or_else(|| message.bot_id.as_ref().map(|bot| bot.as_str().to_owned()))
        .unwrap_or_else(|| "unknown".to_owned())
}

pub(super) fn author_name(message: &Message, fixtures: &Fixtures) -> String {
    author_name_with(message, fixtures, false)
}

/// The author's name as a row shows it: the display name when the preference asks for it.
pub(crate) fn author_name_with(
    message: &Message,
    fixtures: &Fixtures,
    display_only: bool,
) -> String {
    message
        .user
        .as_ref()
        .map(|user| {
            if display_only {
                fixtures
                    .user(user)
                    .and_then(|u| {
                        let d = u.profile.display_name.as_deref().unwrap_or("").trim();
                        (!d.is_empty()).then(|| d.to_owned())
                    })
                    .unwrap_or_else(|| fixtures.user_name(user).to_owned())
            } else {
                fixtures.user_name(user).to_owned()
            }
        })
        .or_else(|| message.username.clone())
        // An app message without a username (Giphy's preview) goes by its bot's name.
        .or_else(|| {
            let name = &message.bot_profile.as_ref()?.name;
            (!name.is_empty()).then(|| name.clone())
        })
        .or_else(|| {
            let profile = message
                .bot_id
                .as_ref()
                .and_then(|id| fixtures.bot_profile(id))?;
            (!profile.name.is_empty()).then_some(profile.name)
        })
        .unwrap_or_else(|| author_key(message))
}

/// One full message card: avatar, author header, rich-text / Block Kit body and static
/// reaction chips. Shared with the thread panel and search so every column renders messages
/// identically. Cards without a link handler stay plain (not selectable, links open as
/// URLs).
pub fn message_row(
    fixtures: &Arc<Fixtures>,
    message: &Message,
    handler: Option<&actions::ActionHandler>,
    cx: &App,
) -> Div {
    message_row_linked(fixtures, None, message, handler, None, None, cx)
}

/// Optional interactive [`BlockKitState`] and Block Kit callbacks passed to shared message row
/// renderers (`UnreadsView`, `ThreadsView`, `Pins`, `SearchView`, etc.).
#[derive(Clone, Default)]
pub struct BlockKitHooks<'a> {
    pub kit: Option<&'a Entity<BlockKitState>>,
    pub on_suggest: Option<crate::blockkit::SuggestHandler>,
    pub on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    pub on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
}

/// Payload forwarded when a Block Kit `external_select` / legacy external attachment menu on a
/// secondary message surface requests live `blocks.suggestions` / `chat.attachmentSuggestion`
/// options.
pub struct MessageBlockSuggestions {
    pub channel: ChannelId,
    pub message_ts: Ts,
    pub bot: slackless_core::types::BotId,
    pub app_id: String,
    pub team: Option<slackless_core::types::TeamId>,
    pub is_ephemeral: bool,
    pub request: crate::blockkit::SuggestRequest,
}

/// Callback invoked when an `external_select` / legacy external menu on a shared message surface
/// requests live option suggestions.
pub type MessageSuggestHandler = Rc<dyn Fn(MessageBlockSuggestions, &mut App)>;

/// Build a [`crate::blockkit::SuggestHandler`] bound to `(channel, message)` that forwards
/// `external_select` / legacy external attachment menu requests to `handler`.
pub(crate) fn message_suggest_handler(
    channel: &ChannelId,
    message: &Message,
    handler: &MessageSuggestHandler,
) -> crate::blockkit::SuggestHandler {
    let handler = Rc::clone(handler);
    let channel = channel.clone();
    let message_ts = message.ts.clone();
    let bot = message
        .bot_id
        .clone()
        .unwrap_or_else(|| slackless_core::types::BotId::from("B01"));
    let app_id = message
        .bot_profile
        .as_ref()
        .and_then(|p| p.app_id.clone())
        .unwrap_or_default();
    let team = message.bot_profile.as_ref().and_then(|p| p.team_id.clone());
    let is_ephemeral = message.is_ephemeral;
    Rc::new(move |request, cx| {
        handler(
            MessageBlockSuggestions {
                channel: channel.clone(),
                message_ts: message_ts.clone(),
                bot: bot.clone(),
                app_id: app_id.clone(),
                team: team.clone(),
                is_ephemeral,
                request,
            },
            cx,
        );
    })
}

/// [`message_row`] with its text selectable and links routed through `links` (the thread
/// panel: its events reach the root without a transcript). With a `handler` the reaction
/// chips toggle and add reactions, as in the transcript; without one they are static. With
/// `grouped` (the row's hover group) the card continues the previous message's: no avatar or
/// name, its time showing in the gutter on hover, as in Slack.
pub fn message_row_linked(
    fixtures: &Arc<Fixtures>,
    channel: Option<&ChannelId>,
    message: &Message,
    handler: Option<&actions::ActionHandler>,
    links: Option<&LinkHandler>,
    grouped: Option<SharedString>,
    cx: &App,
) -> Div {
    message_row_linked_with_kit(
        fixtures,
        channel,
        message,
        handler,
        links,
        grouped,
        BlockKitHooks::default(),
        cx,
    )
}

/// [`message_row_linked`] with optional interactive [`BlockKitState`] and Block Kit callbacks
/// (`on_suggest`, `on_workflow_details`, `on_call_refresh`).
#[allow(clippy::too_many_arguments)]
pub fn message_row_linked_with_kit(
    fixtures: &Arc<Fixtures>,
    channel: Option<&ChannelId>,
    message: &Message,
    handler: Option<&actions::ActionHandler>,
    links: Option<&LinkHandler>,
    grouped: Option<SharedString>,
    hooks: BlockKitHooks<'_>,
    cx: &App,
) -> Div {
    message_row_for_surface(
        RowSurfaceSpec {
            fixtures,
            channel,
            message,
            cached: None,
            kit: hooks.kit,
            handler,
            links,
            on_suggest: hooks.on_suggest,
            on_workflow_details: hooks.on_workflow_details,
            on_call_refresh: hooks.on_call_refresh,
            grouped,
            surface: crate::files::ImageSurface::Channel,
        },
        cx,
    )
}

/// [`message_row_linked`] sized for the narrower right-hand thread panel (Slack's `medium`
/// image height breakpoint: 154px landscape, 276px portrait, 206px square).
pub fn message_row_in_thread(
    fixtures: &Arc<Fixtures>,
    channel: Option<&ChannelId>,
    message: &Message,
    handler: Option<&actions::ActionHandler>,
    links: Option<&LinkHandler>,
    grouped: Option<SharedString>,
    cx: &App,
) -> Div {
    message_row_in_thread_with_kit(
        fixtures,
        channel,
        message,
        handler,
        links,
        grouped,
        BlockKitHooks::default(),
        cx,
    )
}

/// [`message_row_in_thread`] with optional interactive [`BlockKitState`] and Block Kit callbacks
/// (`on_suggest`, `on_workflow_details`, `on_call_refresh`).
#[allow(clippy::too_many_arguments)]
pub fn message_row_in_thread_with_kit(
    fixtures: &Arc<Fixtures>,
    channel: Option<&ChannelId>,
    message: &Message,
    handler: Option<&actions::ActionHandler>,
    links: Option<&LinkHandler>,
    grouped: Option<SharedString>,
    hooks: BlockKitHooks<'_>,
    cx: &App,
) -> Div {
    message_row_for_surface(
        RowSurfaceSpec {
            fixtures,
            channel,
            message,
            cached: None,
            kit: hooks.kit,
            handler,
            links,
            on_suggest: hooks.on_suggest,
            on_workflow_details: hooks.on_workflow_details,
            on_call_refresh: hooks.on_call_refresh,
            grouped,
            surface: crate::files::ImageSurface::Thread,
        },
        cx,
    )
}

/// Cached variant of [`message_row_linked_with_kit`] for virtualized message surfaces, with
/// optional interactive [`BlockKitState`] and Block Kit callbacks (`on_suggest`,
/// `on_workflow_details`, `on_call_refresh`).
#[allow(clippy::too_many_arguments)]
pub fn message_row_linked_cached_with_kit(
    fixtures: &Arc<Fixtures>,
    channel: Option<&ChannelId>,
    message: &Rc<Message>,
    bodies: &RefCell<BodyCache>,
    handler: Option<&actions::ActionHandler>,
    links: Option<&LinkHandler>,
    grouped: Option<SharedString>,
    hooks: BlockKitHooks<'_>,
    cx: &App,
) -> Div {
    message_row_for_surface(
        RowSurfaceSpec {
            fixtures,
            channel,
            message,
            cached: Some((message, bodies)),
            kit: hooks.kit,
            handler,
            links,
            on_suggest: hooks.on_suggest,
            on_workflow_details: hooks.on_workflow_details,
            on_call_refresh: hooks.on_call_refresh,
            grouped,
            surface: crate::files::ImageSurface::Channel,
        },
        cx,
    )
}

/// [`message_row_in_thread`] backed by a caller-owned [`BodyCache`], source `channel`, and
/// optional interactive [`BlockKitState`] + Block Kit callbacks so thread scrolling reuses
/// modeled message bodies across frames while supporting interactive Block Kit surfaces.
#[allow(clippy::too_many_arguments)]
pub fn message_row_in_thread_cached(
    fixtures: &Arc<Fixtures>,
    channel: Option<&ChannelId>,
    message: &Rc<Message>,
    bodies: &RefCell<BodyCache>,
    kit: Option<&Entity<BlockKitState>>,
    handler: Option<&actions::ActionHandler>,
    links: Option<&LinkHandler>,
    on_suggest: Option<crate::blockkit::SuggestHandler>,
    on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
    grouped: Option<SharedString>,
    cx: &App,
) -> Div {
    message_row_for_surface(
        RowSurfaceSpec {
            fixtures,
            channel,
            message,
            cached: Some((message, bodies)),
            kit,
            handler,
            links,
            on_suggest,
            on_workflow_details,
            on_call_refresh,
            grouped,
            surface: crate::files::ImageSurface::Thread,
        },
        cx,
    )
}

struct RowSurfaceSpec<'a> {
    fixtures: &'a Arc<Fixtures>,
    channel: Option<&'a ChannelId>,
    message: &'a Message,
    cached: Option<(&'a Rc<Message>, &'a RefCell<BodyCache>)>,
    kit: Option<&'a Entity<BlockKitState>>,
    handler: Option<&'a actions::ActionHandler>,
    links: Option<&'a LinkHandler>,
    on_suggest: Option<crate::blockkit::SuggestHandler>,
    on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
    grouped: Option<SharedString>,
    surface: crate::files::ImageSurface,
}

fn hidden_files_placeholder(message: &Message, cx: &App) -> Div {
    let muted = cx.theme().muted_foreground;
    let ts = message.ts.clone();
    div()
        .debug_selector(move || format!("inline-media-hidden-{}", ts.as_str()))
        .text_xs()
        .text_color(muted)
        .child(format!(
            "{} file{} hidden (inline media off)",
            message.files.len(),
            if message.files.len() == 1 { "" } else { "s" }
        ))
}

fn message_row_for_surface(spec: RowSurfaceSpec<'_>, cx: &App) -> Div {
    let RowSurfaceSpec {
        fixtures,
        channel,
        message,
        cached,
        kit,
        handler,
        links,
        on_suggest,
        on_workflow_details,
        on_call_refresh,
        grouped,
        surface,
    } = spec;
    let prefs = crate::preferences::display_prefs(cx);
    let author_key = author_key(message);
    let author = author_name_with(message, fixtures, prefs.display_names_only);
    let mut kcx = KitCx::new(fixtures, kit, &message.ts);
    if let Some(links) = links.cloned() {
        kcx = kcx.with_links(links);
    }
    // A row with a handler (the thread panel) opens its images through it too.
    if let Some(handler) = handler {
        let open = handler.clone();
        kcx = kcx
            .dispatching_actions(handler.clone())
            .opening_images(Rc::new(move |origin, window, cx| {
                open(MessageAction::OpenImage(origin), window, cx)
            }));
    }
    if let Some(on_suggest) = on_suggest {
        kcx = kcx.with_suggestions(on_suggest);
    }
    if let Some(on_workflow_details) = on_workflow_details {
        kcx = kcx.with_workflow_details(on_workflow_details);
    }
    if let Some(on_call_refresh) = on_call_refresh {
        kcx = kcx.with_call_refresh(on_call_refresh);
    }
    let rendered_body = match cached {
        Some((rc_message, bodies)) => {
            message_body_cached(rc_message, channel, bodies, fixtures, &kcx, cx)
        }
        None => message_body(message, channel, &kcx, cx),
    };
    let mut body = v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .text_sm()
        .when(grouped.is_none(), |body| {
            body.child(message_header(
                message,
                &author,
                card_stamp(&message.ts, prefs.clock_24h),
                fixtures,
                handler,
                cx,
            ))
        })
        .child(rendered_body);
    if prefs.inline_media {
        if let Some(files) = crate::files::attachments_for_surface(
            fixtures,
            channel,
            message,
            surface,
            kcx.image_open.as_ref(),
            kcx.links.as_ref(),
            cx,
        ) {
            body = body.child(files);
        }
    } else if !message.files.is_empty() {
        body = body.child(hidden_files_placeholder(message, cx));
    }
    let key = format!("row-{}", message.ts.as_str());
    body = body.children(actions::reaction_chips(
        &key,
        &message.reactions,
        fixtures,
        handler,
        cx,
    ));
    let compact = prefs.compact;
    let avatar_size = message_avatar_size(compact);
    let gutter = match grouped {
        // Slack's continuation gutter: the time, shown while the row is hovered.
        Some(group) => div()
            .w(px(avatar_size))
            .flex_none()
            .flex()
            .justify_center()
            .pt_0p5()
            .opacity(0.)
            .group_hover(group, |slot| slot.opacity(1.))
            .whitespace_nowrap()
            .when(compact, |el| el.text_size(px(10.)))
            .when(!compact, |el| el.text_xs())
            .text_color(cx.theme().muted_foreground)
            .child(format_clock_with(&message.ts, prefs.clock_24h))
            .into_any_element(),
        None => avatar_gutter(
            AvatarGutterSpec {
                fixtures,
                message,
                author_key: &author_key,
                author: &author,
                key: &key,
                size: avatar_size,
                handler,
            },
            cx,
        ),
    };
    let row = h_flex()
        .items_start()
        .gap(if compact { px(8.) } else { px(12.) })
        .min_w_0()
        .child(gutter)
        .child(body);
    if message.is_ephemeral {
        v_flex()
            .min_w_0()
            .child(actions::ephemeral_banner(&key, handler, cx))
            .child(row)
    } else {
        row
    }
}

/// `element` as a link to `user`'s profile, like Slack's message avatars and names; plain
/// when there is no user or no action handler (search and pinned cards). The link also
/// drives the member hover card: hover reports carry its key, so the pointer crossing
/// straight onto another trigger keeps the newer one.
pub(super) fn profile_link(
    element: impl IntoElement,
    id: String,
    user: Option<&UserId>,
    handler: Option<&actions::ActionHandler>,
) -> AnyElement {
    let (Some(user), Some(handler)) = (user, handler) else {
        return element.into_any_element();
    };
    let (user, handler) = (user.clone(), handler.clone());
    let (hover_user, hover_key) = (user.clone(), SharedString::from(format!("name-{id}")));
    let selector_id = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || selector_id.clone())
        .cursor_pointer()
        .hover(|link| link.underline())
        .child(element)
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            handler(MessageAction::OpenProfile(user.clone()), window, cx)
        })
        .on_hover(move |inside: &bool, window, cx| {
            if *inside {
                let at = window.mouse_position();
                hover_card::entered(
                    Trigger {
                        key: hover_key.clone(),
                        user: hover_user.clone(),
                        anchor: Bounds::new(at, size(px(40.), px(20.))),
                    },
                    window,
                    cx,
                );
            } else {
                hover_card::left(&hover_key, window, cx);
            }
        })
        .into_any_element()
}

/// A message's avatar gutter: the author's avatar (badged when they are from another
/// organization) as a link to their profile, [`AVATAR_TOP`] down like Slack's.
/// The 36px left-gutter author avatar shared by transcript and thread editing rows.
pub(crate) fn editing_avatar(
    fixtures: &Fixtures,
    message: &Message,
    key: &str,
    cx: &App,
) -> AnyElement {
    let key_id = author_key(message);
    let author = author_name(message, fixtures);
    let avatar_size = message_avatar_size(crate::preferences::display_prefs(cx).compact);
    avatar_gutter(
        AvatarGutterSpec {
            fixtures,
            message,
            author_key: &key_id,
            author: &author,
            key,
            size: avatar_size,
            handler: None,
        },
        cx,
    )
}

struct AvatarGutterSpec<'a> {
    fixtures: &'a Fixtures,
    message: &'a Message,
    author_key: &'a str,
    author: &'a str,
    key: &'a str,
    size: f32,
    handler: Option<&'a actions::ActionHandler>,
}

fn avatar_gutter(spec: AvatarGutterSpec<'_>, cx: &App) -> AnyElement {
    let base_avatar = crate::avatars::author_avatar(
        spec.fixtures,
        spec.message,
        spec.author_key,
        spec.author,
        spec.size,
    );
    let ring = cx.theme().background;
    let avatar = if spec
        .message
        .user
        .as_ref()
        .and_then(|u| spec.fixtures.external_team(u))
        .is_some()
    {
        crate::avatars::with_external_badge(
            spec.fixtures,
            spec.message.user.as_ref(),
            base_avatar,
            spec.size,
            ring,
        )
    } else if let Some(bot_team) = spec.fixtures.external_bot_team(spec.message) {
        crate::avatars::with_external_team_badge(bot_team, base_avatar, spec.size, ring)
    } else {
        base_avatar
    };
    let top = if spec.size < AVATAR_SIZE {
        3.
    } else {
        AVATAR_TOP
    };
    div()
        .flex_none()
        .mt(px(top))
        .child(profile_link(
            avatar,
            format!("{}-avatar", spec.key),
            spec.message.user.as_ref(),
            spec.handler,
        ))
        .into_any_element()
}

/// Slack's `.c-app_badge` after an app's name: 10px bold "APP" ("AGENT" for an AI-agent app,
/// see [`app_badge_label`]) in the secondary text colour on a 14px tile with 2px corners.
fn app_badge(cx: &App, label: &'static str) -> Div {
    let theme = cx.theme();
    h_flex()
        .debug_selector(move || format!("app-badge-{label}"))
        .flex_none()
        .h(px(14.))
        .px(px(3.))
        .rounded(px(2.))
        .bg(theme.secondary)
        .text_color(theme.muted_foreground)
        .text_size(px(10.))
        .line_height(px(12.))
        .font_weight(FontWeight::BOLD)
        .child(label)
}

/// Slack's badge text for an app-authored message: "AGENT" when the author is an AI agent
/// (`User::is_agent`), "APP" for every other app.
pub(crate) fn app_badge_label(message: &Message, fixtures: &Fixtures) -> &'static str {
    if message
        .user
        .as_ref()
        .and_then(|id| fixtures.user(id))
        .is_some_and(slackless_core::types::User::is_agent)
    {
        "AGENT"
    } else {
        "APP"
    }
}

/// Slack's external-app ownership chip (`F-COLLAB-804`): displays the external workspace's icon
/// and name beside the `APP` badge so users can tell which external org owns a bot posting in a
/// Slack Connect channel.
fn external_app_chip(team: &slackless_core::types::Team, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .items_center()
        .gap_1()
        .h(px(16.))
        .px_1p5()
        .rounded(px(3.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.65))
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(crate::channel_details::org_chip(team, 11.))
        .child(team.name.clone())
}

/// Author badge classification for message headers (`F-COLLAB-494`, `F-COLLAB-495`, `F-COLLAB-632`):
/// - `App`: message authored directly by a bot or app user.
/// - `ViaApp(name)`: message posted by an app on behalf of a human user (e.g., `/giphy`, workflow).
/// - `None`: standard human message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AuthorBadge {
    None,
    App,
    ViaApp(String),
}

pub(crate) fn classify_author_badge(message: &Message, fixtures: &Fixtures) -> AuthorBadge {
    let user = message.user.as_ref().and_then(|id| fixtures.user(id));
    let is_bot_user = user.is_some_and(|u| u.is_bot || u.is_app_user);
    if is_bot_user || matches!(message.subtype, Some(MessageSubtype::BotMessage)) {
        return AuthorBadge::App;
    }
    if message.bot_id.is_some() && user.is_none() {
        return AuthorBadge::App;
    }
    let via_app_id = message.bot_id.is_some()
        || message.bot_profile.is_some()
        || message.extra.get("app_id").is_some();
    if via_app_id && user.is_some() {
        let app_name = message
            .bot_profile
            .as_ref()
            .map(|p| p.name.clone())
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                message
                    .bot_id
                    .as_ref()
                    .and_then(|id| fixtures.bot_profile(id))
                    .map(|p| p.name)
                    .filter(|name| !name.trim().is_empty())
            })
            .unwrap_or_else(|| "App".to_owned());
        return AuthorBadge::ViaApp(app_name);
    }
    AuthorBadge::None
}

/// Compact "via <App>" chip rendered beside a human author when an app posted on their behalf
/// (`F-COLLAB-495`, `F-COLLAB-632`).
fn via_app_chip(app_name: &str, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .items_center()
        .gap_1()
        .h(px(16.))
        .px_1p5()
        .rounded(px(3.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.65))
        .text_size(px(10.))
        .line_height(px(12.))
        .text_color(theme.muted_foreground)
        .child(div().font_weight(FontWeight::BOLD).child("APP"))
        .child(format!("via {app_name}"))
}

fn message_header(
    message: &Message,
    author: &str,
    stamp: String,
    fixtures: &Fixtures,
    handler: Option<&actions::ActionHandler>,
    cx: &App,
) -> Div {
    let muted = cx.theme().muted_foreground;
    // Like Slack, the author's current (unexpired) status emoji follows their name.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        });
    let status = message
        .user
        .as_ref()
        .and_then(|user| fixtures.user(user))
        .map(|user| &user.profile)
        .filter(|profile| {
            profile
                .status_expiration
                .is_none_or(|end| end == 0 || end > now)
        })
        .and_then(|profile| profile.status_emoji.as_deref())
        .map(|code| code.trim().trim_matches(':').trim())
        .filter(|code| !code.is_empty())
        .map(|code| crate::emoji::emoji_element(code, fixtures, px(14.)));
    let badge = classify_author_badge(message, fixtures);
    let is_app_post = matches!(badge, AuthorBadge::App);
    let external_bot_team = is_app_post
        .then(|| fixtures.external_bot_team(message))
        .flatten();
    h_flex()
        .items_baseline()
        .gap_2()
        .child(
            h_flex()
                .items_center()
                .gap_1()
                .child(profile_link(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(author.to_owned()),
                    format!("author-{}", message.ts.as_str()),
                    message.user.as_ref(),
                    handler,
                ))
                .when(is_app_post, |name| {
                    name.child(app_badge(cx, app_badge_label(message, fixtures)))
                })
                .when_some(
                    match badge {
                        AuthorBadge::ViaApp(app_name) => Some(app_name),
                        _ => None,
                    },
                    |name, app_name| name.child(via_app_chip(&app_name, cx)),
                )
                .when_some(external_bot_team, |name, team| {
                    name.child(external_app_chip(team, cx))
                })
                .children(status),
        )
        .child(div().text_xs().text_color(muted).child(stamp))
}

fn is_membership(message: &Message) -> bool {
    matches!(
        message.subtype,
        Some(
            MessageSubtype::ChannelJoin
                | MessageSubtype::ChannelLeave
                | MessageSubtype::GroupJoin
                | MessageSubtype::GroupLeave
        )
    )
}

/// Whether `next` continues `message`'s run of joins (or of leaves), which Slack shows as one
/// line; a run ends at midnight, where the next day's date divider starts a fresh line.
pub(super) fn membership_run(message: &Message, next: &Message) -> bool {
    let leave = |m: &Message| {
        matches!(
            m.subtype,
            Some(MessageSubtype::ChannelLeave | MessageSubtype::GroupLeave)
        )
    };
    is_membership(message)
        && is_membership(next)
        && leave(message) == leave(next)
        && day_index(&message.ts) == day_index(&next.ts)
}

/// Slack's compact join / leave line: a person icon in the avatar gutter, "<name> joined
/// #channel." ("<name> and N others left #channel." for a run of `others` more) and the
/// time, all muted. Like Slack, the name opens that member's profile and the channel the
/// conversation.
fn membership_line(
    message: &Message,
    author: &str,
    others: usize,
    store: &MessageData,
    links: &LinkHandler,
    cx: &App,
) -> Div {
    let muted = cx.theme().muted_foreground;
    let channel = store
        .fixtures
        .conversation(&store.channel)
        .map(|c| store.fixtures.conversation_label(c).replacen("# ", "#", 1))
        .unwrap_or_default();
    let verb = match message.subtype {
        Some(MessageSubtype::ChannelLeave | MessageSubtype::GroupLeave) => "left",
        _ => "joined",
    };
    // The clickable spans: the member who joined (or the first of a run), then the channel.
    let member_span = |name: &str| {
        let id = format!("member-{}", message.ts.as_str());
        message.user.clone().map_or_else(
            || div().child(name.to_owned()).into_any_element(),
            |user| {
                membership_link(id, name.to_owned(), LinkTarget::Profile(user), links)
                    .into_any_element()
            },
        )
    };
    let channel_span = membership_link(
        format!("channel-{}", message.ts.as_str()),
        channel.clone(),
        LinkTarget::Channel(store.channel.clone()),
        links,
    );
    let avatar_size = message_avatar_size(crate::preferences::display_prefs(cx).compact);
    h_flex()
        .items_center()
        .gap_1()
        .py_1()
        .text_sm()
        .text_color(muted)
        .child(
            div()
                .w(px(avatar_size))
                .flex_none()
                .flex()
                .justify_center()
                .child(
                    Icon::new(IconName::UserRound)
                        .text_color(muted)
                        .size(px(15.)),
                ),
        )
        .child(match others {
            0 => h_flex()
                .gap_1()
                .child(member_span(author))
                .child(verb)
                .child(channel_span)
                .child("."),
            1 => h_flex()
                .gap_1()
                .child(member_span(author))
                .child("and 1 other")
                .child(verb)
                .child(channel_span)
                .child("."),
            n => h_flex()
                .gap_1()
                .child(member_span(author))
                .child(format!("and {n} others"))
                .child(verb)
                .child(channel_span)
                .child("."),
        })
        .child(div().text_xs().child(format_clock_with(
            &message.ts,
            crate::preferences::display_prefs(cx).clock_24h,
        )))
}

/// One muted, hover-underlined clickable span of a join/leave line.
fn membership_link(
    id: String,
    label: String,
    target: LinkTarget,
    links: &LinkHandler,
) -> Stateful<Div> {
    let links = links.clone();
    div()
        .id(SharedString::from(id))
        .cursor_pointer()
        .hover(|el| el.underline())
        .on_click(move |_, window, cx| links.clone()(target.clone(), window, cx))
        .child(label)
}

// ---------------------------------------------------------------------------
// Rich text rendering (guide section 10): a paragraph is one `StyledText` with styled
// `TextRun`s; links are runs made clickable through `InteractiveText` ranges, so a
// paragraph flows as a single block of text. Only inline images split it.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui::TestAppContext;
    use slackless_core::types::{File, FileId};

    #[gpui::test]
    fn message_row_for_surface_suppresses_attachments_when_inline_media_is_off(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let me = fixtures.self_user.clone();
        let message = Message {
            ts: Ts::from("1700099001.000100"),
            user: Some(me),
            text: "attachment test".into(),
            files: vec![File {
                id: FileId::from("F_INLINE_OFF_TEST"),
                name: Some("archive.zip".into()),
                mimetype: Some("application/zip".into()),
                size: Some(2048),
                ..Default::default()
            }],
            ..Default::default()
        };

        struct RowHost {
            fixtures: Arc<Fixtures>,
            message: Message,
        }
        impl Render for RowHost {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(message_row_in_thread(
                    &self.fixtures,
                    None,
                    &self.message,
                    None,
                    None,
                    None,
                    cx,
                ))
            }
        }

        let win = cx.open_window(gpui::size(px(480.), px(320.)), move |window, cx| {
            let host = cx.new(|_| RowHost { fixtures, message });
            gpui_kit::base::Root::new(host, window, cx)
        });
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // With inline_media = true (default), the file card renders and no hidden placeholder appears.
        vcx.update(|window, cx| {
            crate::preferences::set_display_prefs(
                &crate::preferences::Settings {
                    inline_media: true,
                    ..Default::default()
                },
                cx,
            );
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("file-card-F_INLINE_OFF_TEST").is_some(),
            "file attachment card must render when prefs.inline_media is true"
        );
        assert!(
            vcx.debug_bounds("inline-media-hidden-1700099001.000100")
                .is_none(),
            "hidden placeholder must not render when prefs.inline_media is true"
        );

        // With inline_media = false, attachments are suppressed and replaced by the hidden notice.
        vcx.update(|window, cx| {
            crate::preferences::set_display_prefs(
                &crate::preferences::Settings {
                    inline_media: false,
                    ..Default::default()
                },
                cx,
            );
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("file-card-F_INLINE_OFF_TEST").is_none(),
            "file attachment card must be suppressed when prefs.inline_media is false"
        );
        assert!(
            vcx.debug_bounds("inline-media-hidden-1700099001.000100")
                .is_some(),
            "hidden placeholder must render when prefs.inline_media is false"
        );
    }
}
