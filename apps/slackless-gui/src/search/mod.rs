//! In-app search: instant local-first SQLite FTS5 search (`slackless_store::Store::search_sorted`)
//! by default, with opt-in remote Slack search (`search.modules.messages` & `search.modules.files`)
//! when you need older history, unjoined channels, or server-indexed files.
//!
//! `SearchView::new(Arc<Fixtures>, Option<SharedStore>, &mut App) -> Entity<SearchView>`
//! `SearchView::run(&mut self, query: String, &mut Context<Self>)`
//! emits `SearchEvent`.

mod query;
mod render;
mod state;
#[cfg(test)]
mod tests;

pub(crate) use query::{
    clear_cached_onnx_embedder, load_or_get_onnx_embedder, semantic_download_in_flight,
    semantic_index_in_flight, try_begin_semantic_download, try_begin_semantic_index,
};
pub use query::{fixture_archive, fixture_archive_for};
#[cfg(test)]
pub use state::SearchScope;
pub use state::{SearchEvent, SearchView, SearchWorkspaceSource};

/// Link activation emitted when a user clicks an `@mention`, `#channel`, URL, or `(edited)`
/// badge inside a [`SearchView`] message hit row (routed to `App::open_link`).
pub struct SearchLinkEvent(pub crate::messages::LinkTarget);

impl gpui_kit::gpui::EventEmitter<SearchLinkEvent> for SearchView {}

fn apply_own_reaction(
    message: &mut slackless_core::types::Message,
    me: &slackless_core::types::UserId,
    name: &str,
    add: bool,
) {
    if add {
        let _ = crate::actions::add_reaction(message, me, name);
    } else if let Some(pos) = message.reactions.iter().position(|r| r.name == name) {
        let r = &mut message.reactions[pos];
        let had = r.users.iter().any(|u| u == me);
        if had {
            r.users.retain(|u| u != me);
            r.count = r.count.saturating_sub(1);
            if r.count == 0 {
                message.reactions.remove(pos);
            }
        }
    }
}

fn apply_pin_state(
    message: &mut slackless_core::types::Message,
    channel: &slackless_core::types::ChannelId,
    pinned: bool,
) {
    if pinned {
        if !message.pinned_to.contains(channel) {
            message.pinned_to.push(channel.clone());
        }
    } else {
        message.pinned_to.retain(|c| c != channel);
    }
}

impl SearchView {
    /// Toggle `name` reaction on any matching search hit in `local_results` or `remote_messages`.
    /// Returns `Some(true)` if added, `Some(false)` if removed, or `None` if `(channel, ts)` is
    /// not currently shown in search results.
    pub fn toggle_reaction(
        &mut self,
        channel: &slackless_core::types::ChannelId,
        ts: &slackless_core::types::Ts,
        name: &str,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) -> Option<bool> {
        let me = self.fixtures.self_user.clone();
        let ws = self.workspace.clone();
        let current = self
            .local_results
            .iter()
            .find(|h| h.workspace == ws && h.channel == *channel && h.message.ts == *ts)
            .map(|h| &h.message)
            .or_else(|| {
                self.remote_messages
                    .iter()
                    .find(|h| h.channel == *channel && h.message.ts == *ts)
                    .map(|h| &h.message)
            })?;
        let add = !current
            .reactions
            .iter()
            .any(|r| r.name == name && r.users.contains(&me));
        for hit in &mut self.local_results {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
            }
        }
        for hit in &mut self.remote_messages {
            if hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
            }
        }
        cx.notify();
        Some(add)
    }

    /// Set `name` reaction presence to `add` on any matching search hit in `local_results` or
    /// `remote_messages` without inverting stale hits. Returns `true` if any hit matched.
    pub fn set_reaction(
        &mut self,
        channel: &slackless_core::types::ChannelId,
        ts: &slackless_core::types::Ts,
        name: &str,
        add: bool,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) -> bool {
        let me = self.fixtures.self_user.clone();
        let ws = self.workspace.clone();
        let mut matched = false;
        for hit in &mut self.local_results {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
                matched = true;
            }
        }
        for hit in &mut self.remote_messages {
            if hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
                matched = true;
            }
        }
        if matched {
            cx.notify();
        }
        matched
    }

    /// Add `name` reaction on any matching search hit in `local_results` or `remote_messages`
    /// (emoji picker pick). Returns `Some(true)` if newly added, `Some(false)` if already present,
    /// or `None` if `(channel, ts)` is not currently shown in search results.
    pub fn add_reaction(
        &mut self,
        channel: &slackless_core::types::ChannelId,
        ts: &slackless_core::types::Ts,
        name: &str,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) -> Option<bool> {
        let me = self.fixtures.self_user.clone();
        let ws = self.workspace.clone();
        let mut found = false;
        let mut added = false;
        for hit in &mut self.local_results {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                found = true;
                if crate::actions::add_reaction(&mut hit.message, &me, name) {
                    added = true;
                }
            }
        }
        for hit in &mut self.remote_messages {
            if hit.channel == *channel && hit.message.ts == *ts {
                found = true;
                if crate::actions::add_reaction(&mut hit.message, &me, name) {
                    added = true;
                }
            }
        }
        if !found {
            return None;
        }
        if added {
            cx.notify();
        }
        Some(added)
    }

    /// Toggle pin state on any matching search hit in `local_results` or `remote_messages`.
    /// Returns `Some(pinned)` when at least one hit matched, or `None` otherwise.
    pub fn toggle_pin(
        &mut self,
        channel: &slackless_core::types::ChannelId,
        ts: &slackless_core::types::Ts,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) -> Option<bool> {
        let ws = self.workspace.clone();
        let current = self
            .local_results
            .iter()
            .find(|h| h.workspace == ws && h.channel == *channel && h.message.ts == *ts)
            .map(|h| &h.message)
            .or_else(|| {
                self.remote_messages
                    .iter()
                    .find(|h| h.channel == *channel && h.message.ts == *ts)
                    .map(|h| &h.message)
            })?;
        let pinned = !current.pinned_to.contains(channel);
        for hit in &mut self.local_results {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                apply_pin_state(&mut hit.message, channel, pinned);
            }
        }
        for hit in &mut self.remote_messages {
            if hit.channel == *channel && hit.message.ts == *ts {
                apply_pin_state(&mut hit.message, channel, pinned);
            }
        }
        cx.notify();
        Some(pinned)
    }

    #[cfg(test)]
    pub fn push_remote_hit_for_test(
        &mut self,
        channel: slackless_core::types::ChannelId,
        message: slackless_core::types::Message,
    ) {
        self.remote_messages
            .push(slackless_core::api::RemoteMessageHit {
                channel,
                channel_name: None,
                message,
            });
    }

    #[cfg(test)]
    pub fn remote_message_for_test(
        &self,
        channel: &slackless_core::types::ChannelId,
        ts: &slackless_core::types::Ts,
    ) -> Option<&slackless_core::types::Message> {
        self.remote_messages
            .iter()
            .find(|h| h.channel == *channel && h.message.ts == *ts)
            .map(|h| &h.message)
    }
}

#[cfg(test)]
mod search_surface_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui_kit::gpui::{self, Modifiers};
    use slackless_core::search::{SearchHitKind, UnifiedSearchHit};
    use slackless_core::types::{Edited, Message, Ts};

    use super::*;
    use crate::actions::MessageAction;
    use crate::messages::LinkTarget;

    #[gpui::test]
    fn search_view_toggle_reaction_add_reaction_and_toggle_pin_sync_local_and_remote(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let ts = Ts::from("1700011111.000100");
        let msg = Message {
            ts: ts.clone(),
            user: Some(fx.self_user.clone()),
            text: "searchable hit".into(),
            ..Default::default()
        };
        let view = cx.update(|cx| {
            let v = SearchView::new(fx.clone(), None, cx);
            v.update(cx, |s, _| {
                let ws = s.workspace.clone();
                s.local_results.push(UnifiedSearchHit {
                    workspace: ws,
                    workspace_name: None,
                    channel: ch.clone(),
                    channel_name: Some("general".into()),
                    user_name: Some("Alice".into()),
                    message: msg.clone(),
                    deleted: false,
                    rank: None,
                    kind: SearchHitKind::Message,
                    transcript_excerpt: None,
                    transcript_file_id: None,
                    semantic_score: None,
                });
                s.remote_messages
                    .push(slackless_core::api::RemoteMessageHit {
                        channel: ch.clone(),
                        channel_name: Some("general".into()),
                        message: msg.clone(),
                    });
            });
            v
        });

        // 1. toggle_reaction adds to BOTH local_results and remote_messages once, then removes.
        let added =
            cx.update(|cx| view.update(cx, |s, cx| s.toggle_reaction(&ch, &ts, "eyes", cx)));
        assert_eq!(added, Some(true));
        cx.read(|cx| {
            let s = view.read(cx);
            assert_eq!(s.local_results[0].message.reactions.len(), 1);
            assert_eq!(s.local_results[0].message.reactions[0].name, "eyes");
            assert_eq!(s.remote_messages[0].message.reactions.len(), 1);
            assert_eq!(s.remote_messages[0].message.reactions[0].name, "eyes");
        });
        let removed =
            cx.update(|cx| view.update(cx, |s, cx| s.toggle_reaction(&ch, &ts, "eyes", cx)));
        assert_eq!(removed, Some(false));
        cx.read(|cx| {
            let s = view.read(cx);
            assert!(s.local_results[0].message.reactions.is_empty());
            assert!(s.remote_messages[0].message.reactions.is_empty());
        });

        // 2. add_reaction adds once and reports Some(false) on duplicate; None for unknown ts.
        assert_eq!(
            cx.update(|cx| view.update(cx, |s, cx| s.add_reaction(&ch, &ts, "rocket", cx))),
            Some(true)
        );
        assert_eq!(
            cx.update(|cx| view.update(cx, |s, cx| s.add_reaction(&ch, &ts, "rocket", cx))),
            Some(false)
        );
        assert_eq!(
            cx.update(|cx| {
                view.update(cx, |s, cx| {
                    s.add_reaction(&ch, &Ts::from("9999999999.000001"), "rocket", cx)
                })
            }),
            None
        );

        // 3. toggle_pin pins and unpins both local and remote hits in sync.
        assert_eq!(
            cx.update(|cx| view.update(cx, |s, cx| s.toggle_pin(&ch, &ts, cx))),
            Some(true)
        );
        cx.read(|cx| {
            let s = view.read(cx);
            assert!(s.local_results[0].message.pinned_to.contains(&ch));
            assert!(s.remote_messages[0].message.pinned_to.contains(&ch));
        });
        assert_eq!(
            cx.update(|cx| view.update(cx, |s, cx| s.toggle_pin(&ch, &ts, cx))),
            Some(false)
        );
        cx.read(|cx| {
            let s = view.read(cx);
            assert!(!s.local_results[0].message.pinned_to.contains(&ch));
            assert!(!s.remote_messages[0].message.pinned_to.contains(&ch));
        });
    }

    #[gpui::test]
    fn search_hit_routes_edited_link_with_channel_and_shows_hover_toolbar(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let ts = Ts::from("1700022222.000100");
        let msg = Message {
            ts: ts.clone(),
            user: Some(fx.self_user.clone()),
            text: ":rocket:".into(),
            edited: Some(Edited {
                user: Some(fx.self_user.clone()),
                ts: Ts::from("1700022223.000100"),
            }),
            ..Default::default()
        };
        let msg_inline_ch = Message {
            ts: Ts::from("1700022224.000100"),
            user: Some(fx.self_user.clone()),
            text: format!("<#{}>", ch),
            ..Default::default()
        };
        let ts_inline_edited = Ts::from("1700022226.000100");
        let msg_inline_edited = Message {
            ts: ts_inline_edited.clone(),
            user: Some(fx.self_user.clone()),
            text: "a".into(),
            edited: Some(Edited {
                user: Some(fx.self_user.clone()),
                ts: Ts::from("1700022227.000100"),
            }),
            ..Default::default()
        };

        let links: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let links_in = Rc::clone(&links);
        let actions: Rc<RefCell<Vec<MessageAction>>> = Rc::new(RefCell::new(Vec::new()));
        let actions_in = Rc::clone(&actions);
        let opens: Rc<RefCell<Vec<Ts>>> = Rc::new(RefCell::new(Vec::new()));
        let opens_in = Rc::clone(&opens);

        let ch_in = ch.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = SearchView::new(fx, None, cx);
            view.update(cx, |s, cx| {
                let ws = s.workspace.clone();
                s.query = "rocket".into();
                for m in [msg, msg_inline_ch, msg_inline_edited] {
                    s.local_results.push(UnifiedSearchHit {
                        workspace: ws.clone(),
                        workspace_name: None,
                        channel: ch_in.clone(),
                        channel_name: Some("general".into()),
                        user_name: Some("Alice".into()),
                        message: m,
                        deleted: false,
                        rank: None,
                        kind: SearchHitKind::Message,
                        transcript_excerpt: None,
                        transcript_file_id: None,
                        semantic_score: None,
                    });
                }
                cx.notify();
            });
            cx.subscribe(&view, move |_, _, ev: &SearchLinkEvent, _| {
                links_in.borrow_mut().push(ev.0.clone());
            })
            .detach();
            cx.subscribe(&view, move |_, _, ev: &SearchEvent, _| match ev {
                SearchEvent::MessageAction { action, .. } => {
                    actions_in.borrow_mut().push(action.clone());
                }
                SearchEvent::Open { ts, .. } | SearchEvent::OpenInWorkspace { ts, .. } => {
                    opens_in.borrow_mut().push(ts.clone());
                }
                _ => {}
            })
            .detach();
            gpui_kit::base::Root::new(view, window, cx)
        });
        vcx.run_until_parked();

        // 1. Clicking `(edited)` badge emits `SearchLinkEvent(EditHistory { channel: ch, ts })`
        //    and does NOT bubble to `SearchEvent::Open`.
        let edited_bounds = vcx
            .debug_bounds("msg-1700022222.000100-edited-jumbo")
            .expect("edited badge rendered inside SearchView hit");
        vcx.simulate_click(edited_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            links.borrow().as_slice(),
            &[LinkTarget::EditHistory {
                channel: ch.clone(),
                ts,
            }],
            "SearchView must pass hit.channel into message_row_linked for (edited) EditHistory"
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking (edited) badge must NOT bubble to SearchEvent::Open"
        );

        // 2. Clicking an inline `#channel` link in a regular text message routes `LinkTarget::Channel`
        //    and does NOT bubble to `SearchEvent::Open`.
        let ch_para = vcx
            .debug_bounds("msg-para-1700022224.000100-t0-0")
            .expect("inline #channel paragraph rendered inside SearchView hit");
        vcx.simulate_click(
            gpui::point(ch_para.origin.x + gpui::px(8.), ch_para.center().y),
            Modifiers::default(),
        );
        vcx.run_until_parked();
        assert_eq!(
            links.borrow().last(),
            Some(&LinkTarget::Channel(ch.clone())),
            "clicking inline #channel link in SearchView must emit SearchLinkEvent::Channel"
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking inline #channel link must NOT bubble to SearchEvent::Open"
        );

        // 3. Clicking an inline `(edited)` link in a regular text message routes `EditHistory`
        //    with the hit's channel and does NOT bubble to `SearchEvent::Open`.
        let ed_para = vcx
            .debug_bounds("msg-para-1700022226.000100-t0-0")
            .expect("inline (edited) paragraph rendered inside SearchView hit");
        vcx.simulate_click(
            gpui::point(ed_para.origin.x + gpui::px(36.), ed_para.center().y),
            Modifiers::default(),
        );
        vcx.run_until_parked();
        assert_eq!(
            links.borrow().last(),
            Some(&LinkTarget::EditHistory {
                channel: ch,
                ts: ts_inline_edited,
            }),
            "clicking inline (edited) link in regular text hit must emit EditHistory"
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking inline (edited) link must NOT bubble to SearchEvent::Open"
        );

        // 4. Clicking author link emits `MessageAction::OpenProfile` and does NOT bubble to `Open`.
        let author_bounds = vcx
            .debug_bounds("author-1700022224.000100")
            .expect("author profile link rendered inside SearchView hit");
        vcx.simulate_click(author_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert!(
            matches!(actions.borrow().last(), Some(MessageAction::OpenProfile(_))),
            "clicking author link in SearchView must emit OpenProfile"
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking author link must NOT bubble to SearchEvent::Open"
        );

        // 5. Hovering the search hit reveals HoverOverlay toolbar and dispatches quick reaction.
        let hit_bounds = vcx
            .debug_bounds("search-hit-0")
            .expect("search-hit-0 rendered");
        vcx.simulate_mouse_move(hit_bounds.center(), None, Modifiers::default());
        vcx.run_until_parked();
        let quick_bounds = vcx
            .debug_bounds("search-local-hit-0-1700022222.000100-quick-white_check_mark")
            .expect("HoverOverlay quick reaction button rendered on search hit hover");
        vcx.simulate_click(quick_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert!(
            matches!(
                actions.borrow().last(),
                Some(MessageAction::React(name)) if name == "white_check_mark"
            ),
            "clicking hover toolbar on search hit must emit SearchEvent::MessageAction::React (count={})",
            actions.borrow().len()
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking quick reaction must NOT bubble to SearchEvent::Open"
        );
    }
}
