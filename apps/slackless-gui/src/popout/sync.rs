//! Store reload, revision watching, fixture seeding, and huddle thread synchronization for
//! popped-out secondary windows.

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::gpui::{App, Context, px};
use slackless_core::types::{Message, Ts};
use slackless_core::{ChannelCommand, MessagingCommand};

use crate::fixtures::Fixtures;

use super::{HuddleDrawer, PopoutKind, PopoutWindow};

impl PopoutWindow {
    pub(crate) fn reload_from_store(&mut self, cx: &mut Context<Self>) {
        match &self.kind {
            PopoutKind::Activity { source, .. } => {
                if let Some(feed) = source.upgrade() {
                    self.activity_rows = feed.read(cx).snapshot_for_popout(cx);
                    cx.notify();
                }
                return;
            }
            PopoutKind::Later { source, .. } => {
                if let Some(later) = source.upgrade() {
                    self.later_items = later.read(cx).items_for_popout();
                    cx.notify();
                }
                return;
            }
            PopoutKind::Files { source, .. } => {
                if let Some(page) = source.upgrade() {
                    self.files_items = page.read(cx).snapshot_for_popout();
                    cx.notify();
                }
                return;
            }
            PopoutKind::Huddle { .. } => {
                if self.huddle_drawer == Some(HuddleDrawer::Thread) {
                    self.refresh_huddle_thread_async(cx);
                    self.maybe_fetch_huddle_thread(cx);
                    cx.notify();
                }
                return;
            }
            PopoutKind::Canvas { .. } => return,
            PopoutKind::Conversation { .. } | PopoutKind::Thread { .. } => {}
        }
        if let (Some(store), Some(team)) = (self.store.clone(), self.team.clone()) {
            let query = match &self.kind {
                PopoutKind::Conversation { channel, .. } => (channel.clone(), None),
                PopoutKind::Thread {
                    channel, thread_ts, ..
                } => (channel.clone(), Some(thread_ts.clone())),
                _ => return,
            };
            let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
            self.reload_gen = self.reload_gen.wrapping_add(1);
            let generation = self.reload_gen;
            cx.spawn(async move |this, cx| {
                let fresh = cx
                    .background_executor()
                    .spawn(async move {
                        let Ok(guard) = store.lock() else {
                            return None;
                        };
                        let rows = match query.1 {
                            Some(thread_ts) => guard.thread_replies(&team, &query.0, &thread_ts),
                            None => guard.contiguous_channel_history(&team, &query.0, None, 200),
                        };
                        rows.ok().map(|list| {
                            list.into_iter()
                                .filter(|r| show_deleted || !r.deleted)
                                .map(|mut r| {
                                    if r.deleted {
                                        r.message.extra.insert(
                                            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
                                            serde_json::Value::Bool(true),
                                        );
                                    }
                                    r.message
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .await;
                if let Some(fresh) = fresh {
                    let _ = this.update(cx, |win, cx| {
                        if win.reload_gen != generation {
                            return;
                        }
                        win.apply_refreshed_messages(fresh, cx);
                    });
                }
            })
            .detach();
            return;
        }
        let fresh = load_fixture_messages(&self.kind, &self.fixtures);
        self.apply_refreshed_messages(fresh, cx);
    }

    /// Whether the virtualized message list viewport is currently at or near the bottom tail so
    /// newly arriving live messages should auto-follow to the end.
    pub(super) fn is_scrolled_near_bottom(&self) -> bool {
        const NEAR_BOTTOM_PX: f32 = 48.;
        let count = self.list_state.item_count();
        if count == 0 {
            return true;
        }
        // `scroll_to_end()` parks the logical anchor at `item_count` until the next layout pass.
        if self.list_state.logical_scroll_top().item_ix >= count {
            return true;
        }
        let viewport = self.list_state.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return false;
        }
        let Some(last_bounds) = self.list_state.bounds_for_item(count - 1) else {
            return false;
        };
        let remaining_px = self.list_state.max_offset_for_scrollbar().y
            + self.list_state.scroll_px_offset_for_scrollbar().y;
        last_bounds.bottom() - viewport.bottom() <= px(NEAR_BOTTOM_PX)
            && remaining_px <= px(NEAR_BOTTOM_PX)
    }

    pub(super) fn apply_refreshed_messages(&mut self, fresh: Vec<Message>, cx: &mut Context<Self>) {
        // Compare full message equality so remote edits, reactions, and pins always refresh.
        if fresh == self.messages {
            return;
        }
        // Record timestamps whose message payload mutated in place (edit, reaction, pin, reply
        // count) so unchanged-identity virtualized rows drop stale cached heights.
        let prev_by_ts: HashMap<&Ts, &Message> = self.messages.iter().map(|m| (&m.ts, m)).collect();
        let mut changed_ts: Vec<Ts> = Vec::new();
        for msg in &fresh {
            if let Some(old) = prev_by_ts.get(&msg.ts)
                && *old != msg
            {
                changed_ts.push(msg.ts.clone());
            }
        }
        let was_empty = self.messages.is_empty();
        let was_at_bottom = was_empty || self.is_scrolled_near_bottom();
        // Only scroll to bottom when a newer message arrived at the tail (never when the last
        // message was deleted) and the reader was already at/near the bottom.
        let appended = match (self.messages.last(), fresh.last()) {
            (None, Some(_)) => true,
            (Some(old_last), Some(new_last)) => new_last.ts > old_last.ts,
            _ => false,
        };
        self.messages = fresh;
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_rows(show_deleted, was_empty);
        for ts in &changed_ts {
            self.invalidate_row_for_ts(ts);
        }
        if appended && was_at_bottom && !self.rows.is_empty() {
            self.list_state.scroll_to_end();
        }
        cx.notify();
    }

    pub(super) fn maybe_fetch_huddle_thread(&mut self, cx: &App) {
        if self.huddle_drawer != Some(HuddleDrawer::Thread) {
            return;
        }
        let Some((channel, Some(root_ts))) = self.huddle_thread_target(cx) else {
            return;
        };
        if self.huddle_thread_fetched.as_ref() == Some(&root_ts) {
            return;
        }
        self.huddle_thread_fetched = Some(root_ts.clone());
        (self.send)(
            MessagingCommand::OpenThread {
                channel,
                thread_ts: root_ts,
            }
            .into(),
        );
    }

    /// Re-fetch latest history or thread replies from Slack after an RTM reconnect so open
    /// popouts do not stay stale across offline gaps or laptop sleep.
    pub(crate) fn resync_on_reconnect(&mut self, cx: &mut Context<Self>) {
        if self.fixtures.sample {
            return;
        }
        match &self.kind {
            PopoutKind::Conversation { channel, .. } => {
                (self.send)(ChannelCommand::FetchLatestHistory(channel.clone()).into());
            }
            PopoutKind::Thread {
                channel, thread_ts, ..
            } => {
                (self.send)(
                    MessagingCommand::OpenThread {
                        channel: channel.clone(),
                        thread_ts: thread_ts.clone(),
                    }
                    .into(),
                );
            }
            PopoutKind::Huddle { .. } => {
                if self.huddle_drawer == Some(HuddleDrawer::Thread)
                    && let Some((channel, Some(root_ts))) = self.huddle_thread_target(cx)
                {
                    self.huddle_thread_fetched = Some(root_ts.clone());
                    (self.send)(
                        MessagingCommand::OpenThread {
                            channel,
                            thread_ts: root_ts,
                        }
                        .into(),
                    );
                }
            }
            PopoutKind::Activity { .. }
            | PopoutKind::Later { .. }
            | PopoutKind::Canvas { .. }
            | PopoutKind::Files { .. } => {}
        }
    }

    /// Push a refreshed [`Fixtures`] snapshot (newly resolved users, emoji, bots, presence, and
    /// channels) into this popout window and its interactive child entities.
    pub(crate) fn update_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures.clone();
        self.body_cache.borrow_mut().clear();
        if let Some(composer) = &self.composer {
            composer.update(cx, |c, cx| c.set_fixtures(fixtures.clone(), cx));
        }
        if let Some(picker) = &self.emoji_picker {
            picker.update(cx, |p, cx| p.set_fixtures(fixtures.clone(), cx));
        }
        if let Some(viewer) = &self.image_viewer {
            viewer.update(cx, |v, cx| v.set_fixtures(fixtures, cx));
        }
        let count = self.list_state.item_count();
        if count > 0 {
            self.list_state.remeasure_items(0..count);
        }
        cx.notify();
    }
}

pub(super) fn load_fixture_messages(kind: &PopoutKind, fixtures: &Fixtures) -> Vec<Message> {
    match kind {
        PopoutKind::Conversation { channel, .. } => {
            fixtures.messages.get(channel).cloned().unwrap_or_default()
        }
        PopoutKind::Thread {
            channel, thread_ts, ..
        } => fixtures
            .threads
            .get(&(channel.clone(), thread_ts.clone()))
            .cloned()
            .unwrap_or_default(),
        PopoutKind::Activity { .. }
        | PopoutKind::Later { .. }
        | PopoutKind::Canvas { .. }
        | PopoutKind::Files { .. }
        | PopoutKind::Huddle { .. } => Vec::new(),
    }
}
