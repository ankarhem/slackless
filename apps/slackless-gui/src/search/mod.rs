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

struct SearchKitEntry {
    kit: gpui_kit::gpui::Entity<crate::blockkit::BlockKitState>,
    workspace: slackless_core::types::TeamId,
    query: String,
    on_block_suggestions: Option<crate::messages::MessageSuggestHandler>,
    on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
    _observe: gpui_kit::gpui::Subscription,
}

#[derive(Default)]
struct SearchKitStore {
    entries: std::collections::HashMap<gpui_kit::gpui::EntityId, SearchKitEntry>,
}

impl gpui_kit::gpui::Global for SearchKitStore {}

pub(super) struct SearchBlockKitSurface {
    pub kit: gpui_kit::gpui::Entity<crate::blockkit::BlockKitState>,
    pub on_block_suggestions: Option<crate::messages::MessageSuggestHandler>,
    pub on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    pub on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
}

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
    /// Return this `SearchView`'s interactive [`crate::blockkit::BlockKitState`] and registered
    /// Block Kit callbacks, creating the state lazily and clearing it whenever the query or active
    /// workspace changes.
    pub(super) fn ensure_block_kit(
        &self,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) -> SearchBlockKitSurface {
        use gpui_kit::gpui::AppContext as _;

        let id = cx.entity_id();
        let existing = cx.try_global::<SearchKitStore>().and_then(|store| {
            store.entries.get(&id).map(|entry| {
                let needs_reset = entry.workspace != self.workspace || entry.query != self.query;
                (
                    entry.kit.clone(),
                    needs_reset,
                    entry.on_block_suggestions.clone(),
                    entry.on_workflow_details.clone(),
                    entry.on_call_refresh.clone(),
                )
            })
        });
        if let Some((
            kit,
            needs_reset,
            on_block_suggestions,
            on_workflow_details,
            on_call_refresh,
        )) = existing
        {
            if needs_reset {
                kit.update(cx, |state, cx| {
                    *state = crate::blockkit::BlockKitState::default();
                    cx.notify();
                });
                if let Some(entry) = cx.default_global::<SearchKitStore>().entries.get_mut(&id) {
                    entry.workspace = self.workspace.clone();
                    entry.query = self.query.clone();
                }
            }
            return SearchBlockKitSurface {
                kit,
                on_block_suggestions,
                on_workflow_details,
                on_call_refresh,
            };
        }

        let kit = cx.new(|_| crate::blockkit::BlockKitState::default());
        let observe = cx.observe(&kit, |_, _, cx| cx.notify());
        cx.on_release(move |_: &mut SearchView, cx| {
            if cx.try_global::<SearchKitStore>().is_some() {
                cx.global_mut::<SearchKitStore>().entries.remove(&id);
            }
        })
        .detach();
        cx.default_global::<SearchKitStore>().entries.insert(
            id,
            SearchKitEntry {
                kit: kit.clone(),
                workspace: self.workspace.clone(),
                query: self.query.clone(),
                on_block_suggestions: None,
                on_workflow_details: None,
                on_call_refresh: None,
                _observe: observe,
            },
        );
        SearchBlockKitSurface {
            kit,
            on_block_suggestions: None,
            on_workflow_details: None,
            on_call_refresh: None,
        }
    }

    /// Clear any previously created `BlockKitState` immediately when the query or active workspace
    /// changed, without eagerly allocating one for empty search views.
    pub(super) fn reset_block_kit_if_stale(&self, cx: &mut gpui_kit::gpui::Context<Self>) {
        let id = cx.entity_id();
        let stale = cx
            .try_global::<SearchKitStore>()
            .and_then(|store| store.entries.get(&id))
            .is_some_and(|entry| entry.workspace != self.workspace || entry.query != self.query);
        if stale {
            let _ = self.ensure_block_kit(cx);
        }
    }

    /// Wire live `blocks.suggestions` / `chat.attachmentSuggestion` fetching for Block Kit
    /// `external_select` elements rendered inside Search message hits.
    pub fn set_block_suggestions_handler(
        &mut self,
        handler: crate::messages::MessageSuggestHandler,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) {
        let _ = self.ensure_block_kit(cx);
        let id = cx.entity_id();
        if let Some(entry) = cx.default_global::<SearchKitStore>().entries.get_mut(&id) {
            entry.on_block_suggestions = Some(handler);
        }
    }

    /// Deliver fetched `blocks.suggestions` options into Search's Block Kit state.
    pub fn set_block_suggestions(
        &mut self,
        key: String,
        options: Vec<(String, String)>,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) {
        let kit = self.ensure_block_kit(cx).kit;
        kit.update(cx, |state, cx| {
            state.set_suggestions(key, options);
            cx.notify();
        });
    }

    /// Wire the Workflow Details dialog callback for workflow buttons and chips in Search hits.
    pub fn set_workflow_details_handler(
        &mut self,
        handler: crate::blockkit::WorkflowDetailsHandler,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) {
        let _ = self.ensure_block_kit(cx);
        let id = cx.entity_id();
        if let Some(entry) = cx.default_global::<SearchKitStore>().entries.get_mut(&id) {
            entry.on_workflow_details = Some(handler);
        }
    }

    /// Wire live `calls.info` hydration for `call` blocks rendered inside Search hits.
    pub fn set_call_refresh_handler(
        &mut self,
        handler: crate::blockkit::CallRefreshHandler,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) {
        let _ = self.ensure_block_kit(cx);
        let id = cx.entity_id();
        if let Some(entry) = cx.default_global::<SearchKitStore>().entries.get_mut(&id) {
            entry.on_call_refresh = Some(handler);
        }
    }

    /// Store a hydrated `calls.info` payload in Search's Block Kit state.
    pub fn set_call_info(
        &mut self,
        call_id: String,
        info: slackless_core::api::CallInfo,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) {
        let kit = self.ensure_block_kit(cx).kit;
        kit.update(cx, |state, cx| {
            state.set_call_info(call_id, info);
            cx.notify();
        });
    }

    pub(crate) fn has_block_kit_handlers(
        &self,
        entity_id: gpui_kit::gpui::EntityId,
        cx: &gpui_kit::gpui::App,
    ) -> bool {
        cx.try_global::<SearchKitStore>()
            .and_then(|store| store.entries.get(&entity_id))
            .is_some_and(|entry| {
                entry.on_block_suggestions.is_some()
                    && entry.on_workflow_details.is_some()
                    && entry.on_call_refresh.is_some()
            })
    }

    #[cfg(test)]
    pub(crate) fn block_kit_for_test(
        &self,
        cx: &mut gpui_kit::gpui::Context<Self>,
    ) -> gpui_kit::gpui::Entity<crate::blockkit::BlockKitState> {
        self.ensure_block_kit(cx).kit
    }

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
        for (ix, hit) in self.local_results.iter_mut().enumerate() {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
                if ix < self.local_messages_list.item_count() {
                    self.local_messages_list.remeasure_items(ix..ix + 1);
                }
            }
        }
        for (ix, hit) in self.remote_messages.iter_mut().enumerate() {
            if hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
                if ix < self.remote_messages_list.item_count() {
                    self.remote_messages_list.remeasure_items(ix..ix + 1);
                }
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
        for (ix, hit) in self.local_results.iter_mut().enumerate() {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
                if ix < self.local_messages_list.item_count() {
                    self.local_messages_list.remeasure_items(ix..ix + 1);
                }
                matched = true;
            }
        }
        for (ix, hit) in self.remote_messages.iter_mut().enumerate() {
            if hit.channel == *channel && hit.message.ts == *ts {
                apply_own_reaction(&mut hit.message, &me, name, add);
                if ix < self.remote_messages_list.item_count() {
                    self.remote_messages_list.remeasure_items(ix..ix + 1);
                }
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
        for (ix, hit) in self.local_results.iter_mut().enumerate() {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                found = true;
                if crate::actions::add_reaction(&mut hit.message, &me, name) {
                    if ix < self.local_messages_list.item_count() {
                        self.local_messages_list.remeasure_items(ix..ix + 1);
                    }
                    added = true;
                }
            }
        }
        for (ix, hit) in self.remote_messages.iter_mut().enumerate() {
            if hit.channel == *channel && hit.message.ts == *ts {
                found = true;
                if crate::actions::add_reaction(&mut hit.message, &me, name) {
                    if ix < self.remote_messages_list.item_count() {
                        self.remote_messages_list.remeasure_items(ix..ix + 1);
                    }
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
        for (ix, hit) in self.local_results.iter_mut().enumerate() {
            if hit.workspace == ws && hit.channel == *channel && hit.message.ts == *ts {
                apply_pin_state(&mut hit.message, channel, pinned);
                if ix < self.local_messages_list.item_count() {
                    self.local_messages_list.remeasure_items(ix..ix + 1);
                }
            }
        }
        for (ix, hit) in self.remote_messages.iter_mut().enumerate() {
            if hit.channel == *channel && hit.message.ts == *ts {
                apply_pin_state(&mut hit.message, channel, pinned);
                if ix < self.remote_messages_list.item_count() {
                    self.remote_messages_list.remeasure_items(ix..ix + 1);
                }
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

    #[gpui::test]
    fn search_hit_block_kit_state_callbacks_stop_propagation_and_clear_on_reset(
        cx: &mut gpui::TestAppContext,
    ) {
        use serde_json::json;
        use slackless_core::types::{Block, ChannelId, TeamId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let ts = Ts::from("1700033333.000100");
        let msg = Message {
            ts: ts.clone(),
            user: Some(fx.self_user.clone()),
            text: "deploy checklist".into(),
            blocks: vec![
                Block::Unknown {
                    r#type: "actions".into(),
                    raw: json!({
                        "type": "actions",
                        "block_id": "act_blk",
                        "elements": [
                            {
                                "type": "checkboxes",
                                "action_id": "chk1",
                                "options": [{
                                    "text": { "type": "plain_text", "text": "Canary green" },
                                    "value": "canary"
                                }]
                            },
                            {
                                "type": "button",
                                "action_id": "btn_ship",
                                "text": { "type": "plain_text", "text": "Ship it" },
                                "value": "ship"
                            },
                            {
                                "type": "datepicker",
                                "action_id": "dp1",
                                "initial_date": "2026-12-19"
                            }
                        ]
                    }),
                },
                Block::Unknown {
                    r#type: "input".into(),
                    raw: json!({
                        "type": "input",
                        "block_id": "b_ext",
                        "label": { "type": "plain_text", "text": "Target" },
                        "element": {
                            "type": "external_select",
                            "action_id": "a_ext",
                            "min_query_length": 2,
                            "placeholder": { "type": "plain_text", "text": "Pick target" }
                        }
                    }),
                },
                Block::Unknown {
                    r#type: "context".into(),
                    raw: json!({
                        "type": "context",
                        "elements": [{
                            "type": "workflow",
                            "title": "Deploy prod",
                            "trigger": {
                                "id": "Ft09SEARCH",
                                "url": "https://slack.com/shortcuts/Ft09SEARCH/xyz"
                            }
                        }]
                    }),
                },
                Block::Unknown {
                    r#type: "call".into(),
                    raw: json!({
                        "type": "call",
                        "call": {
                            "id": "R0CALLCOPY",
                            "v1": {
                                "id": "R0CALLCOPY",
                                "title": "Release standup",
                                "join_url": "https://zoom.us/j/123456789"
                            }
                        }
                    }),
                },
                Block::Unknown {
                    r#type: "section".into(),
                    raw: json!({
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": "Deploy summary ready" }
                    }),
                },
            ],
            ..Default::default()
        };

        let block_actions: Rc<RefCell<Vec<serde_json::Value>>> = Rc::new(RefCell::new(Vec::new()));
        let block_actions_in = Rc::clone(&block_actions);
        let opens: Rc<RefCell<Vec<Ts>>> = Rc::new(RefCell::new(Vec::new()));
        let opens_in = Rc::clone(&opens);
        let suggests: Rc<RefCell<Vec<(ChannelId, Ts, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let suggests_in = Rc::clone(&suggests);
        let wf_reqs: Rc<RefCell<Vec<crate::blockkit::WorkflowDetailsRequest>>> =
            Rc::new(RefCell::new(Vec::new()));
        let wf_in = Rc::clone(&wf_reqs);
        let view_slot: Rc<RefCell<Option<gpui::Entity<SearchView>>>> = Rc::new(RefCell::new(None));
        let slot_in = Rc::clone(&view_slot);
        let ch_in = ch.clone();

        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = SearchView::new(fx, None, cx);
            view.update(cx, |s, cx| {
                s.set_block_suggestions_handler(
                    Rc::new(move |ev, _| {
                        suggests_in.borrow_mut().push((
                            ev.channel,
                            ev.message_ts,
                            ev.request.action_id,
                        ));
                    }),
                    cx,
                );
                s.set_workflow_details_handler(
                    Rc::new(move |req, _, _| {
                        wf_in.borrow_mut().push(req);
                    }),
                    cx,
                );
                let ws = s.workspace.clone();
                s.query = "deploy".into();
                s.local_results.push(UnifiedSearchHit {
                    workspace: ws,
                    workspace_name: None,
                    channel: ch_in.clone(),
                    channel_name: Some("general".into()),
                    user_name: Some("Alice".into()),
                    message: msg,
                    deleted: false,
                    rank: None,
                    kind: SearchHitKind::Message,
                    transcript_excerpt: None,
                    transcript_file_id: None,
                    semantic_score: None,
                });
                cx.notify();
            });
            cx.subscribe(&view, move |_, _, ev: &SearchEvent, _| match ev {
                SearchEvent::MessageAction {
                    action: MessageAction::BlockAction { action, .. },
                    ..
                } => {
                    block_actions_in.borrow_mut().push(action.clone());
                }
                SearchEvent::Open { ts, .. } | SearchEvent::OpenInWorkspace { ts, .. } => {
                    opens_in.borrow_mut().push(ts.clone());
                }
                _ => {}
            })
            .detach();
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_slot.borrow_mut().take().expect("mounted SearchView");
        vcx.run_until_parked();

        // 1. Checkbox toggles persisted BlockKitState across clicks without triggering Open.
        let chk_pt = vcx
            .debug_bounds("bk-1700033333.000100/act_blk/chk1-canary")
            .expect("checkbox rendered inside SearchView hit")
            .center();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        {
            let fired = block_actions.borrow();
            assert_eq!(fired.len(), 2);
            assert_eq!(
                fired[0]["selected_options"].as_array().map(Vec::len),
                Some(1)
            );
            assert_eq!(
                fired[1]["selected_options"].as_array().map(Vec::len),
                Some(0)
            );
        }
        assert!(
            opens.borrow().is_empty(),
            "clicking Block Kit checkbox in SearchView must NOT trigger SearchEvent::Open"
        );

        // 2. Block Kit button click dispatches BlockAction without triggering Open.
        let btn_pt = vcx
            .debug_bounds("bk-1700033333.000100/act_blk/btn_ship")
            .expect("button rendered inside SearchView hit")
            .center();
        vcx.simulate_click(btn_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(block_actions.borrow().len(), 3);
        assert!(
            opens.borrow().is_empty(),
            "clicking Block Kit button in SearchView must NOT trigger SearchEvent::Open"
        );

        // 3. Datepicker trigger and calendar month controls stop propagation without triggering Open.
        let dp_pt = vcx
            .debug_bounds("bk-1700033333.000100/act_blk/dp1")
            .expect("datepicker trigger rendered inside SearchView hit")
            .center();
        vcx.simulate_click(dp_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            opens.borrow().is_empty(),
            "clicking datepicker trigger in SearchView must NOT trigger SearchEvent::Open"
        );
        let next_month_pt = vcx
            .debug_bounds("bk-cal-next-1700033333.000100/act_blk/dp1")
            .expect("datepicker calendar next-month button rendered after trigger click")
            .center();
        vcx.simulate_click(next_month_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            opens.borrow().is_empty(),
            "clicking datepicker next-month button in SearchView must NOT trigger SearchEvent::Open"
        );
        // Close calendar so controls below stay within the test viewport.
        vcx.simulate_click(dp_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            opens.borrow().is_empty(),
            "closing datepicker trigger in SearchView must NOT trigger SearchEvent::Open"
        );

        // 4. External select early-return (`min_query_length`), query input focus click, and live
        //    Search button click all stop propagation without triggering Open.
        let ext_pt = vcx
            .debug_bounds("bk-ext-load-1700033333.000100/b_ext/a_ext")
            .expect("external_select button rendered inside SearchView hit")
            .center();
        vcx.simulate_click(ext_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            suggests.borrow().is_empty(),
            "short query must early-return before invoking on_block_suggestions"
        );
        assert!(
            opens.borrow().is_empty(),
            "early-returning external_select Search click must NOT trigger SearchEvent::Open"
        );
        let ext_query_pt = vcx
            .debug_bounds("bk-ext-query-1700033333.000100/b_ext/a_ext")
            .expect("external_select query input rendered inside SearchView hit")
            .center();
        vcx.simulate_click(ext_query_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            opens.borrow().is_empty(),
            "clicking external_select query input in SearchView must NOT trigger SearchEvent::Open"
        );
        vcx.simulate_keystrokes("a b");
        vcx.run_until_parked();
        vcx.simulate_click(ext_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            suggests.borrow().as_slice(),
            &[(ch, ts.clone(), "a_ext".to_owned())]
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking external_select search in SearchView must NOT trigger SearchEvent::Open"
        );

        // 5. Workflow info/copy buttons and Call copy button stop propagation without triggering Open.
        let wf_pt = vcx
            .debug_bounds("bk-wf-info-1700033333.000100-38")
            .expect("workflow info button rendered inside SearchView hit")
            .center();
        vcx.simulate_click(wf_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(wf_reqs.borrow().len(), 1);
        assert_eq!(
            wf_reqs.borrow()[0].trigger_id.as_deref(),
            Some("Ft09SEARCH")
        );
        assert!(
            opens.borrow().is_empty(),
            "clicking workflow details in SearchView must NOT trigger SearchEvent::Open"
        );
        let wf_copy_pt = vcx
            .debug_bounds("bk-wf-copy-1700033333.000100-38")
            .expect("workflow copy button rendered inside SearchView hit")
            .center();
        vcx.simulate_click(wf_copy_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            opens.borrow().is_empty(),
            "clicking workflow copy button in SearchView must NOT trigger SearchEvent::Open"
        );
        let call_copy_pt = vcx
            .debug_bounds("bk-call-copy-1700033333.000100-3")
            .expect("call copy button rendered inside SearchView hit")
            .center();
        vcx.simulate_click(call_copy_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(
            opens.borrow().is_empty(),
            "clicking call copy button in SearchView must NOT trigger SearchEvent::Open"
        );

        // 6. Clicking plain non-interactive card header or body text STILL emits SearchEvent::Open.
        let header_pt = vcx
            .debug_bounds("search-hit-header-0")
            .expect("search hit header rendered")
            .center();
        vcx.simulate_click(header_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            opens.borrow().as_slice(),
            std::slice::from_ref(&ts),
            "clicking search hit header must emit SearchEvent::Open"
        );
        let body_pt = vcx
            .debug_bounds("msg-para-1700033333.000100-t0-0")
            .expect("plain section body text rendered inside SearchView hit")
            .center();
        vcx.simulate_click(body_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            opens.borrow().as_slice(),
            &[ts.clone(), ts],
            "clicking plain body text on a search hit must emit SearchEvent::Open"
        );

        // 7. Workspace switch and query reset clear SearchView's BlockKitState.
        vcx.update(|_, cx| {
            let kit = view.update(cx, |s, cx| {
                s.set_call_info(
                    "R0SEARCH".into(),
                    slackless_core::api::CallInfo {
                        id: "R0SEARCH".into(),
                        title: Some("Review".into()),
                        ..Default::default()
                    },
                    cx,
                );
                s.block_kit_for_test(cx)
            });
            assert!(kit.read(cx).call_info("R0SEARCH").is_some());

            view.update(cx, |s, cx| {
                s.set_workspace(TeamId::from("T0OTHER"), cx);
                let _ = s.block_kit_for_test(cx);
            });
            assert!(
                kit.read(cx).call_info("R0SEARCH").is_none(),
                "set_workspace must clear SearchView BlockKitState"
            );

            view.update(cx, |s, cx| {
                s.set_call_info(
                    "R0SEARCH2".into(),
                    slackless_core::api::CallInfo {
                        id: "R0SEARCH2".into(),
                        title: Some("Followup".into()),
                        ..Default::default()
                    },
                    cx,
                );
            });
            assert!(kit.read(cx).call_info("R0SEARCH2").is_some());

            view.update(cx, |s, cx| {
                s.run("other-query".into(), cx);
                let _ = s.block_kit_for_test(cx);
            });
            assert!(
                kit.read(cx).call_info("R0SEARCH2").is_none(),
                "resetting SearchView query must clear BlockKitState"
            );
        });
    }

    #[gpui::test]
    fn search_remote_messages_and_files_virtualize_150_plus_rows_and_splice_on_load_more(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::api::{RemoteFilePage, RemoteMessageHit, RemoteMessagePage};
        use slackless_core::types::{File, FileId};

        use super::state::{SearchSource, SearchTab};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let ch = fx.channels[0].id.clone();
        let me = fx.self_user.clone();
        let fx = Arc::new(fx);

        let mounted: Rc<RefCell<Option<gpui::Entity<SearchView>>>> = Rc::new(RefCell::new(None));
        let slot = Rc::clone(&mounted);
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(500.)),
            move |window, cx| {
                let view = SearchView::new(fx, None, cx);
                *slot.borrow_mut() = Some(view.clone());
                gpui_kit::base::Root::new(view, window, cx)
            },
        );
        let view = mounted.borrow_mut().take().expect("mounted SearchView");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let make_msg_hit = |i: usize| RemoteMessageHit {
            channel: ch.clone(),
            channel_name: Some("general".into()),
            message: Message {
                ts: Ts::from(format!("1700050{i:03}.000100")),
                user: Some(me.clone()),
                text: format!("Remote virtualized message hit #{i} with searchable content"),
                ..Default::default()
            },
        };

        // 1. Load page 1 with 150 remote message hits (total 200, 2 pages).
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.run("virtualized".into(), cx);
                v.set_source(SearchSource::Remote, cx);
                let sort = v.api_sort();
                let page1: Vec<_> = (0..150).map(make_msg_hit).collect();
                v.set_remote_messages(
                    "virtualized",
                    sort,
                    1,
                    Ok(RemoteMessagePage {
                        hits: page1,
                        total: 200,
                        page: 1,
                        page_count: 2,
                    }),
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        // Only visible rows + overdraw are rendered, never all 150 hits.
        assert!(
            vcx.debug_bounds("search-hit-0").is_some(),
            "first remote hit must render initially"
        );
        assert!(
            vcx.debug_bounds("search-hit-140").is_none(),
            "far off-screen remote hit 140 must be virtualized out of the initial render"
        );
        let rendered_count = (0..150)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("search-hit-{i}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            rendered_count < 40,
            "expected far fewer than 150 remote hits rendered in a 500px viewport, got {rendered_count}"
        );
        vcx.read(|cx| {
            assert_eq!(
                view.read(cx).remote_messages_list.item_count(),
                151,
                "150 hits + 1 Load more footer expected before final page"
            );
        });

        // 2. Scroll down to hit 60, then append page 2 (50 more hits) via `set_remote_messages`
        //    and verify `splice` preserves scroll position instead of jumping back to top.
        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.remote_messages_list.scroll_to(gpui::ListOffset {
                    item_ix: 60,
                    offset_in_item: gpui::px(0.),
                });
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-hit-60").is_some(),
            "scrolled-to remote hit 60 must render"
        );
        assert!(
            vcx.debug_bounds("search-hit-0").is_none(),
            "hit 0 must be scrolled out of viewport at item 60"
        );
        let before_top = vcx.read(|cx| view.read(cx).remote_messages_list.logical_scroll_top());
        assert!(
            before_top.item_ix >= 55,
            "precondition: expected scroll anchor near 60, got {before_top:?}"
        );

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let sort = v.api_sort();
                let page2: Vec<_> = (150..200).map(make_msg_hit).collect();
                v.set_remote_messages(
                    "virtualized",
                    sort,
                    2,
                    Ok(RemoteMessagePage {
                        hits: page2,
                        total: 200,
                        page: 2,
                        page_count: 2,
                    }),
                    cx,
                );
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let after_top = vcx.read(|cx| view.read(cx).remote_messages_list.logical_scroll_top());
        assert_eq!(
            after_top.item_ix, before_top.item_ix,
            "Load more splice must preserve scroll item_ix ({before_top:?} -> {after_top:?})"
        );
        assert!(
            vcx.debug_bounds("search-hit-60").is_some(),
            "anchored hit 60 must remain visible after Load more splice"
        );
        vcx.read(|cx| {
            assert_eq!(
                view.read(cx).remote_messages_list.item_count(),
                200,
                "final page splice must replace the trailing Load more footer with the 50 new hits"
            );
        });

        // Scrolling to the newly appended tail renders hit 195 cleanly.
        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.remote_messages_list.scroll_to(gpui::ListOffset {
                    item_ix: 195,
                    offset_in_item: gpui::px(0.),
                });
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-hit-195").is_some(),
            "newly appended remote hit 195 must render when scrolled into view"
        );

        // 3. Same virtualization + Load more `splice` verification for the Files tab.
        let make_file = |i: usize| File {
            id: FileId::from(format!("F_VIRT_{i:03}")),
            name: Some(format!("spec-{i:03}.pdf")),
            title: Some(format!("Architecture Spec #{i}")),
            filetype: Some("pdf".into()),
            pretty_type: Some("PDF".into()),
            size: Some(4096),
            user: Some(me.clone()),
            ..Default::default()
        };
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_tab(SearchTab::Files, cx);
                let sort = v.api_sort();
                let page1: Vec<_> = (0..150).map(make_file).collect();
                v.set_remote_files(
                    "virtualized",
                    sort,
                    1,
                    Ok(RemoteFilePage {
                        files: page1,
                        total: 180,
                        page: 1,
                        page_count: 2,
                    }),
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-file-0").is_some(),
            "first remote file must render initially"
        );
        assert!(
            vcx.debug_bounds("search-file-140").is_none(),
            "off-screen remote file 140 must be virtualized out initially"
        );

        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.files_list.scroll_to(gpui::ListOffset {
                    item_ix: 60,
                    offset_in_item: gpui::px(0.),
                });
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        let files_before_top = vcx.read(|cx| view.read(cx).files_list.logical_scroll_top());
        assert!(
            files_before_top.item_ix >= 55,
            "precondition: files scroll anchor near 60, got {files_before_top:?}"
        );

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let sort = v.api_sort();
                let page2: Vec<_> = (150..180).map(make_file).collect();
                v.set_remote_files(
                    "virtualized",
                    sort,
                    2,
                    Ok(RemoteFilePage {
                        files: page2,
                        total: 180,
                        page: 2,
                        page_count: 2,
                    }),
                    cx,
                );
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        let files_after_top = vcx.read(|cx| view.read(cx).files_list.logical_scroll_top());
        assert_eq!(
            files_after_top.item_ix, files_before_top.item_ix,
            "Files Load more splice must preserve scroll item_ix ({files_before_top:?} -> {files_after_top:?})"
        );
        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.files_list.scroll_to(gpui::ListOffset {
                    item_ix: 175,
                    offset_in_item: gpui::px(0.),
                });
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-file-175").is_some(),
            "newly appended remote file 175 must render when scrolled into view"
        );
    }

    #[gpui::test]
    fn search_uniform_channels_and_people_virtualize_150_plus_items_and_reset_scroll(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::types::{
            ChannelId, Conversation, Profile, TeamId, TopicPurpose, User, UserId,
        };

        use super::state::SearchTab;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let channels: Vec<Conversation> = (0..160)
            .map(|i| Conversation {
                id: ChannelId::from(format!("C_VIRT_{i:03}")),
                name: Some(format!("channel-{i:03}")),
                is_channel: true,
                purpose: (i % 2 == 1).then(|| TopicPurpose {
                    value: format!("Purpose description for channel {i:03}"),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        let people: Vec<User> = (0..160)
            .map(|i| User {
                id: UserId::from(format!("U_VIRT_{i:03}")),
                name: format!("person_{i:03}"),
                real_name: Some(format!("Person {i:03}")),
                profile: Profile {
                    display_name: Some(format!("Person {i:03}")),
                    real_name: Some(format!("Person {i:03}")),
                    title: (i % 2 == 1).then(|| format!("Staff Engineer #{i:03}")),
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();

        let mut fx = crate::fixtures::load();
        fx.channels = channels.clone();
        fx.directory.clear();
        fx.replace_users(people.clone());
        let fx = Arc::new(fx);

        let mounted: Rc<RefCell<Option<gpui::Entity<SearchView>>>> = Rc::new(RefCell::new(None));
        let slot = Rc::clone(&mounted);
        let win = cx.open_window(
            gpui::size(gpui::px(900.), gpui::px(500.)),
            move |window, cx| {
                let view = SearchView::new(fx, None, cx);
                *slot.borrow_mut() = Some(view.clone());
                gpui_kit::base::Root::new(view, window, cx)
            },
        );
        let view = mounted.borrow_mut().take().expect("mounted SearchView");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // 1. Channels tab with 160 rows virtualizes off-screen rows and keeps uniform row heights
        //    whether a channel has a description or not.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.cached_channels = channels.clone();
                v.cached_people = people.clone();
                v.cached_query = v.query.clone();
                v.cached_fixtures = Arc::clone(&v.fixtures);
                v.set_tab(SearchTab::Channels, cx);
            });
            let _ = window.draw(cx);
        });
        let ch0 = vcx
            .debug_bounds("search-ch-0")
            .expect("first channel row must render");
        let ch1 = vcx
            .debug_bounds("search-ch-1")
            .expect("second channel row must render");
        assert!(
            (ch0.size.height - ch1.size.height).abs() <= gpui::px(1.),
            "uniform_list channel rows must have identical height with/without description ({:?} vs {:?})",
            ch0.size.height,
            ch1.size.height
        );
        assert!(
            vcx.debug_bounds("search-ch-140").is_none(),
            "off-screen channel row 140 must be virtualized out initially"
        );

        // Scroll down to row 130 -> row 130 renders and row 0 moves out of viewport.
        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.channels_scroll
                    .scroll_to_item(130, gpui::ScrollStrategy::Top);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-ch-130").is_some(),
            "scrolled-to channel row 130 must render"
        );
        assert!(
            vcx.debug_bounds("search-ch-0").is_none(),
            "channel row 0 must be scrolled out when viewing row 130"
        );

        // 2. Switching to People tab renders from row 0, virtualizes 160 people, and switching
        //    back to Channels resets Channels scroll back to top.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_tab(SearchTab::People, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-person-0").is_some(),
            "first person row must render on People tab"
        );
        assert!(
            vcx.debug_bounds("search-person-140").is_none(),
            "off-screen person row 140 must be virtualized out initially"
        );

        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.people_scroll
                    .scroll_to_item(130, gpui::ScrollStrategy::Top);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-person-130").is_some(),
            "scrolled-to person row 130 must render"
        );
        assert!(
            vcx.debug_bounds("search-person-0").is_none(),
            "person row 0 must be scrolled out when viewing row 130"
        );

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_tab(SearchTab::Channels, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-ch-0").is_some(),
            "switching back to Channels tab must reset scroll to top"
        );

        // 3. Query change resets scroll to top even when staying on Channels.
        vcx.update(|window, cx| {
            view.update(cx, |v, _| {
                v.channels_scroll
                    .scroll_to_item(120, gpui::ScrollStrategy::Top);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("search-ch-120").is_some());
        assert!(vcx.debug_bounds("search-ch-0").is_none());

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.query = "channel".into();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-ch-0").is_some(),
            "changing query must reset Channels scroll to top"
        );

        // 4. Workspace switch resets People scroll back to top.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.cached_people = people.clone();
                v.cached_query = v.query.clone();
                v.cached_fixtures = Arc::clone(&v.fixtures);
                v.set_tab(SearchTab::People, cx);
            });
            let _ = window.draw(cx);
            view.update(cx, |v, _| {
                v.people_scroll
                    .scroll_to_item(120, gpui::ScrollStrategy::Top);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("search-person-120").is_some());
        assert!(vcx.debug_bounds("search-person-0").is_none());

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_workspace(TeamId::from("T0OTHER"), cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("search-person-0").is_some(),
            "switching workspace must reset People scroll to top"
        );
    }
}
