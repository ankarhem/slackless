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

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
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
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ListAlignment, ListState,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, list, px,
};
use slackless_core::NotifyLevel;
use slackless_core::store::Store;
use slackless_core::types::{ChannelId, ConversationKind, Message, TeamId, Ts, UserId};

use crate::actions::{self, ActionHandler, ActionSet, MenuOrigin, MessageAction};
use crate::avatars::conversation_avatar;
use crate::blockkit::BlockKitState;
use crate::fixtures::Fixtures;
use crate::messages::{
    BlockKitHooks, BodyCache, LinkHandler, LinkTarget, MessageSuggestHandler, day_label,
    message_row_linked_cached_with_kit, message_suggest_handler, reply_bar, same_group,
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
#[cfg(test)]
pub fn store_groups(
    store: &Store,
    team: &TeamId,
    targets: &[(ChannelId, Option<Ts>, Option<Ts>, u32)],
) -> Vec<UnreadGroup> {
    store_groups_for_user(store, team, targets, None)
}

/// Like [`store_groups`], excluding messages authored by `self_user` consistently with
/// [`local_groups`].
pub fn store_groups_for_user(
    store: &Store,
    team: &TeamId,
    targets: &[(ChannelId, Option<Ts>, Option<Ts>, u32)],
    self_user: Option<&UserId>,
) -> Vec<UnreadGroup> {
    let mut groups = Vec::new();
    for (channel, last_read, latest, mention_count) in targets {
        let Ok(rows) = store.channel_history(team, channel, None, STORE_SCAN_LIMIT) else {
            continue;
        };
        let messages: Vec<Message> = rows
            .iter()
            .filter(|row| {
                !row.deleted
                    && unread_row(&row.message, last_read.as_ref())
                    && !self_user.is_some_and(|me| row.message.user.as_ref() == Some(me))
            })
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

/// Overdraw px for `UnreadsView`'s virtualized GPUI `ListState`.
const LIST_OVERDRAW: f32 = 400.;

/// Flattened virtualized row descriptors for [`UnreadsView`]'s GPUI `ListState`.
#[derive(Clone)]
enum UnreadRow {
    Header {
        group_ix: usize,
        channel: ChannelId,
    },
    DateDivider {
        channel: ChannelId,
        day: String,
        first_in_group: bool,
    },
    Message {
        channel: ChannelId,
        message: Rc<Message>,
        grouped: bool,
        keep_inside: bool,
        first_in_group: bool,
        last_in_group: bool,
    },
    Placeholder {
        group_ix: usize,
        channel: ChannelId,
    },
    ReplyBox {
        group_ix: usize,
        channel: ChannelId,
    },
    Footer,
}

/// Logical row identity used to compute minimal `ListState::splice` diffs.
#[derive(Clone, PartialEq, Eq)]
enum UnreadRowKey {
    Header(ChannelId),
    DateDivider(ChannelId, String),
    Message(ChannelId, Ts),
    Placeholder(ChannelId),
    ReplyBox(ChannelId),
    Footer,
}

impl UnreadRow {
    fn key(&self) -> UnreadRowKey {
        match self {
            Self::Header { channel, .. } => UnreadRowKey::Header(channel.clone()),
            Self::DateDivider { channel, day, .. } => {
                UnreadRowKey::DateDivider(channel.clone(), day.clone())
            }
            Self::Message {
                channel, message, ..
            } => UnreadRowKey::Message(channel.clone(), message.ts.clone()),
            Self::Placeholder { channel, .. } => UnreadRowKey::Placeholder(channel.clone()),
            Self::ReplyBox { channel, .. } => UnreadRowKey::ReplyBox(channel.clone()),
            Self::Footer => UnreadRowKey::Footer,
        }
    }
}

fn diff_row_keys<K: PartialEq>(old: &[K], new: &[K]) -> Vec<(Range<usize>, usize)> {
    if old.len() == new.len() && old.iter().zip(new.iter()).all(|(a, b)| a == b) {
        return Vec::new();
    }
    let start = old
        .iter()
        .zip(new.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (old.len() - start).min(new.len() - start);
    let suffix = old[old.len() - max_suffix..]
        .iter()
        .rev()
        .zip(new[new.len() - max_suffix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    if start < old_end || start < new_end {
        vec![(start..old_end, new_end - start)]
    } else {
        Vec::new()
    }
}

fn build_unread_rows(
    groups: &[UnreadGroup],
    collapsed: &HashSet<ChannelId>,
    replying_channel: Option<&ChannelId>,
    reused: Option<&HashMap<(ChannelId, Ts), Rc<Message>>>,
) -> (Vec<UnreadRow>, Vec<usize>) {
    if groups.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut rows = Vec::new();
    let mut header_rows = Vec::with_capacity(groups.len());
    for (group_ix, group) in groups.iter().enumerate() {
        header_rows.push(rows.len());
        rows.push(UnreadRow::Header {
            group_ix,
            channel: group.channel.clone(),
        });
        if collapsed.contains(&group.channel) {
            continue;
        }
        if group.messages.is_empty() {
            rows.push(UnreadRow::Placeholder {
                group_ix,
                channel: group.channel.clone(),
            });
        } else {
            let mut prev_day: Option<String> = None;
            let mut prev_msg: Option<&Message> = None;
            for (m_ix, message) in group.messages.iter().enumerate() {
                let day = day_label(&message.ts);
                let date_break = match prev_day.as_deref() {
                    None => day != "Today",
                    Some(prev) => prev != day,
                };
                if date_break {
                    rows.push(UnreadRow::DateDivider {
                        channel: group.channel.clone(),
                        day: day.clone(),
                        first_in_group: m_ix == 0,
                    });
                }
                let grouped = (!date_break)
                    .then(|| prev_msg.filter(|prev| same_group(prev, message)))
                    .flatten()
                    .is_some();
                let keep_inside = m_ix == 0 && !date_break;
                let msg_rc = reused
                    .and_then(|map| {
                        map.get(&(group.channel.clone(), message.ts.clone()))
                            .cloned()
                    })
                    .unwrap_or_else(|| Rc::new(message.clone()));
                rows.push(UnreadRow::Message {
                    channel: group.channel.clone(),
                    message: msg_rc,
                    grouped,
                    keep_inside,
                    first_in_group: m_ix == 0 && !date_break,
                    last_in_group: m_ix + 1 == group.messages.len(),
                });
                prev_day = Some(day);
                prev_msg = Some(message);
            }
        }
        if replying_channel == Some(&group.channel) {
            rows.push(UnreadRow::ReplyBox {
                group_ix,
                channel: group.channel.clone(),
            });
        }
    }
    rows.push(UnreadRow::Footer);
    (rows, header_rows)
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
    /// Virtualized list state backing the flattened unread stream.
    list_state: ListState,
    /// Flattened virtualized rows backing `list_state`.
    rows: Vec<UnreadRow>,
    /// Row index of each group's `Header` in `rows`, parallel to `groups`.
    group_header_row: Vec<usize>,
    /// Per-message modeled body cache reused across scroll and hover frames.
    body_cache: RefCell<BodyCache>,
    /// Active sort order for unread sections.
    sort: UnreadsSort,
    /// Active inline reply composer on one unread card (`F-CORE-031`).
    replying: Option<QuickReply>,
    /// Thread currently open in the right-hand panel so its root row carries Slack's tint.
    open_thread: Option<(ChannelId, Ts)>,
    /// Message timestamps currently saved for later (mirrored from `LaterView`).
    saved: HashSet<Ts>,
    /// Cached quick-reaction list refreshed once per render frame for virtualized rows.
    quick_reactions: Rc<Vec<String>>,
    /// Interactive Block Kit control state for blocks rendered in unread messages.
    kit: Entity<BlockKitState>,
    /// Optional Block Kit callback for live `external_select` suggestions in unreads.
    on_block_suggestions: Option<MessageSuggestHandler>,
    /// Optional Block Kit callback for opening the Workflow Details dialog from unreads.
    on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    /// Optional Block Kit callback for hydrating `call` blocks via `calls.info` in unreads.
    on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<UnreadsEvent> for UnreadsView {}

impl UnreadsView {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<UnreadsView> {
        cx.new(|cx| {
            let kit = cx.new(|_| BlockKitState::default());
            let subscriptions = vec![cx.observe(&kit, |_, _, cx| cx.notify())];
            UnreadsView {
                fixtures,
                groups: Vec::new(),
                recommended_order: Vec::new(),
                loading: false,
                collapsed: HashSet::new(),
                focused: None,
                list_state: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                rows: Vec::new(),
                group_header_row: Vec::new(),
                body_cache: RefCell::new(BodyCache::default()),
                sort: UnreadsSort::Recommended,
                replying: None,
                open_thread: None,
                saved: HashSet::new(),
                quick_reactions: Rc::new(Vec::new()),
                kit,
                on_block_suggestions: None,
                on_workflow_details: None,
                on_call_refresh: None,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Wire live `blocks.suggestions` / `chat.attachmentSuggestion` fetching for Block Kit
    /// `external_select` elements rendered inside All Unreads.
    pub fn set_block_suggestions_handler(&mut self, handler: MessageSuggestHandler) {
        self.on_block_suggestions = Some(handler);
    }

    /// Deliver fetched `blocks.suggestions` options into All Unreads' Block Kit state.
    pub fn set_block_suggestions(
        &mut self,
        key: String,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.kit.update(cx, |kit, cx| {
            kit.set_suggestions(key, options);
            cx.notify();
        });
    }

    /// Wire the Workflow Details dialog callback for workflow buttons and chips in All Unreads.
    pub fn set_workflow_details_handler(
        &mut self,
        handler: crate::blockkit::WorkflowDetailsHandler,
    ) {
        self.on_workflow_details = Some(handler);
    }

    /// Wire live `calls.info` hydration for `call` blocks rendered inside All Unreads.
    pub fn set_call_refresh_handler(&mut self, handler: crate::blockkit::CallRefreshHandler) {
        self.on_call_refresh = Some(handler);
    }

    /// Store a hydrated `calls.info` payload in All Unreads' Block Kit state.
    pub fn set_call_info(
        &mut self,
        call_id: String,
        info: slackless_core::api::CallInfo,
        cx: &mut Context<Self>,
    ) {
        self.kit.update(cx, |kit, cx| {
            kit.set_call_info(call_id, info);
            cx.notify();
        });
    }

    pub(crate) fn has_block_kit_handlers(&self) -> bool {
        self.on_block_suggestions.is_some()
            && self.on_workflow_details.is_some()
            && self.on_call_refresh.is_some()
    }

    #[cfg(test)]
    pub(crate) fn block_kit_for_test(&self) -> Entity<BlockKitState> {
        self.kit.clone()
    }

    /// Rebuild `rows` from `groups`, `collapsed`, and `replying` and synchronize `list_state`
    /// via surgical splices (preserving scroll position) or a full reset when requested.
    fn sync_rows(&mut self, reset_scroll: bool, reuse_rc: bool) {
        let reused: Option<HashMap<(ChannelId, Ts), Rc<Message>>> = reuse_rc.then(|| {
            self.rows
                .iter()
                .filter_map(|row| match row {
                    UnreadRow::Message {
                        channel, message, ..
                    } => Some(((channel.clone(), message.ts.clone()), Rc::clone(message))),
                    _ => None,
                })
                .collect()
        });
        let replying_ch = self.replying.as_ref().map(|r| &r.channel);
        let (new_rows, new_headers) =
            build_unread_rows(&self.groups, &self.collapsed, replying_ch, reused.as_ref());
        self.group_header_row = new_headers;
        if reset_scroll || self.rows.len() != self.list_state.item_count() {
            self.rows = new_rows;
            self.list_state.reset(self.rows.len());
            return;
        }
        let old_keys: Vec<UnreadRowKey> = self.rows.iter().map(UnreadRow::key).collect();
        let new_keys: Vec<UnreadRowKey> = new_rows.iter().map(UnreadRow::key).collect();
        let splices = diff_row_keys(&old_keys, &new_keys);
        self.rows = new_rows;
        if splices.is_empty() {
            if !reuse_rc && !self.rows.is_empty() {
                self.list_state.remeasure_items(0..self.rows.len());
            }
        } else {
            for (range, count) in splices {
                self.list_state.splice(range, count);
            }
        }
    }

    fn refresh_message_row(&mut self, channel: &ChannelId, ts: &Ts, updated: &Message) {
        if let Some((ix, UnreadRow::Message { message, .. })) =
            self.rows.iter_mut().enumerate().find(|(_, row)| {
                matches!(
                    row,
                    UnreadRow::Message {
                        channel: ch,
                        message,
                        ..
                    } if ch == channel && message.ts == *ts
                )
            })
        {
            *message = Rc::new(updated.clone());
            if ix < self.list_state.item_count() {
                self.list_state.remeasure_items(ix..ix + 1);
            }
        }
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
            let count = self.list_state.item_count();
            if count > 0 {
                self.list_state.remeasure_items(0..count);
            }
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
        let updated = msg.clone();
        self.refresh_message_row(channel, ts, &updated);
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
        let updated = msg.clone();
        self.refresh_message_row(channel, ts, &updated);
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
            if group.newest_ts > *ts {
                self.sync_rows(false, true);
                cx.notify();
                return;
            }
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
        self.sync_rows(false, true);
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
        if !self.fixtures.shares_data(&fixtures) {
            self.body_cache.borrow_mut().clear();
        }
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
        if !self.fixtures.shares_data(&fixtures) {
            self.body_cache.borrow_mut().clear();
        }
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
        let self_user = &self.fixtures.self_user;
        let mut fresh: HashMap<ChannelId, UnreadGroup> = groups
            .into_iter()
            .map(|mut group| {
                group
                    .messages
                    .retain(|message| message.user.as_ref() != Some(self_user));
                (group.channel.clone(), group)
            })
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
        let was_empty = self.groups.is_empty();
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
        self.sync_rows(was_empty || self.groups.is_empty(), false);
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
        self.sync_rows(true, true);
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
        self.body_cache.borrow_mut().clear();
        let count = self.list_state.item_count();
        if count > 0 {
            self.list_state.remeasure_items(0..count);
        }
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
        self.body_cache.borrow_mut().clear();
        self.kit.update(cx, |kit, cx| {
            *kit = BlockKitState::default();
            cx.notify();
        });
        self.sync_rows(true, false);
        cx.notify();
    }

    /// The view's keys (Slack's "Navigate unread messages"): Up/Down move the focus,
    /// Left/Right collapse or expand the focused group, Esc cancels an open quick reply or marks
    /// the focused group read. Returns whether the key was taken; with nothing unread no key is.
    pub fn handle_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        match key {
            "up" | "down" if !self.groups.is_empty() => {
                let next = match self.focused {
                    None => 0,
                    Some(ix) if key == "down" => (ix + 1).min(self.groups.len() - 1),
                    Some(ix) => ix.saturating_sub(1),
                };
                self.focused = Some(next);
                if let Some(&row_ix) = self.group_header_row.get(next) {
                    self.list_state.scroll_to_reveal_item(row_ix);
                }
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
                self.sync_rows(false, true);
                cx.notify();
                true
            }
            "escape" if self.replying.is_some() => {
                self.cancel_reply(cx);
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
        self.sync_rows(false, true);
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
                self.sync_rows(false, true);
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
        self.sync_rows(false, true);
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
            channel: channel.clone(),
            input,
            _subscription: subscription,
        });
        self.sync_rows(false, true);
        if let Some(ix) = self.rows.iter().position(
            |row| matches!(row, UnreadRow::ReplyBox { channel: ch, .. } if *ch == channel),
        ) {
            let vp = self.list_state.viewport_bounds();
            let intersects_vp = self
                .list_state
                .bounds_for_item(ix)
                .is_some_and(|b| b.bottom() > vp.top() && b.top() < vp.bottom());
            if intersects_vp {
                self.list_state.scroll_to_reveal_item(ix);
            } else {
                self.list_state.scroll_to(gpui::ListOffset {
                    item_ix: ix,
                    offset_in_item: px(0.),
                });
            }
        }
        cx.notify();
    }

    fn cancel_reply(&mut self, cx: &mut Context<Self>) {
        if self.replying.take().is_some() {
            self.sync_rows(false, true);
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

    /// Render a single flattened row for GPUI `list(...)`.
    fn render_list_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let (
            border,
            muted,
            background,
            foreground,
            danger,
            danger_foreground,
            link,
            hover,
            strip_bg,
        ) = (
            theme.border,
            theme.muted_foreground,
            theme.background,
            theme.foreground,
            theme.danger,
            theme.danger_foreground,
            theme.link,
            theme.accent,
            theme.muted.opacity(0.42),
        );
        match row {
            UnreadRow::Header { group_ix, channel } => {
                let Some(group) = self.groups.get(group_ix) else {
                    return div().into_any_element();
                };
                let collapsed = self.collapsed.contains(&channel);
                let focused = self.focused == Some(group_ix);
                let show_esc_hint = focused || (self.focused.is_none() && group_ix == 0);
                let conversation = self.fixtures.conversation(&channel);
                let label = conversation
                    .map(|conversation| self.fixtures.conversation_label(conversation))
                    .unwrap_or_else(|| channel.to_string());
                let kind = conversation.map(|conversation| conversation.kind());
                let badge = match kind {
                    Some(ConversationKind::Im) | Some(ConversationKind::Mpim) => conversation
                        .map(|conversation| {
                            conversation_avatar(&self.fixtures, conversation, 18., background, cx)
                                .into_any_element()
                        })
                        .unwrap_or_else(|| div().into_any_element()),
                    Some(ConversationKind::PrivateChannel) => Icon::new(IconName::Lock)
                        .text_color(foreground)
                        .size(px(14.))
                        .into_any_element(),
                    _ => Icon::new(IconName::Hash)
                        .text_color(foreground)
                        .size(px(14.))
                        .into_any_element(),
                };
                let name = match kind {
                    Some(ConversationKind::PublicChannel)
                    | Some(ConversationKind::PrivateChannel) => {
                        label.trim_start_matches("# ").to_owned()
                    }
                    _ => label,
                };
                let open = channel.clone();
                let mark_read = channel.clone();
                let toggle_ch = channel.clone();
                let reply_channel = channel.clone();
                let mention_count = group.mention_count;
                let msg_count = group.messages.len();
                let count_label = (msg_count > 0).then(|| {
                    if msg_count == 1 {
                        "1 message".to_owned()
                    } else {
                        format!("{msg_count} messages")
                    }
                });
                let hdr_group = SharedString::from(format!("unreads-hdr-{}", channel.as_str()));

                h_flex()
                    .relative()
                    .w_full()
                    .flex_none()
                    .group(hdr_group.clone())
                    .h(px(44.))
                    .px_5()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .bg(strip_bg)
                    .border_b_1()
                    .when(group_ix > 0, |header| header.border_t_1())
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
                                    .id(SharedString::from(format!(
                                        "unreads-collapse-{}",
                                        channel.as_str()
                                    )))
                                    .debug_selector(move || format!("unreads-collapse-{group_ix}"))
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle(&toggle_ch, cx)
                                    })),
                            )
                            .child(
                                h_flex()
                                    .id(SharedString::from(format!(
                                        "unreads-open-{}",
                                        channel.as_str()
                                    )))
                                    .debug_selector(move || format!("unreads-open-{group_ix}"))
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
                                    .when(mention_count > 0, |row| {
                                        row.child(
                                            div()
                                                .rounded_full()
                                                .bg(danger)
                                                .text_xs()
                                                .px_1p5()
                                                .text_color(danger_foreground)
                                                .child(mention_count.to_string()),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .items_center()
                            .gap_2p5()
                            .child(
                                div()
                                    .invisible()
                                    .group_hover(hdr_group, |el| el.visible())
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "unreads-reply-btn-{}",
                                            channel.as_str()
                                        )))
                                        .ghost()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::Reply)
                                        .tooltip("Quick reply")
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.start_reply(reply_channel.clone(), window, cx);
                                            }),
                                        ),
                                    ),
                            )
                            .children(
                                count_label
                                    .map(|label| div().text_xs().text_color(muted).child(label)),
                            )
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
                                                .text_color(foreground)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child("Esc"),
                                        )
                                        .child("to"),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!(
                                    "unreads-mark-read-{}",
                                    channel.as_str()
                                )))
                                .debug_selector(move || format!("unreads-mark-read-{group_ix}"))
                                .outline()
                                .with_size(Size::Small)
                                .label("Mark as Read")
                                .on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.mark_read(&mark_read, cx)
                                    }),
                                ),
                            ),
                    )
                    .into_any_element()
            }
            UnreadRow::DateDivider {
                channel,
                day,
                first_in_group,
            } => div()
                .w_full()
                .bg(background)
                .when(first_in_group, |el| el.pt_3())
                .when(!first_in_group, |el| el.pt_1())
                .child(crate::messages::date_divider(
                    day.clone(),
                    format!("unreads-{}-day-{day}", channel.as_str()),
                    None,
                    cx,
                ))
                .into_any_element(),
            UnreadRow::Message {
                channel,
                message,
                grouped,
                keep_inside,
                first_in_group,
                last_in_group,
            } => {
                let view = cx.entity();
                let view_for_links = view.clone();
                let links: LinkHandler = Rc::new(move |target, _window, cx| {
                    view_for_links
                        .update(cx, |_, cx| cx.emit(UnreadsEvent::OpenLink(target.clone())));
                });
                let hover_bg = cx.theme().secondary.opacity(0.5);
                let saved_bg = cx.theme().warning.opacity(0.08);
                let thread_bg = crate::theme::thread_root(cx);
                let msg_group = SharedString::from(format!(
                    "unreads-msg-{}-{}",
                    channel.as_str(),
                    message.ts.as_str()
                ));
                let key = format!("unreads-row-{}-{}", channel.as_str(), message.ts.as_str());
                let grouped_arg = grouped.then(|| msg_group.clone());
                let is_saved = self.saved.contains(&message.ts);
                let is_open_thread = !is_saved
                    && self
                        .open_thread
                        .as_ref()
                        .is_some_and(|(ch, ts)| *ch == channel && *ts == message.ts);

                let (view_for_action, ch_for_action, ts_for_action) =
                    (view.clone(), channel.clone(), message.ts.clone());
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
                    own: message.user.as_ref() == Some(&self.fixtures.self_user),
                    reply: true,
                    saved: is_saved,
                    pinned: message.pinned_to.contains(&channel),
                    in_thread: false,
                };
                if crate::blockkit::needs_prepare_inputs(&message) {
                    crate::blockkit::prepare_inputs(&self.kit, &message, window, cx);
                }
                let on_suggest = self
                    .on_block_suggestions
                    .as_ref()
                    .map(|cb| message_suggest_handler(&channel, &message, cb));
                let hooks = BlockKitHooks {
                    kit: Some(&self.kit),
                    on_suggest,
                    on_workflow_details: self.on_workflow_details.clone(),
                    on_call_refresh: self.on_call_refresh.clone(),
                };
                let row_body = message_row_linked_cached_with_kit(
                    &self.fixtures,
                    Some(&channel),
                    &message,
                    &self.body_cache,
                    Some(&handler),
                    Some(&links),
                    grouped_arg,
                    hooks,
                    cx,
                );
                let ch = channel.clone();
                let ts = message.ts.clone();
                let view_for_thread = view.clone();
                let reply_bar_el = reply_bar(
                    &self.fixtures,
                    &message,
                    SharedString::from(format!(
                        "unreads-thread-chip-{}-{}",
                        channel.as_str(),
                        message.ts.as_str()
                    )),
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
                // Align flush with `message_row_in_thread_cached`'s body (36px avatar + 12px gap).
                .map(|bar| div().pl(px(48.)).child(bar));
                let quick = Rc::clone(&self.quick_reactions);
                let hover_fixtures = self.fixtures.clone();
                let menu_handler = handler.clone();
                let row_key = key.clone();
                let item =
                    actions::HoverOverlay::new(SharedString::from(key), move |hover, _, cx| {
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
                div()
                    .w_full()
                    .bg(background)
                    .when(first_in_group, |el| el.pt_3())
                    .when(!first_in_group, |el| el.pt_1())
                    .when(last_in_group, |el| el.pb_3())
                    .child(item)
                    .into_any_element()
            }
            UnreadRow::Placeholder { group_ix, channel } => div()
                .id(SharedString::from(format!(
                    "unreads-load-{}",
                    channel.as_str()
                )))
                .debug_selector(move || format!("unreads-load-{group_ix}"))
                .w_full()
                .bg(background)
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
            UnreadRow::ReplyBox { group_ix, channel } => {
                let Some(input) = self
                    .replying
                    .as_ref()
                    .filter(|r| r.channel == channel)
                    .map(|r| r.input.clone())
                else {
                    return div().into_any_element();
                };
                h_flex()
                    .w_full()
                    .bg(background)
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
                            Button::new(SharedString::from(format!(
                                "unreads-reply-cancel-{}",
                                channel.as_str()
                            )))
                            .debug_selector(move || format!("unreads-reply-cancel-{group_ix}"))
                            .ghost()
                            .label("Cancel"),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_reply(cx))),
                    )
                    .child(
                        crate::preferences::form_button(
                            Button::new(SharedString::from(format!(
                                "unreads-reply-send-{}",
                                channel.as_str()
                            )))
                            .debug_selector(move || format!("unreads-reply-send-{group_ix}"))
                            .primary()
                            .label("Send"),
                            cx,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.submit_reply(cx))),
                    )
                    .into_any_element()
            }
            UnreadRow::Footer => h_flex()
                .w_full()
                .flex_none()
                .justify_center()
                .py_6()
                .child(
                    Button::new("unreads-mark-all-bottom")
                        .outline()
                        .with_size(Size::Small)
                        .label("Mark All Messages Read")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(UnreadsEvent::MarkAllRead))),
                )
                .into_any_element(),
        }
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
        self.quick_reactions = Rc::new(crate::preferences::active_quick_reactions(
            &self.fixtures.quick_reactions,
            cx,
        ));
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
        let body = if self.groups.is_empty() {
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
                .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
                .child(
                    list(
                        self.list_state.clone(),
                        cx.processor(|this, ix, window, cx| this.render_list_row(ix, window, cx)),
                    )
                    .flex_1()
                    .min_h_0()
                    .w_full(),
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

    #[test]
    fn store_groups_for_user_excludes_own_messages_consistently_with_local_groups() {
        let fixtures = fixtures::load();
        let store =
            crate::search::fixture_archive(&fixtures).expect("the fixture archive seeds a store");
        let team = fixtures.rail_workspaces()[0].id.clone();
        let channel = ChannelId::from("D0ALICE");
        let last_read = fixtures
            .conversation(&channel)
            .and_then(|dm| dm.last_read.clone());
        let targets = vec![(channel.clone(), last_read, None, 0)];
        let guard = store.lock().expect("store lock");
        let with_self = store_groups(&guard, &team, &targets);
        let without_self =
            store_groups_for_user(&guard, &team, &targets, Some(&fixtures.self_user));
        let expected_local = local_groups(&fixtures, std::slice::from_ref(&channel));

        assert_eq!(without_self.len(), 1);
        assert_eq!(expected_local.len(), 1);
        assert!(
            with_self[0]
                .messages
                .iter()
                .any(|m| m.user.as_ref() == Some(&fixtures.self_user)),
            "fixture D0ALICE has an own message after last_read"
        );
        assert!(
            without_self[0]
                .messages
                .iter()
                .all(|m| m.user.as_ref() != Some(&fixtures.self_user)),
            "store_groups_for_user must exclude own messages"
        );
        assert_eq!(
            without_self[0].messages.len(),
            expected_local[0].messages.len(),
            "store_groups_for_user must match local_groups count"
        );
    }

    #[gpui::test]
    fn remove_message_keeps_placeholder_when_newest_ts_is_ahead_of_deleted_row(
        cx: &mut TestAppContext,
    ) {
        let fixtures = Arc::new(fixtures::load());
        let view = cx.update(|cx| UnreadsView::new(fixtures.clone(), cx));
        let lagging = ChannelId::from("C_LAG");
        let synced = ChannelId::from("C_SYNC");
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                let lagging_group = UnreadGroup {
                    channel: lagging.clone(),
                    messages: vec![Message {
                        ts: Ts::from("100.000001"),
                        ..Default::default()
                    }],
                    newest_ts: Ts::from("500.000000"),
                    mention_count: 1,
                };
                v.show_local(
                    fixtures.clone(),
                    vec![lagging_group, group("C_SYNC", &["200.000001"])],
                    cx,
                );
                // Deleting the only locally cached row when `newest_ts` is ahead keeps a placeholder.
                v.remove_message(&lagging, &Ts::from("100.000001"), cx);
                assert_eq!(v.groups.len(), 2);
                assert_eq!(v.groups[0].channel, lagging);
                assert!(v.groups[0].messages.is_empty());
                assert_eq!(v.groups[0].newest_ts, Ts::from("500.000000"));
                assert!(matches!(v.rows.get(1), Some(UnreadRow::Placeholder { .. })));

                // Deleting the sole message when `newest_ts == ts` drops the card completely.
                v.remove_message(&synced, &Ts::from("200.000001"), cx);
                assert_eq!(v.groups.len(), 1);
                assert_eq!(v.groups[0].channel, lagging);
            });
        });
    }

    #[gpui::test]
    fn handle_key_escape_cancels_quick_reply_before_marking_channel_read(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let marked = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
        let marked_sub = marked.clone();
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let view = UnreadsView::new(fixtures.clone(), cx);
            cx.subscribe(&view, move |_, _, event: &UnreadsEvent, _| {
                if let UnreadsEvent::MarkRead { channel, .. } = event {
                    marked_sub.borrow_mut().push(channel.clone());
                }
            })
            .detach();
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("UnreadsView mounted");
        let c1 = ChannelId::from("C1");

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(
                    fixtures.clone(),
                    vec![group("C1", &["100.000001"]), group("C2", &["200.000001"])],
                    cx,
                );
                v.start_reply(c1.clone(), window, cx);
                assert!(v.replying.is_some());

                // First Escape cancels quick-reply without marking C1 read.
                assert!(v.handle_key("escape", cx));
                assert!(v.replying.is_none());
                assert_eq!(v.groups.len(), 2);
            });
        });
        assert!(
            marked.borrow().is_empty(),
            "first Escape while replying must not mark the channel read"
        );

        vcx.update(|_, cx| {
            view.update(cx, |v, cx| {
                // Second Escape marks the focused group read.
                assert!(v.handle_key("escape", cx));
                assert_eq!(v.groups.len(), 1);
            });
        });
        assert_eq!(*marked.borrow(), vec![c1]);
    }

    #[gpui::test]
    fn unreads_view_virtualizes_rows_syncs_list_state_and_filters_own_store_messages(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let me = fixtures.self_user.clone();
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(800.), px(600.)), move |window, cx| {
            let view = UnreadsView::new(fx_in, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted UnreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let eng = ChannelId::from("C0ENG");
        let general = ChannelId::from("C0GENERAL");
        let peer_msg = Message {
            ts: Ts::from("1700000100.000100"),
            user: Some(UserId::from("U0OTHER")),
            text: "Hello unread".into(),
            ..Default::default()
        };
        let own_msg = Message {
            ts: Ts::from("1700000101.000100"),
            user: Some(me),
            text: "My own message".into(),
            ..Default::default()
        };
        let store_group = UnreadGroup {
            channel: eng.clone(),
            messages: vec![peer_msg, own_msg],
            newest_ts: Ts::from("1700000101.000100"),
            mention_count: 0,
        };

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_store(
                    vec![store_group, group("C0GENERAL", &["1700000200.000100"])],
                    &[eng.clone(), general.clone()],
                    cx,
                );
                assert_eq!(
                    v.groups[0].messages.len(),
                    1,
                    "show_store must filter out own messages"
                );
                assert_eq!(v.list_state.item_count(), v.rows.len());
            });
            let _ = window.draw(cx);
        });

        // Collapse, expand, quick-reply, and clear keep ListState in sync with rows.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                let expanded_count = v.rows.len();
                v.toggle(&eng, cx);
                assert!(v.rows.len() < expanded_count);
                assert_eq!(v.list_state.item_count(), v.rows.len());

                v.start_reply(eng.clone(), window, cx);
                assert_eq!(v.list_state.item_count(), v.rows.len());
                assert!(
                    v.rows
                        .iter()
                        .any(|r| matches!(r, UnreadRow::ReplyBox { .. }))
                );

                v.cancel_reply(cx);
                assert_eq!(v.list_state.item_count(), v.rows.len());
                assert!(
                    !v.rows
                        .iter()
                        .any(|r| matches!(r, UnreadRow::ReplyBox { .. }))
                );

                v.set_fixtures(fixtures.clone(), cx);
                v.clear_for_workspace(fixtures.clone(), cx);
                assert!(v.rows.is_empty());
                assert_eq!(v.list_state.item_count(), 0);
            });
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn start_reply_scrolls_virtualized_reply_box_into_view_and_focuses_input(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(800.), px(260.)), move |window, cx| {
            let view = UnreadsView::new(fx_in, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted UnreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let eng = ChannelId::from("C0ENG");
        let messages: Vec<Message> = (0..35_u64)
            .map(|i| Message {
                ts: Ts::from(format!("{}.000100", 1_700_000_000 + i * 600)),
                user: Some(UserId::from("U0OTHER")),
                text: format!("Tall unread message #{i}"),
                ..Default::default()
            })
            .collect();
        let newest_ts = messages
            .last()
            .expect("tall unread group has messages")
            .ts
            .clone();
        let tall_group = UnreadGroup {
            channel: eng.clone(),
            messages,
            newest_ts,
            mention_count: 0,
        };

        let reply_ix = vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(fixtures, vec![tall_group], cx);
            });
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).list_state.logical_scroll_top().item_ix, 0);

            let reply_ix = view.update(cx, |v, cx| {
                v.start_reply(eng.clone(), window, cx);
                v.rows
                    .iter()
                    .position(
                        |row| matches!(row, UnreadRow::ReplyBox { channel, .. } if *channel == eng),
                    )
                    .expect("ReplyBox row must exist after start_reply")
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            reply_ix
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let v = view.read(cx);
            let top_after = v.list_state.logical_scroll_top().item_ix;
            assert!(
                top_after > 0,
                "start_reply on a tall group must scroll list_state down to reveal ReplyBox (top={top_after})"
            );
            assert!(
                v.list_state.bounds_for_item(reply_ix).is_some(),
                "ReplyBox row (ix={reply_ix}) must be painted inside the visible viewport"
            );
            let input = &v.replying.as_ref().expect("active quick reply").input;
            assert!(
                input.read(cx).focus_handle(cx).is_focused(window),
                "quick reply input must be focused after start_reply"
            );
        });
    }

    #[gpui::test]
    fn block_kit_state_and_callbacks_work_and_clear_on_workspace_switch(cx: &mut TestAppContext) {
        use gpui_kit::VisualTestContext;
        use gpui_kit::gpui::Modifiers;
        use serde_json::json;
        use slackless_core::types::Block;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(fixtures::load());
        let ch = ChannelId::from("C0ENG");
        let ts = Ts::from("1700091000.000100");
        let msg = Message {
            ts: ts.clone(),
            user: Some(UserId::from("U0OTHER")),
            text: "interactive unread block kit".into(),
            blocks: vec![
                Block::Unknown {
                    r#type: "actions".into(),
                    raw: json!({
                        "type": "actions",
                        "block_id": "act_blk",
                        "elements": [{
                            "type": "checkboxes",
                            "action_id": "chk1",
                            "options": [{
                                "text": { "type": "plain_text", "text": "Notify team" },
                                "value": "notify"
                            }]
                        }]
                    }),
                },
                Block::Unknown {
                    r#type: "input".into(),
                    raw: json!({
                        "type": "input",
                        "block_id": "b_ext",
                        "label": { "type": "plain_text", "text": "Issue" },
                        "element": {
                            "type": "external_select",
                            "action_id": "a_ext",
                            "placeholder": { "type": "plain_text", "text": "Pick issue" }
                        }
                    }),
                },
                Block::Unknown {
                    r#type: "context".into(),
                    raw: json!({
                        "type": "context",
                        "elements": [{
                            "type": "workflow",
                            "title": "Deploy",
                            "trigger": {
                                "id": "Ft09UNREAD",
                                "url": "https://slack.com/shortcuts/Ft09UNREAD/xyz"
                            }
                        }]
                    }),
                },
            ],
            ..Default::default()
        };

        let block_actions: Rc<RefCell<Vec<serde_json::Value>>> = Rc::new(RefCell::new(Vec::new()));
        let suggests: Rc<RefCell<Vec<(ChannelId, Ts, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let wf_reqs: Rc<RefCell<Vec<crate::blockkit::WorkflowDetailsRequest>>> =
            Rc::new(RefCell::new(Vec::new()));
        let actions_in = Rc::clone(&block_actions);
        let suggests_in = Rc::clone(&suggests);
        let wf_in = Rc::clone(&wf_reqs);
        let slot: Rc<RefCell<Option<Entity<UnreadsView>>>> = Rc::new(RefCell::new(None));
        let slot_in = Rc::clone(&slot);
        let fx_in = fixtures.clone();

        let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = UnreadsView::new(fx_in, cx);
            view.update(cx, |v, _| {
                v.set_block_suggestions_handler(Rc::new(move |ev, _| {
                    suggests_in.borrow_mut().push((
                        ev.channel,
                        ev.message_ts,
                        ev.request.action_id,
                    ));
                }));
                v.set_workflow_details_handler(Rc::new(move |req, _, _| {
                    wf_in.borrow_mut().push(req);
                }));
            });
            cx.subscribe(&view, move |_, _, ev: &UnreadsEvent, _| {
                if let UnreadsEvent::MessageAction {
                    action: MessageAction::BlockAction { action, .. },
                    ..
                } = ev
                {
                    actions_in.borrow_mut().push(action.clone());
                }
            })
            .detach();
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted UnreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(
                    fixtures.clone(),
                    vec![UnreadGroup {
                        channel: ch.clone(),
                        messages: vec![msg],
                        newest_ts: ts.clone(),
                        mention_count: 0,
                    }],
                    cx,
                );
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // 1. Clicking checkbox twice toggles persisted BlockKitState: checked then unchecked.
        let chk_pt = vcx
            .debug_bounds("bk-1700091000.000100/act_blk/chk1-notify")
            .expect("checkbox rendered in UnreadsView")
            .center();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        vcx.simulate_click(chk_pt, Modifiers::default());
        vcx.run_until_parked();
        {
            let fired = block_actions.borrow();
            assert_eq!(
                fired.len(),
                2,
                "two checkbox clicks must emit two BlockActions"
            );
            assert_eq!(
                fired[0]["selected_options"].as_array().map(Vec::len),
                Some(1),
                "first checkbox click must check option in BlockKitState"
            );
            assert_eq!(
                fired[1]["selected_options"].as_array().map(Vec::len),
                Some(0),
                "second checkbox click must read persisted BlockKitState and uncheck option"
            );
        }

        // 2. External select search button triggers on_block_suggestions with channel + ts.
        let ext_pt = vcx
            .debug_bounds("bk-ext-load-1700091000.000100/b_ext/a_ext")
            .expect("external_select button rendered in UnreadsView")
            .center();
        vcx.simulate_click(ext_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            suggests.borrow().as_slice(),
            &[(ch, ts, "a_ext".to_owned())],
            "UnreadsView must forward external_select suggestions with channel and ts"
        );

        // 3. Workflow chip info button triggers on_workflow_details (block ix=2, element n=0 -> 2*19+0=38).
        let wf_pt = vcx
            .debug_bounds("bk-wf-info-1700091000.000100-38")
            .expect("workflow info button rendered in UnreadsView")
            .center();
        vcx.simulate_click(wf_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(wf_reqs.borrow().len(), 1);
        assert_eq!(
            wf_reqs.borrow()[0].trigger_id.as_deref(),
            Some("Ft09UNREAD")
        );

        // 4. clear_for_workspace resets BlockKitState completely.
        vcx.update(|_, cx| {
            let kit = view.read(cx).block_kit_for_test();
            view.update(cx, |v, cx| {
                v.set_call_info(
                    "R0UNREAD".into(),
                    slackless_core::api::CallInfo {
                        id: "R0UNREAD".into(),
                        title: Some("Standup".into()),
                        ..Default::default()
                    },
                    cx,
                );
            });
            kit.update(cx, |k, _| {
                k.set_block_errors(HashMap::from([("b_ext".into(), "Required".into())]));
            });
            assert!(kit.read(cx).call_info("R0UNREAD").is_some());
            assert!(kit.read(cx).block_error("b_ext").is_some());

            view.update(cx, |v, cx| v.clear_for_workspace(fixtures.clone(), cx));
            assert!(
                kit.read(cx).call_info("R0UNREAD").is_none(),
                "clear_for_workspace must reset UnreadsView BlockKitState call info"
            );
            assert!(
                kit.read(cx).block_error("b_ext").is_none(),
                "clear_for_workspace must reset UnreadsView BlockKitState block errors"
            );
        });
    }
}
