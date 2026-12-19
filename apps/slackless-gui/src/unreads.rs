//! The All Unreads view (Slack's `p-unreads_view`, Cmd+Shift+A and the Home sidebar's
//! "Unreads" row): every conversation with unread messages as one collapsible card - the
//! conversation header with its mention pill and unread count, then the unread messages
//! themselves, oldest first, rendered like any transcript row with working links
//! (@mentions and their hover cards, #channels, URLs). "Mark as Read" moves Slack's read
//! cursor to the group's newest message through the root's existing mark path; "Mark All
//! Messages Read" routes through the root too, so the user's confirmation preference
//! holds.
//!
//! Data: the sidebar's own unread order picks the channels; each group derives from the
//! bundled workspace or the live snapshot ([`local_groups`]), and live mode re-reads the
//! local store off the UI thread ([`store_groups`]) with `client.counts`' read cursors. A
//! channel Slack counts unread whose stored rows lag shows a placeholder line instead -
//! opening the conversation loads them, as in Slack. Muted conversations stay out unless
//! they mention the signed-in user.
//!
//! `UnreadsView::new(Arc<Fixtures>, &mut App) -> Entity<UnreadsView>`
//! `UnreadsView::show_local / show_store / set_fixtures`
//! emits `UnreadsEvent::OpenConversation(ChannelId)` / `OpenLink(LinkTarget)`
//! / `MarkRead { channel, ts }` / `MarkAllRead`

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Enter, InputEvent, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _,
    FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, div, px,
};
use slackless_core::NotifyLevel;
use slackless_core::store::Store;
use slackless_core::types::{ChannelId, ConversationKind, Message, TeamId, Ts};

use crate::actions::{self, ActionHandler, ActionSet, MenuOrigin, MessageAction};
use crate::avatars::conversation_avatar;
use crate::fixtures::Fixtures;
use crate::messages::{
    LinkHandler, LinkTarget, day_label, message_row_linked, reply_bar, same_group,
};
use crate::sidebar::mentions_user;

/// Channel-level rows scanned per conversation in live mode; beyond it the conversation is
/// read where it stands.
const STORE_SCAN_LIMIT: usize = 100;

/// One conversation's unread messages, as one card.
#[derive(Clone)]
pub struct UnreadGroup {
    pub channel: ChannelId,
    /// The unread messages, oldest first: reading top to bottom is reading them in order.
    pub messages: Vec<Message>,
    /// Where "Mark as Read" moves the read cursor: the newest unread timestamp. Falls back
    /// to `client.counts`' `latest` while neither the snapshot nor the store has that
    /// message, and never sits behind it (a stale row would leave Slack's own cursor short
    /// of the real newest message).
    pub newest_ts: Ts,
    pub mention_count: u32,
}

/// Whether a message renders in the view at all: metadata rows never do, and nothing at or
/// behind the read cursor does.
fn unread_row(message: &Message, last_read: Option<&Ts>) -> bool {
    !message.hidden && !message.is_ephemeral && last_read.is_none_or(|read| message.ts > *read)
}

/// The unread groups of `order` (the sidebar's unread order) from the bundled workspace or
/// the live snapshot. One's own messages are read by definition, so they never group. A
/// conversation Slack counts unread whose rows lag (live snapshots keep channel histories
/// out) still groups, its newest timestamp from `client.counts`; a muted conversation only
/// groups while it mentions the signed-in user, as Slack lists it.
pub fn local_groups(fixtures: &Fixtures, order: &[ChannelId]) -> Vec<UnreadGroup> {
    let mut groups = Vec::new();
    for channel in order {
        let Some(conversation) = fixtures.conversation(channel) else {
            continue;
        };
        let counts = fixtures.counts.get(channel);
        let last_read = counts
            .and_then(|counts| counts.last_read.as_ref())
            .or(conversation.last_read.as_ref());
        let messages: Vec<Message> = fixtures
            .messages
            .get(channel)
            .into_iter()
            .flatten()
            .filter(|message| {
                unread_row(message, last_read)
                    && !message
                        .user
                        .as_ref()
                        .is_some_and(|user| *user == fixtures.self_user)
            })
            .cloned()
            .collect();
        let mention_count = counts.map_or_else(
            || {
                messages
                    .iter()
                    .filter(|message| mentions_user(message, &fixtures.self_user))
                    .count() as u32
            },
            |counts| counts.effective_mentions(),
        );
        if fixtures.notify_levels.get(channel) == Some(&NotifyLevel::Muted) && mention_count == 0 {
            continue;
        }
        let counted = counts.is_some_and(slackless_core::api::ConversationCounts::is_unread);
        let Some(newest_ts) = messages
            .last()
            .map(|message| message.ts.clone())
            .into_iter()
            .chain(counts.and_then(|counts| counts.latest.clone()))
            .max()
        else {
            continue;
        };
        if !messages.is_empty() || counted {
            groups.push(UnreadGroup {
                channel: channel.clone(),
                messages,
                newest_ts,
                mention_count,
            });
        }
    }
    groups
}

/// The live store's unread groups for `targets`: each channel Slack counts unread with its
/// read cursor, its newest message (`client.counts`) and its mention count. A channel whose
/// stored rows lag behind `latest` still groups - its card asks for the conversation to be
/// opened - and the read cursor still moves to `latest`.
pub fn store_groups(
    store: &Store,
    team: &TeamId,
    targets: &[(ChannelId, Option<Ts>, Option<Ts>, u32)],
) -> Vec<UnreadGroup> {
    let mut groups = Vec::new();
    for (channel, last_read, latest, mention_count) in targets {
        let Ok(rows) = store.channel_history(team, channel, None, STORE_SCAN_LIMIT) else {
            continue;
        };
        let messages: Vec<Message> = rows
            .iter()
            .filter(|row| !row.deleted && unread_row(&row.message, last_read.as_ref()))
            .map(|row| row.message.clone())
            .collect();
        // `latest` at or behind the cursor means Slack itself counts nothing unread there.
        let unread_latest = match (latest, last_read) {
            (Some(latest), Some(read)) => latest > read,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if messages.is_empty() && !unread_latest {
            continue;
        }
        let Some(newest_ts) = messages
            .last()
            .map(|message| message.ts.clone())
            .into_iter()
            .chain(latest.clone())
            .max()
        else {
            continue;
        };
        groups.push(UnreadGroup {
            channel: channel.clone(),
            messages,
            newest_ts,
            mention_count: *mention_count,
        });
    }
    groups
}

/// The store targets for the channels `groups` names: each one's read cursor, newest
/// message and mention count, as the snapshot's `client.counts` copy reported them.
pub fn store_targets(
    fixtures: &Fixtures,
    groups: &[UnreadGroup],
) -> Vec<(ChannelId, Option<Ts>, Option<Ts>, u32)> {
    groups
        .iter()
        .map(|group| {
            let counts = fixtures.counts.get(&group.channel);
            let last_read = counts
                .and_then(|counts| counts.last_read.clone())
                .or_else(|| {
                    fixtures
                        .conversation(&group.channel)
                        .and_then(|conversation| conversation.last_read.clone())
                });
            (
                group.channel.clone(),
                last_read,
                counts.and_then(|counts| counts.latest.clone()),
                group.mention_count,
            )
        })
        .collect()
}

/// Single-flight bookkeeping for the view's live store reads ([`store_groups`]): one read in
/// flight at a time, the refreshes asked for meanwhile folded into one more read after it, and
/// a read a newer refresh overtook (another workspace's, or a derivation shown without the
/// store since) dropped when it lands.
#[derive(Default)]
pub struct LiveRefresh {
    /// The newest refresh started; a read of an older generation was overtaken.
    generation: u64,
    /// The workspace whose read is in flight.
    in_flight: Option<TeamId>,
    /// Refreshes were asked for while that read was in flight.
    pending: bool,
}

impl LiveRefresh {
    /// Ask for a store read of `team`'s unreads: the generation to start it under, or `None`
    /// while that workspace's read is in flight (one more read follows it). A read in flight
    /// for another workspace is overtaken.
    pub fn request(&mut self, team: &TeamId) -> Option<u64> {
        if self.in_flight.as_ref() == Some(team) {
            self.pending = true;
            return None;
        }
        self.generation += 1;
        self.in_flight = Some(team.clone());
        self.pending = false;
        Some(self.generation)
    }

    /// The view was just derived without the store (the bundled workspace's groups): a read
    /// still in flight must not land over it.
    pub fn overtake(&mut self) {
        self.generation += 1;
        self.in_flight = None;
        self.pending = false;
    }

    /// The read started under `generation` finished: `None` when a newer refresh overtook it
    /// (its result is dropped), else whether refreshes asked for meanwhile need one more read.
    pub fn land(&mut self, generation: u64) -> Option<bool> {
        if generation != self.generation {
            return None;
        }
        self.in_flight = None;
        Some(std::mem::take(&mut self.pending))
    }
}

/// What the All Unreads view asks the root for.
pub enum UnreadsEvent {
    /// A card's conversation (its name, or the placeholder of a channel without rows) was
    /// clicked: open it.
    OpenConversation(ChannelId),
    /// A message's reply-count chip was clicked: open the thread in its conversation.
    OpenThread { channel: ChannelId, thread_ts: Ts },
    /// A link inside a message (@mention, #channel, URL) was activated.
    OpenLink(LinkTarget),
    /// The group's "Mark as Read" (or Esc): move the read cursor to `ts`.
    MarkRead { channel: ChannelId, ts: Ts },
    /// Quick inline reply sent directly from an unread card (`F-CORE-031`).
    Reply { channel: ChannelId, text: String },
    /// A message-level action triggered from an unread row's hover toolbar, reaction chips,
    /// image click, or context menu (react, reply in thread, save, pin, copy, forward, etc.).
    MessageAction {
        channel: ChannelId,
        message: Box<Message>,
        action: MessageAction,
    },
    /// "Mark All Messages Read": the root runs it through the user's confirmation setting.
    MarkAllRead,
}

/// Sort order for the All Unreads sections, matching Slack's header dropdown.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum UnreadsSort {
    #[default]
    Recommended,
    Newest,
    Oldest,
    Alphabetical,
}

impl UnreadsSort {
    fn label(self) -> &'static str {
        match self {
            Self::Recommended => "Sorted by recommended order",
            Self::Newest => "Sorted by newest",
            Self::Oldest => "Sorted by oldest",
            Self::Alphabetical => "Sorted alphabetically",
        }
    }

    fn menu_label(self) -> &'static str {
        match self {
            Self::Recommended => "Recommended order",
            Self::Newest => "Newest first",
            Self::Oldest => "Oldest first",
            Self::Alphabetical => "Alphabetical",
        }
    }
}

struct QuickReply {
    channel: ChannelId,
    input: Entity<TextareaState>,
    _subscription: Subscription,
}

pub struct UnreadsView {
    fixtures: Arc<Fixtures>,
    groups: Vec<UnreadGroup>,
    /// Channel order last delivered to `set_groups`, restored by `UnreadsSort::Recommended`.
    recommended_order: Vec<ChannelId>,
    /// True during the very first live store read before any groups have landed.
    loading: bool,
    /// Conversations whose cards the user collapsed.
    collapsed: HashSet<ChannelId>,
    /// The keyboard-focused group (Up/Down move it, Left/Right fold it, Esc marks it read).
    focused: Option<usize>,
    /// Scroll handle for `"unreads-scroll"` so keyboard Up/Down keeps the focused card in view.
    scroll: ScrollHandle,
    /// Active sort order for unread sections.
    sort: UnreadsSort,
    /// Active inline reply composer on one unread card (`F-CORE-031`).
    replying: Option<QuickReply>,
    /// Thread currently open in the right-hand panel so its root row carries Slack's tint.
    open_thread: Option<(ChannelId, Ts)>,
    /// Message timestamps currently saved for later (mirrored from `LaterView`).
    saved: HashSet<Ts>,
}

impl EventEmitter<UnreadsEvent> for UnreadsView {}

impl UnreadsView {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<UnreadsView> {
        cx.new(|_| UnreadsView {
            fixtures,
            groups: Vec::new(),
            recommended_order: Vec::new(),
            loading: false,
            collapsed: HashSet::new(),
            focused: None,
            scroll: ScrollHandle::new(),
            sort: UnreadsSort::Recommended,
            replying: None,
            open_thread: None,
            saved: HashSet::new(),
        })
    }

    /// Compute the `conversations.mark` cursor strictly before `ts` inside `channel`'s unread
    /// group (so `ts` itself remains unread, matching `MessageList::mark_unread`).
    pub fn cursor_before(&self, channel: &ChannelId, ts: &Ts) -> Ts {
        self.groups
            .iter()
            .find(|group| group.channel == *channel)
            .and_then(|group| {
                group
                    .messages
                    .iter()
                    .take_while(|message| &message.ts < ts)
                    .last()
                    .map(|message| message.ts.clone())
            })
            .unwrap_or_else(|| crate::threads_cards::ts_just_before(ts))
    }

    /// Replace the set of saved message timestamps shown with Slack's saved banner/tint.
    pub fn replace_saved(&mut self, saved: HashSet<Ts>, cx: &mut Context<Self>) {
        if self.saved != saved {
            self.saved = saved;
            cx.notify();
        }
    }

    /// Optimistically toggle `name` reaction on `(channel, ts)` inside the unread groups.
    /// Returns `Some(true)` if added, `Some(false)` if removed, `None` if message wasn't present.
    pub fn toggle_reaction(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let me = self.fixtures.self_user.clone();
        let group = self.groups.iter_mut().find(|g| g.channel == *channel)?;
        let msg = group.messages.iter_mut().find(|m| m.ts == *ts)?;
        let added = actions::toggle_reaction(msg, &me, name);
        cx.notify();
        Some(added)
    }

    /// Optimistically toggle pinned status on `(channel, ts)` inside the unread groups.
    pub fn toggle_pin(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let group = self.groups.iter_mut().find(|g| g.channel == *channel)?;
        let msg = group.messages.iter_mut().find(|m| m.ts == *ts)?;
        let pinned = actions::toggle_pin(msg, channel);
        cx.notify();
        Some(pinned)
    }

    /// Remove a deleted message from its unread group without disturbing other unsynced
    /// placeholder cards.
    pub fn remove_message(&mut self, channel: &ChannelId, ts: &Ts, cx: &mut Context<Self>) {
        let Some(ix) = self.groups.iter().position(|g| g.channel == *channel) else {
            return;
        };
        let group = &mut self.groups[ix];
        let before = group.messages.len();
        group.messages.retain(|m| m.ts != *ts);
        if group.messages.len() == before {
            return;
        }
        if group.messages.is_empty() {
            self.groups.remove(ix);
            self.collapsed.remove(channel);
            if self
                .replying
                .as_ref()
                .is_some_and(|r| r.channel == *channel)
            {
                self.replying = None;
            }
            self.focused = self.focused.and_then(|focused| {
                if self.groups.is_empty() {
                    None
                } else if focused > ix {
                    Some(focused - 1)
                } else {
                    Some(focused.min(self.groups.len() - 1))
                }
            });
        } else if group.newest_ts == *ts
            && let Some(newest) = group.messages.iter().map(|m| &m.ts).max().cloned()
        {
            group.newest_ts = newest;
        }
        cx.notify();
    }

    /// Look up one unread message by `(channel, ts)` (seeds the right-hand thread panel when a
    /// thread is opened directly from All Unreads).
    pub fn message_by_ts(&self, channel: &ChannelId, ts: &Ts) -> Option<Message> {
        self.groups
            .iter()
            .find(|group| group.channel == *channel)
            .and_then(|group| group.messages.iter().find(|msg| msg.ts == *ts))
            .cloned()
    }

    /// Highlight the unread row whose thread is currently open in the right-hand panel.
    pub fn set_open_thread(&mut self, open: Option<(ChannelId, Ts)>, cx: &mut Context<Self>) {
        if self.open_thread != open {
            self.open_thread = open;
            cx.notify();
        }
    }

    /// Live mode open/refresh: keep existing store-loaded groups visible while the background
    /// SQLite read runs (no flash of empty `"Open conversation to load messages."` placeholders).
    pub fn begin_live_refresh(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        if self.groups.is_empty() {
            self.loading = true;
        }
        cx.notify();
    }

    /// Show `groups` (the fixture or snapshot derivation); call when the view opens or the
    /// workspace reloads.
    pub fn show_local(
        &mut self,
        fixtures: Arc<Fixtures>,
        groups: Vec<UnreadGroup>,
        cx: &mut Context<Self>,
    ) {
        self.fixtures = fixtures;
        self.loading = false;
        self.set_groups(groups, cx);
    }

    /// Fold in `groups` (the store derivation) for the conversations `keep` still counts
    /// unread, in `keep`'s order: shown conversations take their stored rows, one the store
    /// missed keeps the rows it has (a mark raced the query), and conversations no longer
    /// unread drop out.
    pub fn show_store(
        &mut self,
        groups: Vec<UnreadGroup>,
        keep: &[ChannelId],
        cx: &mut Context<Self>,
    ) {
        let focused_channel = self
            .focused
            .and_then(|ix| self.groups.get(ix))
            .map(|group| group.channel.clone());
        let keep_rank: HashMap<&ChannelId, usize> =
            keep.iter().enumerate().map(|(ix, ch)| (ch, ix)).collect();
        let mut fresh: HashMap<ChannelId, UnreadGroup> = groups
            .into_iter()
            .map(|group| (group.channel.clone(), group))
            .collect();
        let mut merged: Vec<UnreadGroup> = self
            .groups
            .drain(..)
            .filter(|group| keep_rank.contains_key(&group.channel))
            .map(|group| fresh.remove(&group.channel).unwrap_or(group))
            .collect();
        let mut merged_ids: HashSet<ChannelId> =
            merged.iter().map(|group| group.channel.clone()).collect();
        for channel in keep {
            if merged_ids.contains(channel) {
                continue;
            }
            if let Some(group) = fresh.remove(channel) {
                merged_ids.insert(group.channel.clone());
                merged.push(group);
            }
        }
        merged.sort_by_key(|group| keep_rank.get(&group.channel).copied());
        self.loading = false;
        self.set_groups_with_focus(merged, focused_channel, cx);
    }

    fn set_groups(&mut self, groups: Vec<UnreadGroup>, cx: &mut Context<Self>) {
        let focused_channel = self
            .focused
            .and_then(|ix| self.groups.get(ix))
            .map(|group| group.channel.clone());
        self.set_groups_with_focus(groups, focused_channel, cx);
    }

    fn set_groups_with_focus(
        &mut self,
        groups: Vec<UnreadGroup>,
        focused_channel: Option<ChannelId>,
        cx: &mut Context<Self>,
    ) {
        let prev_focused = self.focused;
        self.recommended_order = groups.iter().map(|group| group.channel.clone()).collect();
        self.groups = groups;
        self.apply_sort();
        self.collapsed
            .retain(|channel| self.groups.iter().any(|group| &group.channel == channel));
        if self
            .replying
            .as_ref()
            .is_some_and(|r| !self.groups.iter().any(|group| group.channel == r.channel))
        {
            self.replying = None;
        }
        self.focused = focused_channel
            .and_then(|ch| self.groups.iter().position(|group| group.channel == ch))
            .or_else(|| {
                prev_focused
                    .filter(|_| !self.groups.is_empty())
                    .map(|ix| ix.min(self.groups.len() - 1))
            });
        cx.notify();
    }

    fn set_sort(&mut self, sort: UnreadsSort, cx: &mut Context<Self>) {
        if self.sort == sort {
            return;
        }
        let focused_channel = self
            .focused
            .and_then(|ix| self.groups.get(ix))
            .map(|group| group.channel.clone());
        self.sort = sort;
        self.apply_sort();
        if let Some(ch) = focused_channel {
            self.focused = self.groups.iter().position(|group| group.channel == ch);
        }
        cx.notify();
    }

    fn apply_sort(&mut self) {
        match self.sort {
            UnreadsSort::Recommended => {
                let rank: HashMap<&ChannelId, usize> = self
                    .recommended_order
                    .iter()
                    .enumerate()
                    .map(|(ix, channel)| (channel, ix))
                    .collect();
                self.groups
                    .sort_by_key(|group| rank.get(&group.channel).copied().unwrap_or(usize::MAX));
            }
            UnreadsSort::Newest => {
                self.groups.sort_by(|a, b| b.newest_ts.cmp(&a.newest_ts));
            }
            UnreadsSort::Oldest => {
                self.groups.sort_by(|a, b| a.newest_ts.cmp(&b.newest_ts));
            }
            UnreadsSort::Alphabetical => {
                let fixtures = &self.fixtures;
                self.groups.sort_by_cached_key(|g| {
                    fixtures
                        .conversation(&g.channel)
                        .map(|c| fixtures.conversation_label(c))
                        .unwrap_or_else(|| g.channel.to_string())
                        .trim_start_matches("# ")
                        .to_lowercase()
                });
            }
        }
    }

    /// Live refresh: keep the groups, draw them from `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Drop cached unread groups and open reply state when switching workspaces so the outgoing
    /// workspace's unread cards never show in the incoming workspace.
    pub fn clear_for_workspace(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.groups.clear();
        self.recommended_order.clear();
        self.collapsed.clear();
        self.replying = None;
        self.focused = None;
        self.open_thread = None;
        self.saved.clear();
        self.loading = false;
        cx.notify();
    }

    /// The view's keys (Slack's "Navigate unread messages"): Up/Down move the focus,
    /// Left/Right collapse or expand the focused group, Esc marks it read. Returns whether
    /// the key was taken; with nothing unread no key is.
    pub fn handle_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        match key {
            "up" | "down" if !self.groups.is_empty() => {
                let next = match self.focused {
                    None => 0,
                    Some(ix) if key == "down" => (ix + 1).min(self.groups.len() - 1),
                    Some(ix) => ix.saturating_sub(1),
                };
                self.focused = Some(next);
                self.scroll.scroll_to_item(next);
                cx.notify();
                true
            }
            "left" | "right" if !self.groups.is_empty() => {
                let ix = self
                    .focused
                    .filter(|ix| *ix < self.groups.len())
                    .unwrap_or(0);
                self.focused = Some(ix);
                let channel = self.groups[ix].channel.clone();
                if key == "left" {
                    self.collapsed.insert(channel);
                } else {
                    self.collapsed.remove(&channel);
                }
                cx.notify();
                true
            }
            "escape" if !self.groups.is_empty() => {
                if let Some(channel) = self
                    .groups
                    .get(self.focused.unwrap_or(0))
                    .map(|group| group.channel.clone())
                {
                    self.mark_read(&channel, cx);
                }
                true
            }
            _ => false,
        }
    }

    /// Collapse or expand `channel`'s group (its chevron) by channel identity rather than list
    /// position so a live refresh reordering groups cannot collapse the wrong channel.
    fn toggle(&mut self, channel: &ChannelId, cx: &mut Context<Self>) {
        if !self.collapsed.remove(channel) {
            self.collapsed.insert(channel.clone());
        }
        cx.notify();
    }

    /// Mark `channel`'s group read, looked up when the action runs (a refresh that moved the
    /// groups cannot redirect it): drop its card, pass the focus to the group that takes its
    /// place, and tell the root where Slack's read cursor moves.
    pub(crate) fn mark_read(&mut self, channel: &ChannelId, cx: &mut Context<Self>) {
        let Some(ix) = self
            .groups
            .iter()
            .position(|group| &group.channel == channel)
        else {
            if self
                .replying
                .as_ref()
                .is_some_and(|r| r.channel == *channel)
            {
                self.replying = None;
                cx.notify();
            }
            return;
        };
        let group = self.groups.remove(ix);
        self.collapsed.remove(channel);
        if self
            .replying
            .as_ref()
            .is_some_and(|r| r.channel == *channel)
        {
            self.replying = None;
        }
        self.focused = self.focused.and_then(|focused| {
            if self.groups.is_empty() {
                None
            } else if focused > ix {
                Some(focused - 1)
            } else {
                Some(focused.min(self.groups.len() - 1))
            }
        });
        cx.emit(UnreadsEvent::MarkRead {
            channel: group.channel,
            ts: group.newest_ts,
        });
        cx.notify();
    }

    fn start_reply(&mut self, channel: ChannelId, window: &mut Window, cx: &mut Context<Self>) {
        self.collapsed.remove(&channel);
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Write a quick reply…")
                .auto_grow(1, 4)
                .submit_on_enter(true)
        });
        let subscription = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter {
                secondary: false,
                shift: false,
            } = event
            {
                this.submit_reply(cx);
            }
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.replying = Some(QuickReply {
            channel,
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn cancel_reply(&mut self, cx: &mut Context<Self>) {
        if self.replying.take().is_some() {
            cx.notify();
        }
    }

    /// The message `ts` of `channel` the list shows.
    fn message_in(&self, channel: &ChannelId, ts: &Ts) -> Option<&Message> {
        self.groups
            .iter()
            .find(|group| &group.channel == channel)?
            .messages
            .iter()
            .find(|message| &message.ts == ts)
    }

    fn submit_reply(&mut self, cx: &mut Context<Self>) {
        let Some(reply) = &self.replying else {
            return;
        };
        let text = reply.input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let channel = reply.channel.clone();
        cx.emit(UnreadsEvent::Reply { channel, text });
    }
}

impl Render for UnreadsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let group_count = self.groups.len();
        let _perf =
            crate::perf::RenderTimer::start("UnreadsView", move || format!("groups={group_count}"));
        let theme = cx.theme();
        let (border, muted) = (theme.border, theme.muted_foreground);
        let background = theme.background;
        let quick_reactions = Rc::new(crate::preferences::active_quick_reactions(
            &self.fixtures.quick_reactions,
            cx,
        ));
        let groups = &self.groups;
        let collapsed = &self.collapsed;
        let (replying, open_thread, saved) = (&self.replying, &self.open_thread, &self.saved);
        let fixtures = &self.fixtures;
        let focused = self.focused;
        let sort = self.sort;
        let this = cx.entity().downgrade();

        // Official Slack header: bold "Unreads" followed by subtle filter & sort dropdowns,
        // with "Mark All Messages Read" at the bottom of the stream.
        let sort_menu = Button::new("unreads-sort")
            .debug_selector(|| "unreads-sort".to_owned())
            .ghost()
            .with_size(Size::XSmall)
            .text_color(muted)
            .label(sort.label())
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                for choice in [
                    UnreadsSort::Recommended,
                    UnreadsSort::Newest,
                    UnreadsSort::Oldest,
                    UnreadsSort::Alphabetical,
                ] {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new(choice.menu_label())
                            .checked(choice == sort)
                            .on_click(move |_, _, cx| {
                                let _ = this.update(cx, |view, cx| view.set_sort(choice, cx));
                            }),
                    );
                }
                menu
            });

        let header = h_flex()
            .flex_none()
            .h(px(49.))
            .px_5()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(border)
            .child(
                div()
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .child("Unreads"),
            )
            .child(sort_menu);

        let loading = self.loading;
        let body = if groups.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(if loading {
                    v_flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(muted)
                        .child("Loading unread messages…")
                } else {
                    v_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::CheckCheck)
                                .text_color(muted)
                                .size(px(28.)),
                        )
                        .child(
                            div()
                                .text_size(px(20.))
                                .font_weight(FontWeight::BOLD)
                                .child("No more unread messages. All clear."),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted)
                                .child("You're all caught up."),
                        )
                })
                .into_any_element()
        } else {
            v_flex()
                .id("unreads-scroll")
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children((0..groups.len()).map(|ix| {
                    let reply_input = replying
                        .as_ref()
                        .filter(|r| r.channel == groups[ix].channel)
                        .map(|r| r.input.clone());
                    let show_esc_hint = focused == Some(ix) || (focused.is_none() && ix == 0);
                    card_view(
                        UnreadCardArgs {
                            fixtures,
                            ix,
                            group: &groups[ix],
                            collapsed: collapsed.contains(&groups[ix].channel),
                            focused: focused == Some(ix),
                            show_esc_hint,
                            reply_input,
                            open_thread: open_thread.as_ref(),
                            saved_set: saved,
                            quick_reactions: &quick_reactions,
                            background,
                        },
                        cx,
                    )
                }))
                .child(
                    h_flex().flex_none().justify_center().py_6().child(
                        Button::new("unreads-mark-all-bottom")
                            .outline()
                            .with_size(Size::Small)
                            .label("Mark All Messages Read")
                            .on_click(
                                cx.listener(|_, _, _, cx| cx.emit(UnreadsEvent::MarkAllRead)),
                            ),
                    ),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(background)
            .child(header)
            .child(body)
    }
}

struct UnreadCardArgs<'a> {
    fixtures: &'a Arc<Fixtures>,
    ix: usize,
    group: &'a UnreadGroup,
    collapsed: bool,
    focused: bool,
    show_esc_hint: bool,
    reply_input: Option<Entity<TextareaState>>,
    open_thread: Option<&'a (ChannelId, Ts)>,
    saved_set: &'a HashSet<Ts>,
    quick_reactions: &'a Rc<Vec<String>>,
    background: Hsla,
}

/// One conversation's edge-to-edge section matching official Slack's Unreads view:
/// a tinted full-width section bar (collapse chevron, channel icon + bold name on left;
/// message count, optional `Press [Esc] to` hint, and outline `Mark as Read` button on right)
/// over full-width messages with date dividers, consecutive-message grouping, and reply chips.
fn card_view(args: UnreadCardArgs<'_>, cx: &mut Context<UnreadsView>) -> AnyElement {
    let UnreadCardArgs {
        fixtures,
        ix,
        group,
        collapsed,
        focused,
        show_esc_hint,
        reply_input,
        open_thread,
        saved_set,
        quick_reactions,
        background,
    } = args;
    let theme = cx.theme();
    let (border, muted, danger, danger_foreground, link, hover, strip_bg) = (
        theme.border,
        theme.muted_foreground,
        theme.danger,
        theme.danger_foreground,
        theme.link,
        theme.accent,
        theme.muted.opacity(0.42),
    );
    let conversation = fixtures.conversation(&group.channel);
    let label = conversation
        .map(|conversation| fixtures.conversation_label(conversation))
        .unwrap_or_else(|| group.channel.to_string());
    let kind = conversation.map(|conversation| conversation.kind());
    // The conversation badge: # for public channels, a lock for private ones, the peer
    // avatar for DMs - as every row in the app renders it.
    let badge = match kind {
        Some(ConversationKind::Im) | Some(ConversationKind::Mpim) => conversation
            .map(|conversation| {
                conversation_avatar(fixtures, conversation, 18., background, cx).into_any_element()
            })
            .unwrap_or_else(|| div().into_any_element()),
        Some(ConversationKind::PrivateChannel) => Icon::new(IconName::Lock)
            .text_color(theme.foreground)
            .size(px(14.))
            .into_any_element(),
        _ => Icon::new(IconName::Hash)
            .text_color(theme.foreground)
            .size(px(14.))
            .into_any_element(),
    };
    let name = match kind {
        Some(ConversationKind::PublicChannel) | Some(ConversationKind::PrivateChannel) => {
            label.trim_start_matches("# ").to_owned()
        }
        _ => label,
    };
    let open = group.channel.clone();
    let mark_read = group.channel.clone();

    let count_label = (!group.messages.is_empty()).then(|| {
        if group.messages.len() == 1 {
            "1 message".to_owned()
        } else {
            format!("{} messages", group.messages.len())
        }
    });

    let header = h_flex()
        .relative()
        .flex_none()
        .group(SharedString::from(format!("unreads-hdr-{ix}")))
        .h(px(44.))
        .px_5()
        .items_center()
        .justify_between()
        .gap_2()
        .bg(strip_bg)
        .border_b_1()
        .when(ix > 0, |header| header.border_t_1())
        .border_color(border)
        .when(focused, |header| {
            header.child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(2.))
                    .bg(link),
            )
        })
        .child(
            h_flex()
                .min_w_0()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .id(("unreads-collapse", ix))
                        .debug_selector(move || format!("unreads-collapse-{ix}"))
                        .size(px(24.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|toggle| toggle.bg(hover))
                        .child(
                            Icon::new(if collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .text_color(muted)
                            .size(px(14.)),
                        )
                        .on_click({
                            let toggle_ch = group.channel.clone();
                            cx.listener(move |this, _, _, cx| this.toggle(&toggle_ch, cx))
                        }),
                )
                .child(
                    h_flex()
                        .id(("unreads-open", ix))
                        .debug_selector(move || format!("unreads-open-{ix}"))
                        .min_w_0()
                        .items_center()
                        .gap_1p5()
                        .rounded_md()
                        .px_1()
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(UnreadsEvent::OpenConversation(open.clone()))
                        }))
                        .child(badge)
                        .child(
                            div()
                                .text_size(px(14.))
                                .font_weight(FontWeight::BOLD)
                                .truncate()
                                .hover(|el| el.underline())
                                .child(name),
                        )
                        .when(group.mention_count > 0, |row| {
                            row.child(
                                div()
                                    .rounded_full()
                                    .bg(danger)
                                    .text_xs()
                                    .px_1p5()
                                    .text_color(danger_foreground)
                                    .child(group.mention_count.to_string()),
                            )
                        }),
                ),
        )
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .gap_2p5()
                .child({
                    let reply_channel = group.channel.clone();
                    div()
                        .invisible()
                        .group_hover(SharedString::from(format!("unreads-hdr-{ix}")), |el| {
                            el.visible()
                        })
                        .child(
                            Button::new(("unreads-reply-btn", ix))
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::Reply)
                                .tooltip("Quick reply")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_reply(reply_channel.clone(), window, cx);
                                })),
                        )
                })
                .children(count_label.map(|label| div().text_xs().text_color(muted).child(label)))
                .when(show_esc_hint, |row| {
                    row.child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(muted)
                            .child("Press")
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(border)
                                    .text_color(theme.foreground)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Esc"),
                            )
                            .child("to"),
                    )
                })
                .child(
                    Button::new(("unreads-mark-read", ix))
                        .debug_selector(move || format!("unreads-mark-read-{ix}"))
                        .outline()
                        .with_size(Size::Small)
                        .label("Mark as Read")
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.mark_read(&mark_read, cx)),
                        ),
                ),
        );

    let channel = group.channel.clone();
    let body = if collapsed {
        None
    } else if group.messages.is_empty() {
        // Live mode, before the conversation's history lands in the store.
        Some(
            div()
                .id(("unreads-load", ix))
                .debug_selector(move || format!("unreads-load-{ix}"))
                .px_5()
                .py_4()
                .text_sm()
                .text_color(muted)
                .cursor_pointer()
                .hover(|row| row.underline())
                .child("Open conversation to load messages.")
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(UnreadsEvent::OpenConversation(channel.clone()))
                }))
                .into_any_element(),
        )
    } else {
        // The section's rows share one link handler: @mentions (and their hover cards),
        // #channels and URLs route out as the view's own event.
        let view = cx.entity();
        let view_for_links = view.clone();
        let links: LinkHandler = Rc::new(move |target, _window, cx| {
            view_for_links.update(cx, |_, cx| cx.emit(UnreadsEvent::OpenLink(target.clone())));
        });
        let hover_bg = cx.theme().secondary.opacity(0.5);
        let saved_bg = cx.theme().warning.opacity(0.08);
        let thread_bg = crate::theme::thread_root(cx);
        let mut rows: Vec<AnyElement> = Vec::with_capacity(group.messages.len());
        let mut prev_day: Option<String> = None;
        let mut prev_msg: Option<&Message> = None;
        for (m_ix, message) in group.messages.iter().enumerate() {
            let day = day_label(&message.ts);
            let date_break = match prev_day.as_deref() {
                None => day != "Today",
                Some(prev) => prev != day,
            };
            if date_break {
                rows.push(
                    crate::messages::date_divider(
                        day.clone(),
                        format!("unreads-{ix}-day-{m_ix}"),
                        None,
                        cx,
                    )
                    .into_any_element(),
                );
            }
            let msg_group = SharedString::from(format!("unreads-{ix}-msg-{m_ix}"));
            let key = format!("unreads-{ix}-row-{}", message.ts.as_str());
            let grouped = (!date_break)
                .then(|| prev_msg.filter(|prev| same_group(prev, message)))
                .flatten()
                .map(|_| msg_group.clone());
            let is_saved = saved_set.contains(&message.ts);
            let is_open_thread = !is_saved
                && open_thread.is_some_and(|(ch, ts)| *ch == group.channel && *ts == message.ts);

            let (view_for_action, ch_for_action, ts_for_action) =
                (view.clone(), group.channel.clone(), message.ts.clone());
            let handler: ActionHandler = Rc::new(move |action, _window, cx| {
                let (ch, ts) = (ch_for_action.clone(), ts_for_action.clone());
                view_for_action.update(cx, |view, cx| {
                    // The groups may have reordered or dropped the message since the row rendered.
                    let Some(message) = view.message_in(&ch, &ts) else {
                        return;
                    };
                    cx.emit(UnreadsEvent::MessageAction {
                        channel: ch,
                        message: Box::new(message.clone()),
                        action,
                    });
                });
            });
            let set = ActionSet {
                own: message.user.as_ref() == Some(&fixtures.self_user),
                reply: true,
                saved: is_saved,
                pinned: message.pinned_to.contains(&group.channel),
                in_thread: false,
            };
            let row_body =
                message_row_linked(fixtures, message, Some(&handler), Some(&links), grouped, cx);
            let ch = group.channel.clone();
            let ts = message.ts.clone();
            let view_for_thread = view.clone();
            let reply_bar_el = reply_bar(
                fixtures,
                message,
                ("unreads-thread-chip", ix * 1000 + m_ix),
                msg_group.clone(),
                move |_, cx| {
                    view_for_thread.update(cx, |_, cx| {
                        cx.emit(UnreadsEvent::OpenThread {
                            channel: ch.clone(),
                            thread_ts: ts.clone(),
                        });
                    });
                },
                cx,
            )
            // Align flush with `message_row_linked`'s body (36px avatar + 12px gap).
            .map(|bar| div().pl(px(48.)).child(bar));
            let quick = Rc::clone(quick_reactions);
            let hover_fixtures = fixtures.clone();
            let menu_handler = handler.clone();
            let row_key = key.clone();
            let keep_inside = m_ix == 0 && !date_break;
            let item = actions::HoverOverlay::new(SharedString::from(key), move |hover, _, cx| {
                let revealed = hover.revealed(cx);
                v_flex()
                    .id(SharedString::from(row_key.clone()))
                    .group(msg_group)
                    .relative()
                    .px_5()
                    .py_0p5()
                    .when(is_saved, |row| {
                        row.bg(saved_bg).child(actions::saved_banner(cx))
                    })
                    .when(is_open_thread, |row| row.bg(thread_bg))
                    .when(!is_saved && !is_open_thread && revealed, |row| {
                        row.bg(hover_bg)
                    })
                    .child(row_body)
                    .children(reply_bar_el)
                    .when(revealed, |row| {
                        row.child(
                            actions::hover_toolbar(
                                &row_key,
                                &quick,
                                &hover_fixtures,
                                set,
                                &handler,
                                &hover,
                                cx,
                            )
                            // Keep the first row's bar inside the row so the section header never clips it.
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
            rows.push(item.into_any_element());
            prev_day = Some(day);
            prev_msg = Some(message);
        }
        Some(
            v_flex()
                .w_full()
                .py_3()
                .gap_1()
                .children(rows)
                .into_any_element(),
        )
    };

    let reply_box = if !collapsed {
        reply_input.map(|input| {
            h_flex()
                .items_end()
                .gap_2()
                .px_5()
                .py_2()
                .border_t_1()
                .border_color(border)
                // Consume plain Enter once the submit-on-enter textarea propagates it so GPUI
                // does not fall back to IME text insertion (`"\n"`) when a draft stays open.
                .on_action(cx.listener(|this, action: &Enter, _, cx| {
                    if !action.secondary && !action.shift && this.replying.is_some() {
                        cx.stop_propagation();
                    } else {
                        cx.propagate();
                    }
                }))
                .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape"
                        && !event.keystroke.modifiers.modified()
                        && this.replying.is_some()
                    {
                        this.cancel_reply(cx);
                        cx.stop_propagation();
                    }
                }))
                .child(
                    crate::preferences::text_input_box(&input, true, cx)
                        .flex_1()
                        .min_w_0(),
                )
                .child(
                    crate::preferences::form_button(
                        Button::new(("unreads-reply-cancel", ix))
                            .debug_selector(move || format!("unreads-reply-cancel-{ix}"))
                            .ghost()
                            .label("Cancel"),
                        cx,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_reply(cx))),
                )
                .child(
                    crate::preferences::form_button(
                        Button::new(("unreads-reply-send", ix))
                            .debug_selector(move || format!("unreads-reply-send-{ix}"))
                            .primary()
                            .label("Send"),
                        cx,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.submit_reply(cx))),
                )
        })
    } else {
        None
    };

    v_flex()
        .id(("unreads-card", ix))
        .w_full()
        .flex_none()
        .bg(background)
        .child(header)
        .children(body)
        .children(reply_box)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::gpui::TestAppContext;

    use super::*;
    use crate::fixtures;

    /// A `client.counts` entry, as the snapshot keeps it.
    fn counts(
        channel: &str,
        last_read: Option<&str>,
        latest: Option<&str>,
        mentions: u32,
        unreads: bool,
    ) -> slackless_core::api::ConversationCounts {
        slackless_core::api::ConversationCounts {
            id: ChannelId::from(channel),
            last_read: last_read.map(Ts::from),
            latest: latest.map(Ts::from),
            mention_count: mentions,
            dm_count: 0,
            has_unreads: unreads,
            extra: Default::default(),
        }
    }

    /// A group of bare messages at `timestamps`, for view-state tests.
    fn group(channel: &str, timestamps: &[&str]) -> UnreadGroup {
        UnreadGroup {
            channel: ChannelId::from(channel),
            messages: timestamps
                .iter()
                .map(|ts| Message {
                    ts: Ts::from(*ts),
                    ..Default::default()
                })
                .collect(),
            newest_ts: Ts::from(timestamps.last().copied().unwrap_or("0")),
            mention_count: 0,
        }
    }

    #[test]
    fn local_groups_keep_only_newer_rows_oldest_first() {
        let fixtures = fixtures::load();
        // D0ALICE is read up to its first message; the reply after it (and only it - the
        // middle one is the user's own) is unread.
        let last_read = fixtures
            .conversation(&ChannelId::from("D0ALICE"))
            .and_then(|dm| dm.last_read.clone())
            .unwrap();
        let groups = local_groups(&fixtures, &[ChannelId::from("D0ALICE")]);
        let unread = groups
            .iter()
            .find(|group| group.channel == ChannelId::from("D0ALICE"))
            .expect("the unread DM groups");
        assert!(unread.messages.iter().all(|message| message.ts > last_read));
        assert!(
            unread
                .messages
                .iter()
                .all(|message| message.user.as_ref() != Some(&fixtures.self_user))
        );
        assert_eq!(
            unread.messages.len(),
            1,
            "one reply, one own message behind"
        );
        // #general has no cursor: every message but the user's own shows, oldest first.
        let general = local_groups(&fixtures, &[ChannelId::from("C0GENERAL")])
            .pop()
            .unwrap();
        assert!(
            general
                .messages
                .windows(2)
                .all(|pair| pair[0].ts < pair[1].ts)
        );
        assert!(
            general
                .messages
                .iter()
                .all(|message| message.user.as_ref() != Some(&fixtures.self_user))
        );
        assert_eq!(general.newest_ts, general.messages.last().unwrap().ts);
    }

    #[test]
    fn muted_channels_list_only_with_mentions() {
        let mut fixtures = fixtures::load();
        fixtures.counts.clear();
        let muted = ChannelId::from("C0DESIGN");
        assert_eq!(
            fixtures.notify_levels.get(&muted),
            Some(&NotifyLevel::Muted),
            "the sample workspace mutes #design"
        );
        fixtures.counts.insert(
            ChannelId::from("C0DESIGN"),
            counts("C0DESIGN", None, Some("3000.000000"), 0, true),
        );
        assert!(
            local_groups(&fixtures, std::slice::from_ref(&muted)).is_empty(),
            "a muted channel without mentions stays out, as Slack lists it"
        );
        fixtures.counts.insert(
            ChannelId::from("C0DESIGN"),
            counts("C0DESIGN", None, Some("3000.000000"), 2, true),
        );
        let groups = local_groups(&fixtures, std::slice::from_ref(&muted));
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].mention_count, 2);
    }

    #[test]
    fn counted_unreads_group_without_stored_rows() {
        let mut fixtures = fixtures::load();
        let channel = ChannelId::from("C0ENG");
        fixtures.messages.remove(&channel);
        fixtures.counts.insert(
            ChannelId::from("C0ENG"),
            counts("C0ENG", Some("1500.000000"), Some("3000.000000"), 1, true),
        );
        let groups = local_groups(&fixtures, std::slice::from_ref(&channel));
        let unread = groups.first().expect("the counted channel groups");
        assert!(unread.messages.is_empty(), "no rows are stored for it");
        assert_eq!(unread.newest_ts, Ts::from("3000.000000"));
        assert_eq!(unread.mention_count, 1);
        // The store targets keep the cursor the counts reported.
        let targets = store_targets(&fixtures, groups.as_slice());
        assert_eq!(
            targets,
            vec![(
                channel,
                Some(Ts::from("1500.000000")),
                Some(Ts::from("3000.000000")),
                1
            )]
        );
    }

    #[test]
    fn read_conversations_do_not_group() {
        let mut fixtures = fixtures::load();
        let channel = ChannelId::from("C0GENERAL");
        let last_read = fixtures
            .messages
            .get(&channel)
            .unwrap()
            .last()
            .unwrap()
            .ts
            .clone();
        if let Some(conversation) = fixtures.channels.iter_mut().find(|c| c.id == channel) {
            conversation.last_read = Some(last_read.clone());
        }
        let groups = local_groups(&fixtures, std::slice::from_ref(&channel));
        assert!(
            groups.is_empty(),
            "a cursor at the newest message leaves nothing to read"
        );
        let targets = vec![(channel, Some(last_read), None, 0)];
        let store =
            crate::search::fixture_archive(&fixtures).expect("the fixture archive seeds a store");
        let team = fixtures.rail_workspaces()[0].id.clone();
        assert!(
            store_groups(&store.lock().unwrap(), &team, &targets).is_empty(),
            "the store agrees: no row is newer"
        );
    }

    #[test]
    fn store_groups_read_the_watermark_and_reach_the_newest_known() {
        let fixtures = fixtures::load();
        let store =
            crate::search::fixture_archive(&fixtures).expect("the fixture archive seeds a store");
        let team = fixtures.rail_workspaces()[0].id.clone();
        let channel = ChannelId::from("C0GENERAL");
        let history = fixtures.messages.get(&channel).unwrap();
        let last_read = history.first().unwrap().ts.clone();
        // `client.counts` knows a newest message the store has not synced.
        let latest = Ts::from("9999999999.000100");
        let targets = vec![(
            channel.clone(),
            Some(last_read.clone()),
            Some(latest.clone()),
            0,
        )];
        let groups = store_groups(&store.lock().unwrap(), &team, &targets);
        let unread = groups.first().expect("the channel groups");
        assert!(unread.messages.iter().all(|message| message.ts > last_read));
        assert!(
            unread
                .messages
                .windows(2)
                .all(|pair| pair[0].ts < pair[1].ts)
        );
        assert_eq!(unread.newest_ts, latest);
    }

    #[test]
    fn live_refresh_coalesces_bursts_and_drops_overtaken_reads() {
        let (ours, theirs) = (TeamId::from("T0OURS"), TeamId::from("T0THEIRS"));
        let mut refresh = LiveRefresh::default();

        // A burst while a read is in flight runs as one more read after it.
        let first = refresh
            .request(&ours)
            .expect("an idle refresh reads at once");
        assert_eq!(refresh.request(&ours), None);
        assert_eq!(refresh.request(&ours), None);
        assert_eq!(
            refresh.land(first),
            Some(true),
            "it lands, one more read follows"
        );
        let follow_up = refresh.request(&ours).expect("the follow-up read starts");
        assert_eq!(
            refresh.land(follow_up),
            Some(false),
            "nothing left to follow"
        );

        // Another workspace's refresh overtakes the read in flight: its result never lands.
        let overtaken = refresh.request(&ours).unwrap();
        let current = refresh
            .request(&theirs)
            .expect("another workspace reads at once");
        assert_eq!(
            refresh.land(overtaken),
            None,
            "the overtaken result is dropped"
        );
        assert_eq!(refresh.land(current), Some(false));

        // So does a derivation shown without the store meanwhile, leaving nothing in flight.
        let overtaken = refresh.request(&ours).unwrap();
        refresh.overtake();
        assert_eq!(refresh.land(overtaken), None);
        assert!(refresh.request(&ours).is_some());
    }

    #[test]
    fn store_groups_keep_channels_the_store_has_not_synced() {
        let fixtures = fixtures::load();
        let store =
            crate::search::fixture_archive(&fixtures).expect("the fixture archive seeds a store");
        let team = fixtures.rail_workspaces()[0].id.clone();
        // A directory channel: the conversation is stored, its history is not.
        let unsynced = ChannelId::from("C0OPS");
        let ahead = vec![(
            unsynced.clone(),
            Some(Ts::from("1000.000000")),
            Some(Ts::from("2000.000000")),
            3,
        )];
        let groups = store_groups(&store.lock().unwrap(), &team, &ahead);
        let unread = groups.first().expect("the counted channel groups");
        assert!(unread.messages.is_empty());
        assert_eq!(unread.newest_ts, Ts::from("2000.000000"));
        assert_eq!(unread.mention_count, 3);
        // A `latest` at or behind the cursor means nothing unread: no group.
        let behind = vec![(
            unsynced,
            Some(Ts::from("2000.000000")),
            Some(Ts::from("1000.000000")),
            0,
        )];
        assert!(store_groups(&store.lock().unwrap(), &team, &behind).is_empty());
    }

    #[gpui::test]
    fn keyboard_walks_collapses_and_marks_read(cx: &mut TestAppContext) {
        let fixtures = Arc::new(fixtures::load());
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let view = cx.update(|cx| UnreadsView::new(fixtures.clone(), cx));
        let seen = events.clone();
        let recorder = cx.new(|cx| {
            struct Recorder {
                _sub: Subscription,
            }
            let subscription = cx.subscribe(&view, move |_, _, event: &UnreadsEvent, _| {
                if let UnreadsEvent::MarkRead { channel, ts } = event {
                    seen.borrow_mut().push((channel.clone(), ts.clone()));
                }
            });
            Recorder { _sub: subscription }
        });

        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.show_local(
                    fixtures.clone(),
                    vec![
                        group("C1", &["100.000001"]),
                        group("C2", &["200.000001"]),
                        group("C3", &["300.000001"]),
                    ],
                    cx,
                );
                // Left right after opening (before Up/Down) focuses and collapses the first card.
                assert!(view.handle_key("left", cx));
                assert_eq!(view.focused, Some(0));
                assert!(view.collapsed.contains(&ChannelId::from("C1")));
                assert!(view.handle_key("right", cx));
                assert!(!view.collapsed.contains(&ChannelId::from("C1")));
                view.focused = None;

                // Down focuses the first group; the focus walks both ways and stops at the
                // ends.
                assert!(view.handle_key("down", cx));
                assert_eq!(view.focused, Some(0));
                assert!(view.handle_key("up", cx));
                assert_eq!(view.focused, Some(0));
                assert!(view.handle_key("down", cx));
                assert_eq!(view.focused, Some(1));
                // Left collapses the focused group, Right expands it.
                assert!(view.handle_key("left", cx));
                assert!(view.collapsed.contains(&ChannelId::from("C2")));
                assert!(view.handle_key("right", cx));
                assert!(!view.collapsed.contains(&ChannelId::from("C2")));
            });
        });

        cx.update(|cx| {
            view.update(cx, |view, cx| {
                // Esc marks the focused group read; the group below takes its place and the
                // focus stays on it.
                assert!(view.handle_key("escape", cx));
            });
        });
        assert_eq!(
            events.borrow().as_slice(),
            [(ChannelId::from("C2"), Ts::from("200.000001"))],
            "Esc marks the focused group read up to its newest message"
        );
        cx.update(|cx| {
            let view = view.read(cx);
            assert_eq!(view.groups.len(), 2);
            assert_eq!(view.groups[0].channel, ChannelId::from("C1"));
            assert_eq!(
                view.focused,
                Some(1),
                "the group below the marked one takes its place and the focus"
            );
        });

        // Marking the last group read passes the focus back.
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.handle_key("down", cx);
                view.handle_key("escape", cx);
                view.handle_key("escape", cx);
            });
        });
        cx.update(|cx| {
            let view = view.read(cx);
            assert!(view.groups.is_empty());
            assert_eq!(view.focused, None);
        });
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                assert!(
                    !view.handle_key("escape", cx),
                    "with nothing left, Esc is not taken"
                );
            });
        });
        drop(recorder);
    }

    #[gpui::test]
    fn store_folds_refresh_without_resurrecting_marks(cx: &mut TestAppContext) {
        let fixtures = Arc::new(fixtures::load());
        let view = cx.update(|cx| UnreadsView::new(fixtures.clone(), cx));
        let c2 = ChannelId::from("C2");
        let c3 = ChannelId::from("C3");
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.show_local(
                    fixtures.clone(),
                    vec![group("C1", &["100.000001"]), group("C2", &["200.000001"])],
                    cx,
                );
                view.mark_read(&ChannelId::from("C1"), cx);
                assert_eq!(view.groups.len(), 1, "the marked group left");
                // The store derivation still lists C1 (the read raced the query); only
                // channels Slack still counts unread take part.
                view.show_store(
                    vec![
                        group("C1", &["100.000001", "100.000002"]),
                        group("C2", &["200.000001", "200.000002"]),
                        group("C3", &["300.000001"]),
                    ],
                    &[c2.clone(), c3.clone()],
                    cx,
                );
                assert_eq!(
                    view.groups
                        .iter()
                        .map(|group| group.channel.clone())
                        .collect::<Vec<_>>(),
                    vec![c2.clone(), c3.clone()],
                    "the dismissed group stays gone; the fresh one joins in unread order"
                );
                assert_eq!(
                    view.groups[0].messages.len(),
                    2,
                    "the shown group took its stored rows"
                );
            });
        });
    }

    /// The quick-reply Send button marks the conversation replied to read, looked up by
    /// identity: a store refresh that lands while the user types reorders the groups, so the
    /// position the button captured may now be another conversation's.
    #[gpui::test]
    fn quick_reply_marks_its_own_conversation_read(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = UnreadsView::new(fixtures.clone(), cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().unwrap();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = events.clone();
        let view_handle = view.clone();
        let recorder = cx.new(|cx| {
            struct Recorder {
                _sub: Subscription,
            }
            let subscription =
                cx.subscribe(&view, move |_, _, event: &UnreadsEvent, cx| match event {
                    UnreadsEvent::MarkRead { channel, .. } => {
                        seen.borrow_mut().push(format!("read {channel}"));
                    }
                    UnreadsEvent::Reply { channel, .. } => {
                        seen.borrow_mut().push(format!("reply {channel}"));
                        // Mirrors `App`: mark the group read only once submit succeeds.
                        let ch = channel.clone();
                        view_handle.update(cx, |view, cx| view.mark_read(&ch, cx));
                    }
                    _ => {}
                });
            Recorder { _sub: subscription }
        });
        let (c2, c3) = (ChannelId::from("C2"), ChannelId::from("C3"));
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.show_local(
                    fixtures.clone(),
                    vec![group("C1", &["100.000001"]), group("C2", &["200.000001"])],
                    cx,
                );
                view.start_reply(c2.clone(), window, cx);
                let input = view.replying.as_ref().expect("reply input").input.clone();
                input.update(cx, |input, cx| input.set_value("ok", window, cx));
                // C2's Send button captured position 1; a refresh lands meanwhile: C1 was read
                // elsewhere and C3 is new, so C2 now sits first and C3 at position 1.
                view.show_store(
                    vec![group("C2", &["200.000001"]), group("C3", &["300.000001"])],
                    &[c2.clone(), c3.clone()],
                    cx,
                );
                view.submit_reply(cx);
            });
        });
        cx.update(|_, cx| {
            assert_eq!(
                view.read(cx)
                    .groups
                    .iter()
                    .map(|group| group.channel.clone())
                    .collect::<Vec<_>>(),
                vec![c3],
                "C3 stays unread"
            );
        });
        assert_eq!(
            *events.borrow(),
            ["reply C2", "read C2"],
            "the reply and the mark-read land on the conversation replied to"
        );
        drop(recorder);
    }

    #[gpui::test]
    fn message_actions_mutate_reactions_pins_and_saved_state(cx: &mut TestAppContext) {
        let fixtures = Arc::new(fixtures::load());
        let view = cx.update(|cx| UnreadsView::new(fixtures.clone(), cx));
        let channel = ChannelId::from("C1");
        let ts = Ts::from("100.000001");
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.show_local(fixtures.clone(), vec![group("C1", &["100.000001"])], cx);
                assert_eq!(view.toggle_reaction(&channel, &ts, "eyes", cx), Some(true));
                assert_eq!(view.groups[0].messages[0].reactions.len(), 1);
                assert_eq!(view.toggle_reaction(&channel, &ts, "eyes", cx), Some(false));
                assert!(view.groups[0].messages[0].reactions.is_empty());

                assert_eq!(view.toggle_pin(&channel, &ts, cx), Some(true));
                assert!(view.groups[0].messages[0].pinned_to.contains(&channel));
                assert_eq!(view.toggle_pin(&channel, &ts, cx), Some(false));
                assert!(view.groups[0].messages[0].pinned_to.is_empty());

                let saved: HashSet<Ts> = [ts.clone()].into_iter().collect();
                view.replace_saved(saved, cx);
                assert!(view.saved.contains(&ts));

                view.remove_message(&channel, &ts, cx);
                assert!(view.groups.is_empty());
            });
        });
    }

    #[gpui::test]
    fn unreads_view_sort_collapse_quick_reply_empty_group_and_click_events(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;
        use gpui_kit::gpui::Modifiers;
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_cb = events.clone();
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(800.), px(900.)), move |window, cx| {
            let view = UnreadsView::new(fx_in, cx);
            cx.subscribe(&view, move |_, _, ev: &UnreadsEvent, _| {
                let tag = match ev {
                    UnreadsEvent::OpenConversation(ch) => format!("open:{ch}"),
                    UnreadsEvent::MarkRead { channel, .. } => format!("read:{channel}"),
                    UnreadsEvent::Reply { channel, text, .. } => format!("reply:{channel}:{text}"),
                    UnreadsEvent::MessageAction { channel, .. } => format!("action:{channel}"),
                    _ => "other".into(),
                };
                ev_cb.borrow_mut().push(tag);
            })
            .detach();
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted UnreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let mut g_eng = group("C0ENG", &["1700000100.000100", "1700000200.000100"]);
        g_eng.mention_count = 2;
        g_eng.messages[0].reply_count = Some(1);
        g_eng.messages[0].reply_users = vec![fixtures.self_user.clone()];
        let g_empty = UnreadGroup {
            channel: ChannelId::from("C0GENERAL"),
            newest_ts: Ts::from("1700000300.000100"),
            mention_count: 0,
            messages: Vec::new(),
        };

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(fixtures.clone(), vec![g_eng.clone(), g_empty.clone()], cx);
                assert_eq!(
                    v.cursor_before(&ChannelId::from("C0ENG"), &Ts::from("1700000200.000100")),
                    Ts::from("1700000100.000100")
                );
                assert!(
                    v.message_in(&ChannelId::from("C0ENG"), &Ts::from("1700000100.000100"))
                        .is_some()
                );
                // Exercise all 4 sort orders and assert deterministic ordering.
                v.set_sort(UnreadsSort::Newest, cx);
                assert_eq!(v.groups[0].channel, ChannelId::from("C0GENERAL"));
                v.set_sort(UnreadsSort::Oldest, cx);
                assert_eq!(v.groups[0].channel, ChannelId::from("C0ENG"));
                v.set_sort(UnreadsSort::Alphabetical, cx);
                assert_eq!(v.groups[0].channel, ChannelId::from("C0ENG"));
                v.set_sort(UnreadsSort::Recommended, cx);
                assert_eq!(v.groups[0].channel, ChannelId::from("C0ENG"));
            });
            let _ = window.draw(cx);
        });

        let sort_pt = vcx
            .debug_bounds("unreads-sort")
            .expect("sort menu")
            .center();
        vcx.simulate_click(sort_pt, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("down down enter");
        vcx.run_until_parked();
        assert!(vcx.read(|cx| view.read(cx).sort == UnreadsSort::Newest));
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_sort(UnreadsSort::Oldest, cx);
                v.set_sort(UnreadsSort::Recommended, cx);
            });
            let _ = window.draw(cx);
        });

        let open_bounds = vcx.debug_bounds("unreads-open-0").expect("open title");
        let load1_bounds = vcx
            .debug_bounds("unreads-load-1")
            .expect("empty group load row");
        let row_pt = gpui::point(
            open_bounds.center().x + px(40.),
            open_bounds.bottom() + (load1_bounds.top() - open_bounds.bottom()) * 0.45,
        );
        vcx.simulate_mouse_move(row_pt, None, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_mouse_down(row_pt, gpui::MouseButton::Right, Modifiers::default());
        vcx.simulate_mouse_up(row_pt, gpui::MouseButton::Right, Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        assert!(
            events.borrow().iter().any(|e| e == "action:C0ENG"),
            "context menu on unread message row must emit MessageAction; got {:?}",
            events.borrow()
        );

        let load_pt = vcx
            .debug_bounds("unreads-load-1")
            .expect("empty group load row")
            .center();
        vcx.simulate_click(load_pt, Modifiers::default());

        // 2. Collapse & re-expand group 0; verify collapsed state toggles.
        let col_pt = vcx
            .debug_bounds("unreads-collapse-0")
            .expect("collapse toggle")
            .center();
        vcx.simulate_click(col_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| view.read(cx).collapsed.contains(&ChannelId::from("C0ENG"))));
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_click(col_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| view.read(cx).collapsed.contains(&ChannelId::from("C0ENG"))));

        // 3. Quick reply box: Cancel clears replying; Send emits Reply.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.start_reply(ChannelId::from("C0ENG"), window, cx)
            });
            let _ = window.draw(cx);
        });
        let cancel_pt = vcx
            .debug_bounds("unreads-reply-cancel-0")
            .expect("reply cancel button")
            .center();
        vcx.simulate_click(cancel_pt, Modifiers::default());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| view.read(cx).replying.is_none()));

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.start_reply(ChannelId::from("C0ENG"), window, cx);
                let input = v.replying.as_ref().expect("reply input").input.clone();
                input.update(cx, |st, cx| st.set_value("On it!", window, cx));
            });
            let _ = window.draw(cx);
        });
        let send_pt = vcx
            .debug_bounds("unreads-reply-send-0")
            .expect("reply send button")
            .center();
        vcx.simulate_click(send_pt, Modifiers::default());

        // 4. Open conversation title & Mark as Read button emit OpenConversation & MarkRead.
        let open_pt = vcx
            .debug_bounds("unreads-open-0")
            .expect("open title")
            .center();
        vcx.simulate_click(open_pt, Modifiers::default());
        let read_pt = vcx
            .debug_bounds("unreads-mark-read-0")
            .expect("mark read button")
            .center();
        vcx.simulate_click(read_pt, Modifiers::default());
        vcx.run_until_parked();

        let recorded = events.borrow();
        for expected in [
            "open:C0GENERAL",
            "reply:C0ENG:On it!",
            "open:C0ENG",
            "read:C0ENG",
        ] {
            assert!(
                recorded.iter().any(|e| e == expected),
                "expected {expected} in {recorded:?}"
            );
        }
    }

    #[gpui::test]
    fn remove_message_preserves_unsynced_placeholders_recomputes_newest_ts_and_cleans_up_state(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = UnreadsView::new(fixtures.clone(), cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().unwrap();

        let unsynced = UnreadGroup {
            channel: ChannelId::from("C_UNSYNCED"),
            messages: Vec::new(),
            newest_ts: Ts::from("500.000000"),
            mention_count: 1,
        };
        let c1 = ChannelId::from("C1");
        let c2 = ChannelId::from("C2");
        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(
                    fixtures.clone(),
                    vec![
                        unsynced,
                        group("C1", &["100.000001", "200.000001"]),
                        group("C2", &["300.000001"]),
                    ],
                    cx,
                );
                // Deleting the newest message in C1 updates newest_ts and never wipes C_UNSYNCED.
                v.remove_message(&c1, &Ts::from("200.000001"), cx);
                assert_eq!(v.groups.len(), 3);
                assert_eq!(v.groups[0].channel, ChannelId::from("C_UNSYNCED"));
                assert_eq!(v.groups[1].newest_ts, Ts::from("100.000001"));

                // A miss on an unsynced placeholder must not drop it either.
                v.remove_message(&ChannelId::from("C_UNSYNCED"), &Ts::from("999.000001"), cx);
                assert_eq!(v.groups.len(), 3);

                // Deleting the last message of C2 drops only C2 and cleans up collapsed, replying, and focused.
                v.start_reply(c2.clone(), window, cx);
                v.collapsed.insert(c2.clone());
                v.focused = Some(2);
                v.remove_message(&c2, &Ts::from("300.000001"), cx);
                assert_eq!(
                    v.groups
                        .iter()
                        .map(|g| g.channel.clone())
                        .collect::<Vec<_>>(),
                    vec![ChannelId::from("C_UNSYNCED"), c1.clone()]
                );
                assert!(!v.collapsed.contains(&c2));
                assert!(v.replying.is_none());
                assert_eq!(v.focused, Some(1));
            });
        });
    }

    #[gpui::test]
    fn set_sort_recommended_restores_original_order_and_clear_resets_saved(
        cx: &mut TestAppContext,
    ) {
        let fixtures = Arc::new(fixtures::load());
        let view = cx.update(|cx| UnreadsView::new(fixtures.clone(), cx));
        let channels = |v: &UnreadsView| -> Vec<ChannelId> {
            v.groups.iter().map(|g| g.channel.clone()).collect()
        };
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                // Recommended order is deliberately distinct from Newest, Oldest, and Alphabetical.
                v.show_local(
                    fixtures.clone(),
                    vec![
                        group("C0RANDOM", &["200.000001"]),
                        group("C0ENG", &["100.000001"]),
                        group("C0GENERAL", &["300.000001"]),
                    ],
                    cx,
                );
                v.set_sort(UnreadsSort::Newest, cx);
                assert_eq!(
                    channels(v),
                    vec![
                        ChannelId::from("C0GENERAL"),
                        ChannelId::from("C0RANDOM"),
                        ChannelId::from("C0ENG"),
                    ]
                );
                v.set_sort(UnreadsSort::Alphabetical, cx);
                assert_eq!(
                    channels(v),
                    vec![
                        ChannelId::from("C0ENG"),
                        ChannelId::from("C0GENERAL"),
                        ChannelId::from("C0RANDOM"),
                    ]
                );
                v.set_sort(UnreadsSort::Recommended, cx);
                assert_eq!(
                    channels(v),
                    vec![
                        ChannelId::from("C0RANDOM"),
                        ChannelId::from("C0ENG"),
                        ChannelId::from("C0GENERAL"),
                    ]
                );

                v.replace_saved([Ts::from("200.000001")].into_iter().collect(), cx);
                assert!(!v.saved.is_empty());
                assert!(!v.recommended_order.is_empty());
                v.clear_for_workspace(fixtures.clone(), cx);
                assert!(v.saved.is_empty());
                assert!(v.recommended_order.is_empty());
            });
        });
    }

    #[test]
    fn local_groups_newest_ts_reaches_counts_latest_when_messages_lag() {
        let mut fixtures = fixtures::load();
        let channel = ChannelId::from("C0ENG");
        let last_read = fixtures
            .messages
            .get(&channel)
            .and_then(|msgs| msgs.first())
            .map(|msg| msg.ts.as_str().to_owned());
        let latest = "9999999999.000100";
        fixtures.counts.insert(
            channel.clone(),
            counts("C0ENG", last_read.as_deref(), Some(latest), 0, true),
        );
        let groups = local_groups(&fixtures, std::slice::from_ref(&channel));
        let unread = groups.first().expect("channel groups");
        assert!(
            !unread.messages.is_empty(),
            "local messages are present alongside counts"
        );
        assert_eq!(
            unread.newest_ts,
            Ts::from(latest),
            "newest_ts must not sit behind counts.latest"
        );
    }

    #[gpui::test]
    fn set_groups_clears_stale_replying_and_preserves_focused_channel_across_reorders(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = UnreadsView::new(fixtures.clone(), cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().unwrap();
        let (c1, c2, c3) = (
            ChannelId::from("C1"),
            ChannelId::from("C2"),
            ChannelId::from("C3"),
        );

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(
                    fixtures.clone(),
                    vec![
                        group("C1", &["100.000001"]),
                        group("C2", &["200.000001"]),
                        group("C3", &["300.000001"]),
                    ],
                    cx,
                );
                v.start_reply(c1.clone(), window, cx);
                v.focused = Some(1); // C2

                // Store refresh drops C1 and reorders C2 to index 0.
                v.show_store(
                    vec![group("C2", &["200.000001"]), group("C3", &["300.000001"])],
                    &[c2.clone(), c3.clone()],
                    cx,
                );
                assert!(
                    v.replying.is_none(),
                    "replying to dropped channel must clear"
                );
                assert_eq!(
                    v.focused,
                    Some(0),
                    "focus must follow C2 to its new index across reorder"
                );

                // Refresh drops focused C2 -> focus clamps to remaining C3.
                v.show_local(fixtures.clone(), vec![group("C3", &["300.000001"])], cx);
                assert_eq!(v.focused, Some(0));

                // Refresh empties list -> focus clears.
                v.show_local(fixtures.clone(), Vec::new(), cx);
                assert_eq!(v.focused, None);
            });
        });
    }

    #[gpui::test]
    fn mark_read_preserves_keyboard_focus_when_marking_non_focused_groups(cx: &mut TestAppContext) {
        let fixtures = Arc::new(fixtures::load());
        let view = cx.update(|cx| UnreadsView::new(fixtures.clone(), cx));
        let (c1, c2, c3) = (
            ChannelId::from("C1"),
            ChannelId::from("C2"),
            ChannelId::from("C3"),
        );

        cx.update(|cx| {
            view.update(cx, |v, cx| {
                // Case 1: focused = Some(2) (C3), mark ix = 0 (C1) read -> focus shifts to Some(1) (still C3).
                v.show_local(
                    fixtures.clone(),
                    vec![
                        group("C1", &["100.000001"]),
                        group("C2", &["200.000001"]),
                        group("C3", &["300.000001"]),
                    ],
                    cx,
                );
                v.focused = Some(2);
                v.mark_read(&c1, cx);
                assert_eq!(v.focused, Some(1));
                assert_eq!(v.groups[1].channel, c3);

                // Case 2: focused = Some(0) (C1), mark ix = 2 (C3) read -> focus stays Some(0) (still C1).
                v.show_local(
                    fixtures.clone(),
                    vec![
                        group("C1", &["100.000001"]),
                        group("C2", &["200.000001"]),
                        group("C3", &["300.000001"]),
                    ],
                    cx,
                );
                v.focused = Some(0);
                v.mark_read(&c3, cx);
                assert_eq!(v.focused, Some(0));
                assert_eq!(v.groups[0].channel, c1);

                // Case 3: marking the focused group itself clamps cleanly and clears on empty.
                v.focused = Some(1);
                v.mark_read(&c2, cx);
                assert_eq!(v.focused, Some(0));
                v.mark_read(&c1, cx);
                assert_eq!(v.focused, None);
            });
        });
    }

    #[gpui::test]
    fn quick_reply_enter_submits_escape_cancels_and_empty_or_failed_submit_keeps_draft(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let events_sub = events.clone();
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = UnreadsView::new(fixtures.clone(), cx);
            cx.subscribe(&view, move |_, _, event, _| match event {
                UnreadsEvent::Reply { channel, text } => {
                    events_sub
                        .borrow_mut()
                        .push(format!("reply:{channel}:{text}"));
                }
                UnreadsEvent::MarkRead { channel, .. } => {
                    events_sub.borrow_mut().push(format!("read:{channel}"));
                }
                _ => {}
            })
            .detach();
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("UnreadsView mounted");
        let ch = ChannelId::from("C0ENG");

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(
                    fixtures.clone(),
                    vec![
                        group("C0ENG", &["100.000001"]),
                        group("C0GENERAL", &["200.000001"]),
                    ],
                    cx,
                );
                v.start_reply(ch.clone(), window, cx);
            });
            let _ = window.draw(cx);
        });

        // 1. Pressing Enter while empty keeps the quick-reply box open and emits nothing.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(
            events.borrow().is_empty(),
            "empty Enter must not emit Reply"
        );
        assert!(
            vcx.read(|cx| view.read(cx).replying.is_some()),
            "empty Enter must not discard the quick-reply box"
        );
        assert_eq!(
            vcx.read(|cx| {
                view.read(cx)
                    .replying
                    .as_ref()
                    .map(|r| r.input.read(cx).value().to_string())
            }),
            Some(String::new()),
            "empty Enter must not insert a newline into the quick-reply box"
        );

        // 2. Typing text and pressing Enter emits UnreadsEvent::Reply; because the subscriber did
        //    not mark_read (simulating a canceled guard / failed submit), the draft stays intact.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let input = v.replying.as_ref().expect("reply input").input.clone();
                input.update(cx, |st, cx| st.set_value("looks good", window, cx));
                input.read(cx).focus_handle(cx).focus(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(*events.borrow(), vec!["reply:C0ENG:looks good".to_owned()]);
        assert_eq!(
            vcx.read(|cx| {
                view.read(cx)
                    .replying
                    .as_ref()
                    .map(|r| r.input.read(cx).value().to_string())
            }),
            Some("looks good".to_owned()),
            "draft must remain intact until submission succeeds"
        );

        // 3. Pressing Escape cancels quick-reply cleanly without marking the group read.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(
            vcx.read(|cx| view.read(cx).replying.is_none()),
            "Escape inside quick-reply must close the reply box"
        );
        assert!(
            events.borrow().iter().all(|e| !e.starts_with("read:")),
            "Escape inside quick-reply must not mark the group read"
        );
    }
}
