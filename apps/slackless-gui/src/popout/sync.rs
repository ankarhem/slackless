//! Store reload, revision watching, fixture seeding, and huddle thread synchronization for
//! popped-out secondary windows.

use gpui_kit::gpui::{App, Context};
use slackless_core::MessagingCommand;
use slackless_core::types::Message;

use crate::fixtures::Fixtures;

use super::{HuddleDrawer, PopoutKind, PopoutWindow};

impl PopoutWindow {
    pub(super) fn reload_from_store(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn apply_refreshed_messages(&mut self, fresh: Vec<Message>, cx: &mut Context<Self>) {
        // Compare full message equality so remote edits, reactions, and pins always refresh.
        if fresh == self.messages {
            return;
        }
        // Only scroll to bottom when a newer message arrived at the tail (never when the last
        // message was deleted).
        let appended = match (self.messages.last(), fresh.last()) {
            (None, Some(_)) => true,
            (Some(old_last), Some(new_last)) => new_last.ts > old_last.ts,
            _ => false,
        };
        self.messages = fresh;
        if appended {
            self.scroll.scroll_to_bottom();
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
