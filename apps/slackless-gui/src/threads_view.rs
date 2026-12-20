//! The Threads view (the sidebar's "Threads" row): every followed thread as one card - the
//! channel + participants header above a rounded bordered card with the root message, a
//! clickable "Show N more replies" expander, the latest replies, and a docked reply composer
//! with "Also send to #channel" (click another card's bordered "Reply..." bar to move it).
//! Cards, their derivations and the card element live in [`crate::threads_cards`].
//!
//! Data: live mode asks the core for Slack's own list (`subscriptions.thread.getView`,
//! [`slackless_core::Command::FetchThreads`]) and shows store-derived cards until it lands -
//! and keeps them when the fetch fails. Fixture mode derives the cards from the bundled
//! workspace.
//!
//! `ThreadsView::new(Arc<Fixtures>, &mut Window, &mut App) -> Entity<ThreadsView>`
//! `ThreadsView::show_local / show_store / set_remote / set_card_replies / set_fixtures / set_enter_sends`
//! emits `ThreadsEvent::Open { channel, thread_ts }` / `OpenLink(LinkTarget)`
//! / `ExpandThread { channel, thread_ts }` / `Reply { .. }` / `PickEmoji(point)`
//! / `SlashCommand(Invocation)`

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ListAlignment, ListState,
    ParentElement as _, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div, list, px,
};
use slackless_core::api::{MessageContent, ThreadsView as SlackThreads};
use slackless_core::types::{ChannelId, Message, Ts};

use crate::actions::{self, MessageAction};
use crate::blockkit::BlockKitState;
use crate::composer::{self, AlsoSendTarget, Composer, ComposerEvent, PendingAttachment};
use crate::fixtures::Fixtures;
use crate::image_viewer::{self, ImageOrigin, ViewerImage};
use crate::messages::{BodyCache, LinkTarget, MessageSuggestHandler};
use crate::slash::{Invocation, SlashKind};
use crate::threads_cards::{
    ListItemThreadMeta, ThreadCard, ThreadRow, ThreadRowKey, ThreadRowRenderArgs,
    build_thread_rows, list_item_thread_card, participant_summary, remote_cards, render_thread_row,
    sort_cards,
};

/// Filter tabs in the Threads header allowing users to view all followed threads, channel/DM
/// message threads, or Slack List item threads (`F-COLLAB-250`, `F-COLLAB-251`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThreadsFilter {
    #[default]
    All,
    Messages,
    ListItems,
}

pub enum ThreadsEvent {
    /// A card's channel header was clicked: open the conversation with the thread panel on `thread_ts`.
    Open {
        channel: ChannelId,
        thread_ts: Ts,
    },
    /// A list item thread header was clicked: open the parent Slack List on `record_id`.
    OpenListItem {
        list_id: String,
        record_id: String,
    },
    /// A link inside a thread card message (@mention, #channel, URL) was activated.
    OpenLink(LinkTarget),
    /// The user clicked "Show N more replies" on a card: ask the root to load full replies.
    ExpandThread {
        channel: ChannelId,
        thread_ts: Ts,
    },
    /// The user replied; the card already shows the reply locally.
    Reply {
        channel: ChannelId,
        thread_ts: Ts,
        content: MessageContent,
        broadcast: bool,
    },
    /// The user replied with attached files (and optional message text).
    ReplyWithFiles {
        channel: ChannelId,
        thread_ts: Ts,
        content: Option<MessageContent>,
        files: Vec<PendingAttachment>,
    },
    /// A message-level action (reaction, pin, save, edit, delete, image, profile, Block Kit, etc.)
    /// was triggered on a root message or reply inside a thread card.
    MessageAction {
        channel: ChannelId,
        thread_ts: Ts,
        message: Box<Message>,
        action: MessageAction,
    },
    /// An inline edit inside a thread card was saved; the card already reflects the updated text.
    EditMessage {
        channel: ChannelId,
        ts: Ts,
        content: MessageContent,
    },
    /// User explicitly marked one thread card read up to `ts`.
    MarkRead {
        channel: ChannelId,
        thread_ts: Ts,
        ts: Ts,
    },
    /// User explicitly marked all unread thread cards read (`(channel, thread_ts, newest_ts)`).
    MarkAllRead(Vec<(ChannelId, Ts, Ts)>),
    /// The reply composer's emoji button asked for the picker.
    PickEmoji(Point<Pixels>),
    PickGif(Point<Pixels>),
    /// A slash command other than /shrug, which replies here; the root dispatches it.
    SlashCommand(Invocation),
}

/// Overdraw px for `ThreadsView`'s virtualized GPUI `ListState`.
const LIST_OVERDRAW: f32 = 400.;

fn diff_thread_row_keys(old: &[ThreadRowKey], new: &[ThreadRowKey]) -> Vec<(Range<usize>, usize)> {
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

/// Merge `incoming` replies into `existing` by `ts`: updates matching timestamps in place,
/// appends unseen timestamps, and keeps replies sorted oldest first.
fn merge_replies_by_ts(existing: &mut Vec<Message>, incoming: Vec<Message>) {
    for reply in incoming {
        if let Some(slot) = existing.iter_mut().find(|m| m.ts == reply.ts) {
            *slot = reply;
        } else {
            existing.push(reply);
        }
    }
    existing.sort_by(|a, b| a.ts.cmp(&b.ts));
}

pub struct ThreadsView {
    fixtures: Arc<Fixtures>,
    cards: Vec<ThreadCard>,
    /// Precomputed participant subtitle strings parallel to `cards`, refreshed when cards or
    /// fixtures change so `render()` never allocates `HashSet`/`Vec` per card per frame.
    participant_summaries: Vec<SharedString>,
    /// Slack's own list landed; later store derivations must not overwrite it.
    remote: bool,
    /// True on the very first live open before `subscriptions.thread.getView` has answered.
    loading: bool,
    /// The card the shared reply composer is docked to, by identity so that a re-sort or a
    /// refreshed list cannot move it onto another thread (defaults to card 0 when present).
    active: Option<(ChannelId, Ts)>,
    /// Cards whose "Show N more replies" link has been expanded in-place.
    expanded: HashSet<(ChannelId, Ts)>,
    /// Saved-for-later message timestamps synced from `LaterView`.
    saved: HashSet<Ts>,
    /// Active inline message edit `(channel, ts, textarea, enter_subscription)`.
    editing: Option<(ChannelId, Ts, Entity<TextareaState>, Subscription)>,
    /// Filter pills in the Threads header (`All`, `Messages`, `List items`).
    filter: ThreadsFilter,
    /// Unsent per-thread reply drafts keyed by `(channel, thread_ts)`.
    drafts: HashMap<(ChannelId, Ts), String>,
    /// Staged file attachments preserved per thread when switching cards or after a guard-canceled
    /// upload.
    draft_attachments: HashMap<(ChannelId, Ts), Vec<PendingAttachment>>,
    /// Synthetic optimistic reply timestamps appended by `reply()`, keyed by `(channel, thread_ts)`,
    /// so `discard_pending_optimistic` can strip failed sends even on uncached or collapsed cards.
    pending_optimistic: HashMap<(ChannelId, Ts), Vec<Ts>>,
    /// Pre-edit snapshot captured in `save_edit` immediately before `actions::apply_edit`,
    /// consumed by `App::post_change_in` so canceling a secret guard restores the exact original.
    pre_edit_backup: Option<(ChannelId, Ts, Message)>,
    /// `also_send` ("Also send to #channel") flags captured when the docked reply composer submits
    /// files, popped by `App` when handling `ThreadsEvent::ReplyWithFiles`.
    pending_upload_broadcast: VecDeque<bool>,
    /// Virtualized list state backing the flattened thread cards.
    list_state: ListState,
    /// Flattened virtualized rows backing `list_state`.
    rows: Vec<ThreadRow>,
    /// Per-message modeled body cache reused across scroll and hover frames.
    body_cache: RefCell<BodyCache>,
    /// Interactive Block Kit control state for blocks rendered in followed thread cards.
    kit: Entity<BlockKitState>,
    /// Optional Block Kit callback for live `external_select` suggestions in Threads.
    on_block_suggestions: Option<MessageSuggestHandler>,
    /// Optional Block Kit callback for opening the Workflow Details dialog from Threads.
    on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    /// Optional Block Kit callback for hydrating `call` blocks via `calls.info` in Threads.
    on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
    /// Cached quick-reaction list refreshed once per render frame for virtualized rows.
    quick_reactions: Rc<Vec<String>>,
    composer: Entity<Composer>,
    _subscriptions: Vec<Subscription>,
}

/// A card's identity, what the docked reply composer keeps across sorts and refreshes.
fn card_key(card: &ThreadCard) -> (ChannelId, Ts) {
    (card.channel.clone(), card.thread_ts.clone())
}

impl EventEmitter<ThreadsEvent> for ThreadsView {}

impl ThreadsView {
    pub fn new(fixtures: Arc<Fixtures>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let kit = cx.new(|_| BlockKitState::default());
            let composer = Composer::new("Reply...".into(), fixtures.clone(), window, cx);
            composer.update(cx, |composer, cx| composer.set_scheduling(false, cx));
            let subscriptions = vec![
                cx.observe(&kit, |_, _, cx| cx.notify()),
                cx.subscribe(
                    &composer,
                    |this: &mut ThreadsView, _, event: &ComposerEvent, cx| match event {
                        ComposerEvent::Submit(content) => this.reply(content.clone(), cx),
                        ComposerEvent::SubmitWithFiles { content, files } => {
                            if let Some((channel, thread_ts)) = this.active_thread() {
                                let key = (channel.clone(), thread_ts.clone());
                                this.drafts.remove(&key);
                                this.draft_attachments.remove(&key);
                                let broadcast = this
                                    .composer
                                    .update(cx, |composer, cx| composer.take_also_send(cx));
                                this.pending_upload_broadcast.push_back(broadcast);
                                cx.emit(ThreadsEvent::ReplyWithFiles {
                                    channel,
                                    thread_ts,
                                    content: content.clone(),
                                    files: files.clone(),
                                });
                            }
                        }
                        ComposerEvent::OpenEmojiPicker(position) => {
                            cx.emit(ThreadsEvent::PickEmoji(*position));
                        }
                        ComposerEvent::OpenGifPicker(position) => {
                            cx.emit(ThreadsEvent::PickGif(*position));
                        }
                        ComposerEvent::SlashCommand(invocation) => {
                            match invocation.command.map(|command| command.kind) {
                                Some(SlashKind::Shrug) => {
                                    let text = crate::composer::format_shrug(&invocation.args);
                                    let content =
                                        crate::composer::content_of(&text, &this.fixtures);
                                    this.reply(content, cx);
                                }
                                _ => cx.emit(ThreadsEvent::SlashCommand(invocation.clone())),
                            }
                        }
                        // Scheduling is turned off in the reply composer, and a card has no single
                        // "last message" for Up to edit.
                        ComposerEvent::Schedule { .. }
                        | ComposerEvent::ScheduleCustom(_)
                        | ComposerEvent::EditLast
                        | ComposerEvent::Typing
                        | ComposerEvent::Cancel => {}
                    },
                ),
            ];
            ThreadsView {
                fixtures,
                cards: Vec::new(),
                participant_summaries: Vec::new(),
                remote: false,
                loading: false,
                active: None,
                expanded: HashSet::new(),
                saved: HashSet::new(),
                editing: None,
                filter: ThreadsFilter::All,
                drafts: HashMap::new(),
                draft_attachments: HashMap::new(),
                pending_optimistic: HashMap::new(),
                pre_edit_backup: None,
                pending_upload_broadcast: VecDeque::new(),
                list_state: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                rows: Vec::new(),
                body_cache: RefCell::new(BodyCache::default()),
                kit,
                on_block_suggestions: None,
                on_workflow_details: None,
                on_call_refresh: None,
                quick_reactions: Rc::new(Vec::new()),
                composer,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Wire live `blocks.suggestions` / `chat.attachmentSuggestion` fetching for Block Kit
    /// `external_select` elements rendered inside Threads cards.
    pub fn set_block_suggestions_handler(&mut self, handler: MessageSuggestHandler) {
        self.on_block_suggestions = Some(handler);
    }

    /// Deliver fetched `blocks.suggestions` options into Threads' Block Kit state.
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

    /// Wire the Workflow Details dialog callback for workflow buttons and chips in Threads.
    pub fn set_workflow_details_handler(
        &mut self,
        handler: crate::blockkit::WorkflowDetailsHandler,
    ) {
        self.on_workflow_details = Some(handler);
    }

    /// Wire live `calls.info` hydration for `call` blocks rendered inside Threads.
    pub fn set_call_refresh_handler(&mut self, handler: crate::blockkit::CallRefreshHandler) {
        self.on_call_refresh = Some(handler);
    }

    /// Store a hydrated `calls.info` payload in Threads' Block Kit state.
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

    #[cfg(test)]
    pub(crate) fn composer_text_for_test(&self, cx: &App) -> String {
        self.composer.read(cx).text()
    }

    #[cfg(test)]
    pub(crate) fn composer_attachments_for_test(&self, cx: &App) -> Vec<PendingAttachment> {
        self.composer.read(cx).attachments().to_vec()
    }

    #[cfg(test)]
    pub(crate) fn reply_for_test(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        self.reply(content, cx);
    }

    #[cfg(test)]
    pub(crate) fn card_reply_count_for_test(
        &self,
        channel: &ChannelId,
        thread_ts: &Ts,
    ) -> Option<usize> {
        self.cards
            .iter()
            .find(|c| c.channel == *channel && c.thread_ts == *thread_ts)
            .map(|c| c.replies.len())
    }

    #[cfg(test)]
    pub(crate) fn message_in_for_test(
        &self,
        channel: &ChannelId,
        thread_ts: &Ts,
        ts: &Ts,
    ) -> Option<Message> {
        self.message_in(channel, thread_ts, ts).cloned()
    }

    #[cfg(test)]
    pub(crate) fn save_edit_for_test(&mut self, cx: &mut Context<Self>) {
        self.save_edit(cx);
    }

    #[cfg(test)]
    pub(crate) fn set_edit_value_for_test(
        &mut self,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((_, _, input, _)) = &self.editing {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn recompute_participant_summaries(&mut self) {
        self.participant_summaries = self
            .cards
            .iter()
            .map(|card| SharedString::from(participant_summary(&self.fixtures, card)))
            .collect();
    }

    /// Rebuild `rows` from `cards`, `filter`, and `expanded` and synchronize `list_state`
    /// via surgical splices (preserving scroll position) or a full reset when requested.
    fn sync_rows(&mut self, reset_scroll: bool, reuse_rc: bool) {
        let reused: Option<HashMap<(ChannelId, Ts, Ts), Rc<Message>>> = reuse_rc.then(|| {
            self.rows
                .iter()
                .filter_map(|row| match row {
                    ThreadRow::RootMessage {
                        channel,
                        thread_ts,
                        message,
                        ..
                    }
                    | ThreadRow::ReplyMessage {
                        channel,
                        thread_ts,
                        message,
                        ..
                    } => Some((
                        (channel.clone(), thread_ts.clone(), message.ts.clone()),
                        Rc::clone(message),
                    )),
                    _ => None,
                })
                .collect()
        });
        let new_rows = build_thread_rows(&self.cards, self.filter, &self.expanded, reused.as_ref());
        if reset_scroll || self.rows.len() != self.list_state.item_count() {
            self.rows = new_rows;
            self.list_state.reset(self.rows.len());
            return;
        }
        let old_keys: Vec<ThreadRowKey> = self.rows.iter().map(ThreadRow::key).collect();
        let new_keys: Vec<ThreadRowKey> = new_rows.iter().map(ThreadRow::key).collect();
        let splices = diff_thread_row_keys(&old_keys, &new_keys);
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
        let count = self.list_state.item_count();
        for (ix, row) in self.rows.iter_mut().enumerate() {
            match row {
                ThreadRow::RootMessage {
                    channel: ch,
                    message,
                    ..
                }
                | ThreadRow::ReplyMessage {
                    channel: ch,
                    message,
                    ..
                } if ch == channel && message.ts == *ts => {
                    *message = Rc::new(updated.clone());
                    if ix < count {
                        self.list_state.remeasure_items(ix..ix + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn remeasure_message(&self, channel: &ChannelId, ts: &Ts) {
        let count = self.list_state.item_count();
        for (ix, row) in self.rows.iter().enumerate() {
            let matches = match row {
                ThreadRow::RootMessage {
                    channel: ch,
                    message,
                    ..
                }
                | ThreadRow::ReplyMessage {
                    channel: ch,
                    message,
                    ..
                } => ch == channel && message.ts == *ts,
                _ => false,
            };
            if matches && ix < count {
                self.list_state.remeasure_items(ix..ix + 1);
            }
        }
    }

    fn remeasure_footer(&self, key: &(ChannelId, Ts)) {
        let count = self.list_state.item_count();
        if let Some(ix) = self.rows.iter().position(|row| {
            matches!(
                row,
                ThreadRow::ReplyFooter {
                    channel,
                    thread_ts,
                    ..
                } if *channel == key.0 && *thread_ts == key.1
            )
        }) && ix < count
        {
            self.list_state.remeasure_items(ix..ix + 1);
        }
    }

    fn render_list_row(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        if let ThreadRow::RootMessage { message, .. } | ThreadRow::ReplyMessage { message, .. } =
            &row
            && crate::blockkit::needs_prepare_inputs(message)
        {
            crate::blockkit::prepare_inputs(&self.kit, message, window, cx);
        }
        let editing = self
            .editing
            .as_ref()
            .map(|(ch, ts, input, _)| (ch, ts, input));
        render_thread_row(
            ThreadRowRenderArgs {
                fixtures: &self.fixtures,
                body_cache: &self.body_cache,
                kit: &self.kit,
                on_block_suggestions: self.on_block_suggestions.as_ref(),
                on_workflow_details: self.on_workflow_details.as_ref(),
                on_call_refresh: self.on_call_refresh.as_ref(),
                cards: &self.cards,
                participant_summaries: &self.participant_summaries,
                row: &row,
                active: self.active.as_ref(),
                saved_set: &self.saved,
                quick_reactions: &self.quick_reactions,
                editing,
                composer: &self.composer,
            },
            cx,
        )
    }

    fn sync_also_send(&self, cx: &mut Context<Self>) {
        let target = self
            .active_card()
            .filter(|card| card.list_item.is_none())
            .and_then(|card| AlsoSendTarget::for_channel(&self.fixtures, &card.channel));
        self.composer
            .update(cx, |composer, cx| composer.set_also_send(target, cx));
    }

    /// The card the reply composer is docked to, if it is still listed.
    fn active_card(&self) -> Option<&ThreadCard> {
        let (channel, thread_ts) = self.active.as_ref()?;
        self.cards
            .iter()
            .find(|card| &card.channel == channel && &card.thread_ts == thread_ts)
    }

    /// Un-dock the reply composer when its card left the list (the draft stays in the composer)
    /// rather than hand the reply to whichever card took its place.
    fn retain_active(&mut self) {
        if self.active.is_some() && self.active_card().is_none() {
            self.active = None;
        }
    }

    /// Show `cards` (the fixture derivation) and drop any earlier remote list; call when the
    /// view opens in fixture mode.
    pub fn show_local(&mut self, cards: Vec<ThreadCard>, cx: &mut Context<Self>) {
        self.remote = false;
        self.loading = false;
        self.cards = cards;
        self.pending_optimistic.clear();
        self.pre_edit_backup = None;
        self.recompute_participant_summaries();
        self.expanded.clear();
        self.active = self.cards.first().map(card_key);
        self.sync_rows(true, false);
        self.sync_also_send(cx);
        cx.notify();
    }

    /// Live mode open: keep already-fetched remote cards on screen while refreshing silently in
    /// the background (zero flash). Before the first remote response arrives, show a loading
    /// state rather than flashing an empty view or stale store-derived cards.
    pub fn begin_remote_load(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        if !self.fixtures.shares_data(&fixtures) {
            self.body_cache.borrow_mut().clear();
        }
        self.fixtures = fixtures;
        self.recompute_participant_summaries();
        if !self.remote {
            self.loading = true;
        }
        self.sync_also_send(cx);
        cx.notify();
    }

    /// Drop cached threads when switching to another workspace.
    pub fn clear_for_workspace(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures.clone();
        self.remote = false;
        self.loading = false;
        self.cards.clear();
        self.participant_summaries.clear();
        self.expanded.clear();
        self.saved.clear();
        self.editing = None;
        self.filter = ThreadsFilter::All;
        self.active = None;
        self.drafts.clear();
        self.draft_attachments.clear();
        self.pending_optimistic.clear();
        self.pre_edit_backup = None;
        self.pending_upload_broadcast.clear();
        self.body_cache.borrow_mut().clear();
        self.kit.update(cx, |kit, cx| {
            *kit = BlockKitState::default();
            cx.notify();
        });
        self.sync_rows(true, false);
        self.composer.update(cx, |composer, cx| {
            composer.set_fixtures(fixtures, cx);
            composer.load_draft("", cx);
        });
        self.sync_also_send(cx);
        cx.notify();
    }

    /// Switch the header filter (`All` / `Messages` / `List items`).
    pub fn set_filter(&mut self, filter: ThreadsFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.sync_rows(true, true);
            cx.notify();
        }
    }

    /// Merge or insert a Slack List item comment thread fetched via `lists.getThreadsForRecord`
    /// (`F-COLLAB-250`, `F-COLLAB-251`) so it appears cleanly alongside message threads.
    pub fn upsert_list_item_thread(
        &mut self,
        meta: ListItemThreadMeta,
        messages: Vec<Message>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(card) = list_item_thread_card(meta, messages) else {
            return false;
        };
        let first_card = self.cards.is_empty();
        if let Some(existing) = self.cards.iter_mut().find(|c| {
            c.list_item.as_ref().is_some_and(|m| {
                card.list_item
                    .as_ref()
                    .is_some_and(|n| m.list_id == n.list_id && m.record_id == n.record_id)
            })
        }) {
            *existing = card;
        } else {
            self.cards.push(card);
        }
        sort_cards(&mut self.cards);
        self.recompute_participant_summaries();
        if first_card {
            self.active = self.cards.first().map(card_key);
        } else {
            self.retain_active();
        }
        self.sync_rows(first_card, false);
        self.sync_also_send(cx);
        cx.notify();
        true
    }

    /// Replace the set of saved-for-later message timestamps (synced from `LaterView`).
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

    /// Update a single message's saved marker.
    pub fn set_saved(&mut self, ts: &Ts, saved: bool, cx: &mut Context<Self>) {
        let changed = if saved {
            self.saved.insert(ts.clone())
        } else {
            self.saved.remove(ts)
        };
        if changed {
            let count = self.list_state.item_count();
            for (ix, row) in self.rows.iter().enumerate() {
                let matches = match row {
                    ThreadRow::RootMessage { message, .. }
                    | ThreadRow::ReplyMessage { message, .. } => message.ts == *ts,
                    _ => false,
                };
                if matches && ix < count {
                    self.list_state.remeasure_items(ix..ix + 1);
                }
            }
            cx.notify();
        }
    }

    fn find_message_mut(&mut self, channel: &ChannelId, ts: &Ts) -> Option<&mut Message> {
        for card in &mut self.cards {
            if card.channel != *channel {
                continue;
            }
            if card.root.ts == *ts {
                return Some(&mut card.root);
            }
            if let Some(reply) = card.replies.iter_mut().find(|m| m.ts == *ts) {
                return Some(reply);
            }
        }
        None
    }

    /// Toggle a reaction on a thread root or reply; returns `Some(added)` when the message exists.
    pub fn toggle_reaction(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let me = self.fixtures.self_user.clone();
        let msg = self.find_message_mut(channel, ts)?;
        let add = actions::toggle_reaction(msg, &me, name);
        let updated = msg.clone();
        self.refresh_message_row(channel, ts, &updated);
        cx.notify();
        Some(add)
    }

    /// Add a reaction on a thread root or reply if not already reacted by the signed-in user.
    pub fn add_reaction(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        name: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let me = self.fixtures.self_user.clone();
        let Some(msg) = self.find_message_mut(channel, ts) else {
            return false;
        };
        if actions::add_reaction(msg, &me, name) {
            let updated = msg.clone();
            self.refresh_message_row(channel, ts, &updated);
            cx.notify();
            true
        } else {
            false
        }
    }

    /// Toggle a message's pinned state in its channel; returns `Some(pinned)` if found.
    pub fn toggle_pin(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let msg = self.find_message_mut(channel, ts)?;
        let pinned = actions::toggle_pin(msg, channel);
        let updated = msg.clone();
        self.refresh_message_row(channel, ts, &updated);
        cx.notify();
        Some(pinned)
    }

    /// Remove a deleted or dismissed message from its thread card.
    pub fn remove_message(&mut self, channel: &ChannelId, ts: &Ts, cx: &mut Context<Self>) {
        let mut changed = false;
        if let Some(card_ix) = self
            .cards
            .iter()
            .position(|c| c.channel == *channel && c.root.ts == *ts)
        {
            let removed = self.cards.remove(card_ix);
            let removed_key = (removed.channel, removed.thread_ts);
            let was_active = self.active.is_some();
            self.drafts.remove(&removed_key);
            self.draft_attachments.remove(&removed_key);
            self.pending_optimistic.remove(&removed_key);
            self.expanded.remove(&removed_key);
            self.retain_active();
            if was_active && self.active.is_none() {
                self.composer.update(cx, |c, cx| c.load_draft("", cx));
            }
            changed = true;
        } else {
            for card in &mut self.cards {
                if card.channel != *channel {
                    continue;
                }
                let before = card.replies.len();
                card.replies.retain(|m| m.ts != *ts);
                if card.replies.len() < before {
                    card.reply_total = card.reply_total.saturating_sub(1);
                    let key = (card.channel.clone(), card.thread_ts.clone());
                    if let Some(tss) = self.pending_optimistic.get_mut(&key) {
                        tss.retain(|t| t != ts);
                        if tss.is_empty() {
                            self.pending_optimistic.remove(&key);
                        }
                    }
                    changed = true;
                }
            }
        }
        if self
            .editing
            .as_ref()
            .is_some_and(|(ch, edit_ts, _, _)| ch == channel && edit_ts == ts)
        {
            self.editing = None;
            changed = true;
        }
        if changed {
            self.recompute_participant_summaries();
            self.sync_rows(false, true);
            self.sync_also_send(cx);
            cx.notify();
        }
    }

    /// Begin inline editing of `message` inside its thread card.
    pub fn start_edit(
        &mut self,
        channel: ChannelId,
        message: &Message,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((prev_ch, prev_ts, _, _)) = self.editing.take() {
            self.remeasure_message(&prev_ch, &prev_ts);
        }
        // Seed with the editable draft representation (`Doc::to_draft()`), preserving underlines
        // (`<u>...</u>`) and structured mentions/channels/emoji for `save_edit`'s `content_of`.
        let initial = crate::editor::from_rich_text(&message.blocks, &*self.fixtures)
            .map(|doc| doc.to_draft())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| message.text.clone());
        let enter_sends = crate::preferences::enter_sends_pref(cx);
        let input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .placeholder("Edit message…")
                .auto_grow(1, 6)
                .submit_on_enter(enter_sends);
            state.set_value(initial, window, cx);
            state
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { secondary, shift } = event {
                    let enter_sends = crate::preferences::enter_sends_pref(cx);
                    if *secondary || (enter_sends && !*shift) {
                        this.save_edit(cx);
                    }
                }
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        let ts = message.ts.clone();
        self.editing = Some((channel.clone(), ts.clone(), input, sub));
        self.remeasure_message(&channel, &ts);
        cx.notify();
    }

    /// Commit the active inline edit and emit [`ThreadsEvent::EditMessage`].
    pub(super) fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some((channel, ts, input, _sub)) = self.editing.take() else {
            return;
        };
        let text = input.read(cx).value().trim().to_owned();
        if text.is_empty() {
            self.remeasure_message(&channel, &ts);
            cx.notify();
            return;
        }
        let content = composer::content_of(&text, &self.fixtures);
        let me = self.fixtures.self_user.clone();
        if let Some(msg) = self.find_message_mut(&channel, &ts) {
            let previous = msg.clone();
            actions::apply_edit(msg, &me, content.clone());
            let updated = msg.clone();
            self.pre_edit_backup = Some((channel.clone(), ts.clone(), previous));
            self.refresh_message_row(&channel, &ts, &updated);
        } else {
            self.remeasure_message(&channel, &ts);
        }
        cx.emit(ThreadsEvent::EditMessage {
            channel,
            ts,
            content,
        });
        cx.notify();
    }

    /// Consume the pre-edit snapshot captured in `save_edit` for `(channel, ts)`.
    pub fn take_pre_edit(&mut self, channel: &ChannelId, ts: &Ts) -> Option<Message> {
        if self
            .pre_edit_backup
            .as_ref()
            .is_some_and(|(ch, msg_ts, _)| ch == channel && msg_ts == ts)
        {
            self.pre_edit_backup.take().map(|(_, _, msg)| msg)
        } else {
            None
        }
    }

    /// Restore a message in-place inside its thread card after canceling an inline edit
    /// confirmation dialog.
    pub fn restore_message(
        &mut self,
        channel: &ChannelId,
        message: Message,
        cx: &mut Context<Self>,
    ) {
        let ts = message.ts.clone();
        if let Some(slot) = self.find_message_mut(channel, &ts) {
            *slot = message.clone();
            self.refresh_message_row(channel, &ts, &message);
            cx.notify();
        }
    }

    /// Cancel any active inline edit.
    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if let Some((channel, ts, _, _)) = self.editing.take() {
            self.remeasure_message(&channel, &ts);
            cx.notify();
        }
    }

    /// Save the active card's unsent draft text and staged attachments before moving the shared
    /// composer elsewhere.
    fn save_active_draft(&mut self, cx: &Context<Self>) {
        let Some(prev) = self.active.clone() else {
            return;
        };
        let text = self.composer.read(cx).text();
        if text.trim().is_empty() {
            self.drafts.remove(&prev);
        } else {
            self.drafts.insert(prev.clone(), text);
        }
        let attachments = self.composer.read(cx).attachments().to_vec();
        if attachments.is_empty() {
            self.draft_attachments.remove(&prev);
        } else {
            self.draft_attachments.insert(prev, attachments);
        }
    }

    /// Dock and focus the reply composer on the card for `(channel, thread_ts)`.
    pub fn activate_thread(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self
            .cards
            .iter()
            .find(|c| c.channel == *channel && c.thread_ts == *thread_ts)
            .map(card_key)
        else {
            return;
        };
        if self.active.as_ref() != Some(&key) {
            self.save_active_draft(cx);
            let prev = self.active.clone();
            let next_draft = self.drafts.get(&key).cloned().unwrap_or_default();
            let next_files = self.draft_attachments.remove(&key).unwrap_or_default();
            self.composer.update(cx, |composer, cx| {
                composer.load_draft(&next_draft, cx);
                if !next_files.is_empty() {
                    composer.restore_attachments(next_files, cx);
                }
            });
            self.active = Some(key.clone());
            if let Some(prev_key) = prev {
                self.remeasure_footer(&prev_key);
            }
            self.remeasure_footer(&key);
            self.sync_also_send(cx);
        }
        self.composer
            .update(cx, |composer, cx| composer.focus_input(window, cx));
        if let Some(ix) = self.rows.iter().position(|row| {
            matches!(
                row,
                ThreadRow::ReplyFooter {
                    channel: ch,
                    thread_ts: ts,
                    ..
                } if ch == channel && ts == thread_ts
            )
        }) && ix < self.list_state.item_count()
        {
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

    /// Collect all images across a thread card (root + replies) and locate `(ts, origin)`.
    pub fn card_images(
        &self,
        channel: &ChannelId,
        thread_ts: &Ts,
        ts: &Ts,
        origin: &ImageOrigin,
    ) -> Option<(Rc<Vec<ViewerImage>>, usize)> {
        let card = self
            .cards
            .iter()
            .find(|c| c.channel == *channel && c.thread_ts == *thread_ts)?;
        image_viewer::collect_viewer_images(
            &self.fixtures,
            std::iter::once(&card.root).chain(&card.replies),
            ts,
            origin,
        )
    }

    /// Show `cards` (the store derivation fallback) unless Slack's own list already landed.
    pub fn show_store(&mut self, cards: Vec<ThreadCard>, cx: &mut Context<Self>) {
        if self.remote {
            return;
        }
        self.loading = false;
        self.cards = cards;
        self.pending_optimistic.clear();
        self.pre_edit_backup = None;
        self.recompute_participant_summaries();
        self.active = self.cards.first().map(card_key);
        self.sync_rows(true, false);
        self.sync_also_send(cx);
        cx.notify();
    }

    /// Replace the cards with Slack's own followed threads (`subscriptions.thread.getView`),
    /// preserving any list item comment threads fetched via `lists.getThreadsForRecord` that
    /// Slack's subscription endpoint did not include directly, and preserving already-loaded
    /// replies on expanded cards.
    pub fn set_remote(&mut self, view: SlackThreads, cx: &mut Context<Self>) {
        self.remote = true;
        self.loading = false;
        let first_show = self.cards.is_empty();
        let mut prev_expanded_replies: HashMap<(ChannelId, Ts), Vec<Message>> = self
            .cards
            .iter()
            .filter(|c| {
                self.expanded
                    .contains(&(c.channel.clone(), c.thread_ts.clone()))
            })
            .map(|c| {
                let key = card_key(c);
                let replies = match self.pending_optimistic.get(&key) {
                    Some(opt_tss) => c
                        .replies
                        .iter()
                        .filter(|m| !opt_tss.contains(&m.ts))
                        .cloned()
                        .collect(),
                    None => c.replies.clone(),
                };
                (key, replies)
            })
            .collect();
        self.pending_optimistic.clear();
        let preserved_list_cards: Vec<ThreadCard> = self
            .cards
            .iter()
            .filter(|c| c.list_item.is_some())
            .cloned()
            .collect();
        let mut next = remote_cards(view);
        for card in preserved_list_cards {
            let dup = card.list_item.as_ref().is_some_and(|meta| {
                next.iter().any(|c| {
                    c.list_item
                        .as_ref()
                        .is_some_and(|m| m.list_id == meta.list_id && m.record_id == meta.record_id)
                })
            });
            if !dup {
                next.push(card);
            }
        }
        for card in &mut next {
            let key = card_key(card);
            if !self.expanded.contains(&key) {
                continue;
            }
            let incoming_len = card.replies.len();
            let mut preserved_extra = false;
            if let Some(prev_replies) = prev_expanded_replies.remove(&key)
                && !prev_replies.is_empty()
            {
                let mut merged = prev_replies;
                merge_replies_by_ts(&mut merged, std::mem::take(&mut card.replies));
                preserved_extra = merged.len() > incoming_len;
                card.replies = merged;
                card.reply_total = card
                    .reply_total
                    .max(u32::try_from(card.replies.len()).unwrap_or(u32::MAX));
            }
            if (card.replies.len() as u32) < card.reply_total && !preserved_extra {
                self.expanded.remove(&key);
            }
        }
        sort_cards(&mut next);
        self.cards = next;
        self.expanded.retain(|(ch, ts)| {
            self.cards
                .iter()
                .any(|c| c.channel == *ch && c.thread_ts == *ts)
        });
        self.recompute_participant_summaries();
        if first_show {
            self.active = self.cards.first().map(card_key);
        } else {
            self.retain_active();
        }
        self.sync_rows(first_show, false);
        self.sync_also_send(cx);
        cx.notify();
    }

    /// Fill an expanded card with its full replies (fetched from the store or Slack).
    pub fn set_card_replies(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        replies: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        if let Some((ix, card)) = self
            .cards
            .iter_mut()
            .enumerate()
            .find(|(_, c)| &c.channel == channel && &c.thread_ts == thread_ts)
            && !replies.is_empty()
        {
            card.reply_total = card.reply_total.max(replies.len() as u32);
            card.replies = replies;
            self.pending_optimistic
                .remove(&(channel.clone(), thread_ts.clone()));
            let summary = SharedString::from(participant_summary(&self.fixtures, card));
            if let Some(slot) = self.participant_summaries.get_mut(ix) {
                *slot = summary;
            }
            self.sync_rows(false, false);
            cx.notify();
        }
    }

    /// Refresh a thread card (collapsed or expanded) from the local SQLite store after a
    /// `StoreChanged` event (live replies, edits, reactions, or deletions).
    pub fn update_card_from_store(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        root: Option<Message>,
        replies: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        let is_expanded = self.expanded.contains(&key);
        let Some((ix, card)) = self
            .cards
            .iter_mut()
            .enumerate()
            .find(|(_, c)| &c.channel == channel && &c.thread_ts == thread_ts)
        else {
            return;
        };
        if root.is_none() && replies.is_empty() {
            return;
        }
        let mut changed = false;
        if !replies.is_empty()
            && let Some(pending_list) = self.pending_optimistic.get_mut(&key)
        {
            let self_user = &self.fixtures.self_user;
            let pending_set: HashSet<Ts> = pending_list.iter().cloned().collect();
            let preexisting_ts: HashSet<Ts> = card
                .replies
                .iter()
                .filter(|m| !pending_set.contains(&m.ts))
                .map(|m| m.ts.clone())
                .collect();
            let mut matched_incoming: HashSet<usize> = HashSet::new();
            let mut confirmed_opt: HashSet<Ts> = HashSet::new();
            pending_list.retain(|opt_ts| {
                let Some(opt_msg) = card.replies.iter().find(|m| m.ts == *opt_ts) else {
                    return false;
                };
                let matched_ix = replies.iter().enumerate().position(|(r_ix, incoming)| {
                    if matched_incoming.contains(&r_ix) {
                        return false;
                    }
                    if incoming.ts == *opt_ts {
                        return true;
                    }
                    if incoming.user.as_ref() != Some(self_user)
                        || preexisting_ts.contains(&incoming.ts)
                    {
                        return false;
                    }
                    incoming.text == opt_msg.text
                        || slackless_core::domain::mrkdwn::mrkdwn_to_plain(&incoming.text)
                            == slackless_core::domain::mrkdwn::mrkdwn_to_plain(&opt_msg.text)
                });
                if let Some(r_ix) = matched_ix {
                    matched_incoming.insert(r_ix);
                    confirmed_opt.insert(opt_ts.clone());
                    false
                } else {
                    true
                }
            });
            if pending_list.is_empty() {
                self.pending_optimistic.remove(&key);
            }
            if !confirmed_opt.is_empty() {
                let before = card.replies.len();
                card.replies.retain(|m| !confirmed_opt.contains(&m.ts));
                let removed = before.saturating_sub(card.replies.len()) as u32;
                card.reply_total = card.reply_total.saturating_sub(removed);
                changed = true;
            }
        }
        let prev_visible_replies = card.replies.len() as u32;
        let prev_total = card.reply_total;
        let root_rc = root.as_ref().and_then(|r| r.reply_count);
        let authoritative_deletion =
            root_rc.is_some_and(|rc| rc == 0 || (rc < prev_total && (replies.len() as u32) <= rc));
        if let Some(mut next_root) = root {
            if next_root.last_read.is_none() {
                next_root.last_read = card.root.last_read.clone();
            }
            if is_expanded {
                if authoritative_deletion {
                    card.reply_total = root_rc
                        .map(|rc| rc.max(replies.len() as u32))
                        .unwrap_or(replies.len() as u32);
                } else {
                    card.reply_total = prev_total
                        .max(replies.len() as u32)
                        .max(root_rc.unwrap_or(0));
                }
            } else if replies.is_empty() {
                if root_rc == Some(0)
                    || (root_rc.is_none() && card.reply_total <= prev_visible_replies)
                {
                    card.reply_total = 0;
                } else if let Some(rc) = root_rc {
                    card.reply_total = card.reply_total.max(rc);
                }
            } else if authoritative_deletion {
                card.reply_total = root_rc
                    .map(|rc| rc.max(replies.len() as u32))
                    .unwrap_or(replies.len() as u32);
            } else {
                card.reply_total = card
                    .reply_total
                    .max(replies.len() as u32)
                    .max(root_rc.unwrap_or(0));
            }
            card.root = next_root;
            changed = true;
        } else if is_expanded {
            card.reply_total = prev_total.max(replies.len() as u32);
        } else {
            card.reply_total = card.reply_total.max(replies.len() as u32);
        }

        if card.reply_total == 0 {
            self.pending_optimistic.remove(&key);
            if !card.replies.is_empty() {
                card.replies.clear();
                changed = true;
            }
        } else if !replies.is_empty() {
            let complete_deletion =
                authoritative_deletion && root_rc.is_some_and(|rc| (replies.len() as u32) >= rc);
            let should_merge = !complete_deletion
                && (!is_expanded
                    || (replies.len() < card.replies.len() && !authoritative_deletion));
            if should_merge {
                merge_replies_by_ts(&mut card.replies, replies);
            } else {
                card.replies = replies;
                if let Some(tss) = self.pending_optimistic.get_mut(&key) {
                    tss.retain(|t| card.replies.iter().any(|m| m.ts == *t));
                    if tss.is_empty() {
                        self.pending_optimistic.remove(&key);
                    }
                }
            }
            card.reply_total = card
                .reply_total
                .max(u32::try_from(card.replies.len()).unwrap_or(u32::MAX));
            changed = true;
        } else if is_expanded && authoritative_deletion && !card.replies.is_empty() {
            self.pending_optimistic.remove(&key);
            card.replies.clear();
            changed = true;
        }

        if changed {
            let summary = SharedString::from(participant_summary(&self.fixtures, card));
            if let Some(slot) = self.participant_summaries.get_mut(ix) {
                *slot = summary;
            }
            self.sync_rows(false, false);
            cx.notify();
        }
    }

    /// Live refresh: keep the cards, draw them from `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures.clone();
        self.body_cache.borrow_mut().clear();
        self.recompute_participant_summaries();
        self.composer
            .update(cx, |composer, cx| composer.set_fixtures(fixtures, cx));
        self.sync_also_send(cx);
        let count = self.list_state.item_count();
        if count > 0 {
            self.list_state.remeasure_items(0..count);
        }
        cx.notify();
    }

    /// Forward the Enter-to-send preference to the reply composer.
    pub fn set_enter_sends(&mut self, enter_sends: bool, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.set_enter_sends(enter_sends, cx));
    }

    /// Insert an emoji pick into the reply composer.
    pub fn insert_emoji(
        &mut self,
        choice: &crate::emoji::EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |composer, cx| composer.insert_emoji(choice, window, cx));
    }

    /// Stage a GIF pick inside the reply composer.
    pub fn stage_gif(
        &mut self,
        gif: slackless_core::api::GifItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer
            .update(cx, |composer, cx| composer.stage_gif(gif, window, cx));
    }

    /// The thread the reply composer is docked to, where a slash command typed there runs.
    pub fn active_thread(&self) -> Option<(ChannelId, Ts)> {
        self.active_card()
            .map(|card| (card.channel.clone(), card.thread_ts.clone()))
    }

    fn reply(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        let Some((channel, thread_ts)) = self.active.clone() else {
            return;
        };
        let key = (channel.clone(), thread_ts.clone());
        self.drafts.remove(&key);
        let Some((card_ix, card)) = self
            .cards
            .iter_mut()
            .enumerate()
            .find(|(_, card)| card.channel == channel && card.thread_ts == thread_ts)
        else {
            return;
        };
        let broadcast = self
            .composer
            .update(cx, |composer, cx| composer.take_also_send(cx));
        // The local echo shows the same blocks the reply posts with.
        let mut message =
            self.fixtures
                .local_message(&channel, content.text.clone(), Some(thread_ts.clone()));
        message.blocks = content.blocks.clone();
        message.attachments = content.attachments.clone();
        let optimistic_ts = message.ts.clone();
        card.root.latest_reply = Some(optimistic_ts.clone());
        card.replies.push(message);
        card.reply_total += 1;
        card.unread = 0;
        card.last_read = None;
        self.pending_optimistic
            .entry(key)
            .or_default()
            .push(optimistic_ts);
        let summary = SharedString::from(participant_summary(&self.fixtures, card));
        if let Some(slot) = self.participant_summaries.get_mut(card_ix) {
            *slot = summary;
        }
        self.sync_rows(false, true);
        cx.emit(ThreadsEvent::Reply {
            channel,
            thread_ts,
            content,
            broadcast,
        });
        cx.notify();
    }

    /// Pop the `broadcast` ("Also send to #channel") flag captured when the docked reply composer
    /// submitted files.
    pub fn take_pending_upload_broadcast(&mut self) -> bool {
        self.pending_upload_broadcast.pop_front().unwrap_or(false)
    }

    /// Undo an optimistic reply on `(channel, thread_ts)` and put `text` back in the composer (or
    /// saved per-thread draft if another card is active) when a send guard (secret warning or
    /// `@channel` confirmation) was cancelled.
    pub fn rollback_pending_reply(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        let me = self.fixtures.self_user.clone();
        let mut changed = false;
        if let Some((card_ix, card)) = self
            .cards
            .iter_mut()
            .enumerate()
            .find(|(_, card)| card.channel == *channel && card.thread_ts == *thread_ts)
        {
            let opt_pos = self
                .pending_optimistic
                .get(&key)
                .and_then(|tss| {
                    tss.iter().rev().find_map(|opt_ts| {
                        card.replies
                            .iter()
                            .rposition(|m| m.ts == *opt_ts && m.text == text)
                    })
                })
                .or_else(|| {
                    card.replies
                        .iter()
                        .rposition(|m| m.user.as_ref() == Some(&me) && m.text == text)
                });
            if let Some(pos) = opt_pos {
                let removed = card.replies.remove(pos);
                card.reply_total = card.reply_total.saturating_sub(1);
                if card.root.latest_reply.as_ref() == Some(&removed.ts) {
                    card.root.latest_reply = card.replies.last().map(|m| m.ts.clone());
                }
                if let Some(tss) = self.pending_optimistic.get_mut(&key) {
                    tss.retain(|t| *t != removed.ts);
                    if tss.is_empty() {
                        self.pending_optimistic.remove(&key);
                    }
                }
                let summary = SharedString::from(participant_summary(&self.fixtures, card));
                if let Some(slot) = self.participant_summaries.get_mut(card_ix) {
                    *slot = summary;
                }
                self.sync_rows(false, true);
                changed = true;
            }
        }
        if !text.trim().is_empty() {
            self.drafts.insert(key.clone(), text.to_owned());
        } else {
            self.drafts.remove(&key);
        }
        if self.active.as_ref() == Some(&key) {
            self.composer
                .update(cx, |composer, cx| composer.load_draft(text, cx));
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Immediately strip all synthetic optimistic replies appended by `reply()` across every card
    /// (including uncached or collapsed cards) when `chat.postMessage` fails permanently.
    pub fn discard_pending_optimistic(&mut self, cx: &mut Context<Self>) {
        if self.pending_optimistic.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_optimistic);
        let mut changed = false;
        for (ix, card) in self.cards.iter_mut().enumerate() {
            let key = (card.channel.clone(), card.thread_ts.clone());
            let Some(opt_ts_list) = pending.get(&key) else {
                continue;
            };
            let before = card.replies.len();
            card.replies.retain(|m| !opt_ts_list.contains(&m.ts));
            let removed = before.saturating_sub(card.replies.len());
            if removed > 0 {
                card.reply_total = card.reply_total.saturating_sub(removed as u32);
                if card
                    .root
                    .latest_reply
                    .as_ref()
                    .is_some_and(|latest| opt_ts_list.contains(latest))
                {
                    card.root.latest_reply = card.replies.last().map(|m| m.ts.clone());
                }
                let summary = SharedString::from(participant_summary(&self.fixtures, card));
                if let Some(slot) = self.participant_summaries.get_mut(ix) {
                    *slot = summary;
                }
                changed = true;
            }
        }
        if changed {
            self.sync_rows(false, true);
            cx.notify();
        }
    }

    /// Restore staged file attachments back into `(channel, thread_ts)`'s reply composer (or its
    /// saved per-thread attachments if another card is active) after a canceled send guard during
    /// a thread file upload.
    pub fn restore_reply_attachments(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        files: Vec<PendingAttachment>,
        cx: &mut Context<Self>,
    ) {
        if files.is_empty() {
            return;
        }
        let key = (channel.clone(), thread_ts.clone());
        if self.active.as_ref() == Some(&key) {
            self.composer.update(cx, |composer, cx| {
                composer.restore_attachments(files, cx);
            });
            cx.notify();
        } else {
            self.draft_attachments.insert(key, files);
        }
    }

    /// The message `ts` of the thread `(channel, thread_ts)` this view shows: its root, or
    /// a reply it holds.
    pub(super) fn message_in(
        &self,
        channel: &ChannelId,
        thread_ts: &Ts,
        ts: &Ts,
    ) -> Option<&Message> {
        let card = self
            .cards
            .iter()
            .find(|card| &card.channel == channel && &card.thread_ts == thread_ts)?;
        if &card.root.ts == ts {
            Some(&card.root)
        } else {
            card.replies.iter().find(|reply| &reply.ts == ts)
        }
    }

    /// All message-thread root timestamps currently shown for `channel` (both collapsed and
    /// expanded), for live store refreshes.
    pub fn cards_in(&self, channel: &ChannelId) -> Vec<Ts> {
        self.cards
            .iter()
            .filter(|card| &card.channel == channel && card.list_item.is_none())
            .map(|card| card.thread_ts.clone())
            .collect()
    }

    /// All message-thread `(channel, thread_ts)` cards currently shown, for rolling back
    /// optimistic mutations from SQLite on permanent API errors.
    pub fn all_message_cards(&self) -> Vec<(ChannelId, Ts)> {
        self.cards
            .iter()
            .filter(|card| card.list_item.is_none())
            .map(|card| (card.channel.clone(), card.thread_ts.clone()))
            .collect()
    }

    /// Expanded `(channel, thread_ts)` pairs matching `channel`, for live store refreshes.
    #[cfg(test)]
    pub fn expanded_in(&self, channel: &ChannelId) -> Vec<Ts> {
        self.expanded
            .iter()
            .filter(|(ch, _)| ch == channel)
            .map(|(_, ts)| ts.clone())
            .collect()
    }

    /// Expand hidden replies on `(channel, thread_ts)` in-place.
    pub(super) fn expand(&mut self, channel: ChannelId, thread_ts: Ts, cx: &mut Context<Self>) {
        self.expanded.insert((channel.clone(), thread_ts.clone()));
        self.sync_rows(false, true);
        cx.emit(ThreadsEvent::ExpandThread { channel, thread_ts });
        cx.notify();
    }

    /// True once Slack's `subscriptions.thread.getView` list has been loaded for this workspace.
    pub fn is_remote(&self) -> bool {
        self.remote
    }

    /// True if any displayed thread card still has unread replies.
    pub fn has_unreads(&self) -> bool {
        self.cards.iter().any(|c| c.unread > 0)
    }

    /// True if the specific thread card currently shows unread replies.
    pub fn is_thread_unread(&self, channel: &ChannelId, thread_ts: &Ts) -> bool {
        self.cards
            .iter()
            .any(|c| c.channel == *channel && c.thread_ts == *thread_ts && c.unread > 0)
    }

    /// `(channel, thread_ts, newest_ts)` for every card currently carrying unread replies.
    #[cfg(test)]
    pub fn unread_targets(&self) -> Vec<(ChannelId, Ts, Ts)> {
        self.cards
            .iter()
            .filter(|c| c.unread > 0)
            .map(|c| (c.channel.clone(), c.thread_ts.clone(), c.newest_ts()))
            .collect()
    }

    /// The read cursor immediately before `ts` inside `(channel, thread_ts)` (for "Mark unread").
    pub fn cursor_before(&self, channel: &ChannelId, thread_ts: &Ts, ts: &Ts) -> Ts {
        self.cards
            .iter()
            .find(|c| c.channel == *channel && c.thread_ts == *thread_ts)
            .map(|c| c.cursor_before(ts))
            .unwrap_or_else(|| crate::threads_cards::ts_just_before(ts))
    }

    /// Apply a thread read cursor (`last_read`) to `(channel, thread_ts)`: clears `unread` when
    /// caught up to `newest_ts()`, or recounts unread replies when moved earlier (Mark unread).
    pub fn mark_thread_read(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        last_read: Option<&Ts>,
        clear_divider: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(card) = self
            .cards
            .iter_mut()
            .find(|c| c.channel == *channel && c.thread_ts == *thread_ts)
        else {
            return false;
        };
        let newest = card.newest_ts();
        let new_unread = match last_read {
            None => 0,
            Some(cursor) if *cursor >= newest => 0,
            Some(cursor) => {
                let count = card.replies.iter().filter(|m| m.ts > *cursor).count() as u32;
                count.max(1)
            }
        };
        let mut changed = card.unread != new_unread;
        card.unread = new_unread;
        if let Some(cursor) = last_read {
            card.root.last_read = Some(cursor.clone());
            if new_unread > 0 {
                card.last_read = Some(cursor.clone());
                changed = true;
            } else if clear_divider && card.last_read.take().is_some() {
                changed = true;
            }
        } else if clear_divider && card.last_read.take().is_some() {
            changed = true;
        }
        if changed {
            self.sync_rows(false, true);
            cx.notify();
        }
        changed
    }

    /// Clear local unread badges across all cards and return every `(channel, thread_ts, newest_ts)`
    /// that was unread. When `clear_dividers` is false (auto-mark on opening Threads), each card
    /// keeps its pre-mark `last_read` so the `"New"` divider stays visible during this visit.
    pub fn clear_all_unreads(
        &mut self,
        clear_dividers: bool,
        cx: &mut Context<Self>,
    ) -> Vec<(ChannelId, Ts, Ts)> {
        let mut targets = Vec::new();
        let mut changed = false;
        for card in &mut self.cards {
            if card.unread > 0 {
                let newest = card.newest_ts();
                targets.push((card.channel.clone(), card.thread_ts.clone(), newest.clone()));
                card.unread = 0;
                card.root.last_read = Some(newest);
                changed = true;
            }
            if clear_dividers && card.last_read.take().is_some() {
                changed = true;
            }
        }
        if changed {
            self.sync_rows(false, true);
            cx.notify();
        }
        targets
    }

    /// Explicit per-card "Mark as read" click.
    pub(super) fn mark_card_read(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        cx: &mut Context<Self>,
    ) {
        let Some(card) = self
            .cards
            .iter_mut()
            .find(|c| c.channel == channel && c.thread_ts == thread_ts)
        else {
            return;
        };
        let ts = card.newest_ts();
        card.unread = 0;
        card.last_read = None;
        card.root.last_read = Some(ts.clone());
        self.sync_rows(false, true);
        cx.emit(ThreadsEvent::MarkRead {
            channel,
            thread_ts,
            ts,
        });
        cx.notify();
    }

    /// Explicit header "Mark all read" click.
    pub(super) fn mark_all_read(&mut self, cx: &mut Context<Self>) {
        let targets = self.clear_all_unreads(true, cx);
        if !targets.is_empty() {
            cx.emit(ThreadsEvent::MarkAllRead(targets));
        }
    }
}

impl Render for ThreadsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let card_count = self.cards.len();
        let _perf =
            crate::perf::RenderTimer::start("ThreadsView", move || format!("cards={card_count}"));
        let theme = cx.theme();
        let (border, muted, background, secondary, foreground) = (
            theme.border,
            theme.muted_foreground,
            theme.background,
            theme.secondary,
            theme.foreground,
        );
        self.quick_reactions = Rc::new(crate::preferences::active_quick_reactions(
            &self.fixtures.quick_reactions,
            cx,
        ));
        let unread: u32 = self.cards.iter().map(|card| card.unread).sum();
        let list_count = self.cards.iter().filter(|c| c.list_item.is_some()).count();
        let msg_count = self.cards.len().saturating_sub(list_count);
        let filter = self.filter;
        let loading = self.loading;

        let body = if self.rows.is_empty() {
            v_flex()
                .id("threads-list")
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .py_10()
                        .text_sm()
                        .text_color(muted)
                        .child(
                            Icon::new(if filter == ThreadsFilter::ListItems {
                                IconName::ListChecks
                            } else {
                                IconName::MessageSquareText
                            })
                            .text_color(muted)
                            .size(px(28.)),
                        )
                        .child(if loading {
                            "Loading threads…"
                        } else if filter == ThreadsFilter::ListItems {
                            "No list item threads yet. Open a list item and comment to see it here."
                        } else {
                            "No followed threads yet. Reply in one to follow it."
                        }),
                )
                .into_any_element()
        } else {
            v_flex()
                .id("threads-list")
                .flex_1()
                .min_h_0()
                .w_full()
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

        let filter_pill = |id: &'static str, label: String, target: ThreadsFilter| {
            let active = filter == target;
            div()
                .id(id)
                .px_2()
                .py(px(3.))
                .rounded_sm()
                .text_xs()
                .cursor_pointer()
                .when(active, |el| {
                    el.bg(secondary)
                        .text_color(foreground)
                        .font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |el| el.text_color(muted))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_filter(target, cx)))
        };

        v_flex()
            .size_full()
            .bg(background)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.modified()
                    && this.editing.is_some()
                {
                    this.cancel_edit(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .px_5()
                    .py_2()
                    .min_h(px(49.))
                    .gap_2()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::BOLD)
                                    .child("Threads"),
                            )
                            .when(unread > 0, |title| {
                                title.child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::NORMAL)
                                        .text_color(muted)
                                        .child(format!("{unread} unread")),
                                )
                            })
                            .when(list_count > 0 || filter != ThreadsFilter::All, |title| {
                                title.child(
                                    h_flex()
                                        .ml_2()
                                        .p(px(2.))
                                        .gap_0p5()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(border)
                                        .child(filter_pill(
                                            "threads-filter-all",
                                            format!("All ({})", self.cards.len()),
                                            ThreadsFilter::All,
                                        ))
                                        .child(filter_pill(
                                            "threads-filter-messages",
                                            format!("Messages ({msg_count})"),
                                            ThreadsFilter::Messages,
                                        ))
                                        .child(filter_pill(
                                            "threads-filter-lists",
                                            format!("List items ({list_count})"),
                                            ThreadsFilter::ListItems,
                                        )),
                                )
                            }),
                    )
                    .when(unread > 0, |bar| {
                        bar.child(
                            Button::new("threads-mark-all-read")
                                .outline()
                                .with_size(Size::Small)
                                .label("Mark all read")
                                .on_click(cx.listener(|this, _, _, cx| this.mark_all_read(cx))),
                        )
                    }),
            )
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui::{self, TestAppContext};
    use slackless_core::api::ThreadSubscription;

    #[gpui::test]
    fn begin_remote_load_keeps_cached_remote_threads_without_flashing_empty(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().unwrap();

        cx.update(|_, cx| {
            // First live open: loading = true, no stale/empty flash.
            view.update(cx, |v, cx| v.begin_remote_load(fixtures.clone(), cx));
            assert!(view.read(cx).loading);
            assert!(view.read(cx).cards.is_empty());

            // Remote response lands.
            let remote = SlackThreads {
                threads: vec![ThreadSubscription {
                    root: Message {
                        channel: Some(ChannelId::from("C0ENG")),
                        ts: Ts::from("1760000001.000100"),
                        text: "hello".into(),
                        reply_count: Some(1),
                        ..Default::default()
                    },
                    latest_replies: vec![],
                    unread_replies: vec![],
                }],
                has_more: false,
                total_unread_replies: 0,
            };
            view.update(cx, |v, cx| v.set_remote(remote, cx));
            assert!(!view.read(cx).loading);
            assert_eq!(view.read(cx).cards.len(), 1);

            // Re-opening Threads in live mode must keep the fetched remote cards on screen.
            view.update(cx, |v, cx| v.begin_remote_load(fixtures.clone(), cx));
            assert!(!view.read(cx).loading);
            assert_eq!(view.read(cx).cards.len(), 1);

            // Switching workspaces drops the previous workspace's threads cleanly.
            view.update(cx, |v, cx| v.clear_for_workspace(fixtures.clone(), cx));
            assert!(!view.read(cx).remote);
            assert!(view.read(cx).cards.is_empty());
        });
    }

    #[gpui::test]
    fn threads_view_message_actions_mutate_state(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let cards = crate::threads_cards::local_cards(&fixtures);
        assert!(!cards.is_empty());

        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().unwrap();
        let edited: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let edited_cb = edited.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| {
                if let ThreadsEvent::EditMessage { content, .. } = event {
                    edited_cb.lock().unwrap().push(content.text.clone());
                }
            })
            .detach();
        });

        cx.update(|window, cx| {
            view.update(cx, |v, cx| v.show_local(cards.clone(), cx));
            let card = view.read(cx).cards[0].clone();
            let ch = card.channel.clone();
            let root_ts = card.root.ts.clone();
            let reply = card.replies[0].clone();
            let reply_ts = reply.ts.clone();

            // Reactions on root and reply
            let added = view.update(cx, |v, cx| v.add_reaction(&ch, &root_ts, "rocket", cx));
            assert!(added);
            assert!(!view.update(cx, |v, cx| v.add_reaction(&ch, &root_ts, "rocket", cx)));
            assert_eq!(
                view.update(cx, |v, cx| v.toggle_reaction(&ch, &root_ts, "rocket", cx)),
                Some(false)
            );
            assert_eq!(
                view.update(cx, |v, cx| v.toggle_reaction(&ch, &reply_ts, "eyes", cx)),
                Some(true)
            );

            // Pinning and saving
            assert_eq!(
                view.update(cx, |v, cx| v.toggle_pin(&ch, &reply_ts, cx)),
                Some(true)
            );
            assert_eq!(
                view.update(cx, |v, cx| v.toggle_pin(&ch, &reply_ts, cx)),
                Some(false)
            );
            view.update(cx, |v, cx| {
                v.replace_saved(HashSet::from([root_ts.clone()]), cx);
            });
            assert!(view.read(cx).saved.contains(&root_ts));
            view.update(cx, |v, cx| v.set_saved(&root_ts, false, cx));
            assert!(!view.read(cx).saved.contains(&root_ts));

            // Inline editing
            view.update(cx, |v, cx| {
                v.start_edit(ch.clone(), &reply, window, cx);
                let input = v.editing.as_ref().unwrap().2.clone();
                input.update(cx, |s, cx| {
                    s.set_value("Edited reply text".to_owned(), window, cx)
                });
                v.save_edit(cx);
            });
            assert!(view.read(cx).editing.is_none());
            assert_eq!(
                view.read(cx).cards[0]
                    .replies
                    .iter()
                    .find(|m| m.ts == reply_ts)
                    .unwrap()
                    .text,
                "Edited reply text"
            );

            // Deleting a reply
            let before_replies = view.read(cx).cards[0].replies.len();
            view.update(cx, |v, cx| v.remove_message(&ch, &reply_ts, cx));
            assert_eq!(view.read(cx).cards[0].replies.len(), before_replies - 1);
        });
        assert_eq!(*edited.lock().unwrap(), vec!["Edited reply text"]);
    }

    #[gpui::test]
    fn threads_view_marks_individual_and_all_threads_read_and_unread(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().unwrap();
        let marked: Arc<std::sync::Mutex<Vec<(ChannelId, Ts, Ts)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let marked_cb = marked.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| match event {
                ThreadsEvent::MarkRead {
                    channel,
                    thread_ts,
                    ts,
                } => {
                    marked_cb.lock().unwrap().push((
                        channel.clone(),
                        thread_ts.clone(),
                        ts.clone(),
                    ));
                }
                ThreadsEvent::MarkAllRead(targets) => {
                    marked_cb.lock().unwrap().extend(targets.iter().cloned());
                }
                _ => {}
            })
            .detach();
        });

        let remote = SlackThreads {
            threads: vec![
                ThreadSubscription {
                    root: Message {
                        channel: Some(ChannelId::from("C0ENG")),
                        ts: Ts::from("1760000001.000100"),
                        text: "thread 1".into(),
                        reply_count: Some(2),
                        last_read: Some(Ts::from("1760000001.000200")),
                        ..Default::default()
                    },
                    latest_replies: vec![Message {
                        ts: Ts::from("1760000001.000200"),
                        text: "older".into(),
                        ..Default::default()
                    }],
                    unread_replies: vec![Message {
                        ts: Ts::from("1760000001.000300"),
                        text: "new reply".into(),
                        ..Default::default()
                    }],
                },
                ThreadSubscription {
                    root: Message {
                        channel: Some(ChannelId::from("C0GENERAL")),
                        ts: Ts::from("1760000002.000100"),
                        text: "thread 2".into(),
                        reply_count: Some(1),
                        ..Default::default()
                    },
                    latest_replies: vec![],
                    unread_replies: vec![Message {
                        ts: Ts::from("1760000002.000200"),
                        text: "unread 2".into(),
                        ..Default::default()
                    }],
                },
            ],
            has_more: false,
            total_unread_replies: 2,
        };

        cx.update(|_, cx| {
            view.update(cx, |v, cx| v.set_remote(remote, cx));
            assert!(view.read(cx).has_unreads());
            assert_eq!(view.read(cx).unread_targets().len(), 2);

            // Explicit per-card mark read clears card 1 and emits MarkRead with newest reply ts.
            view.update(cx, |v, cx| {
                v.mark_card_read(ChannelId::from("C0ENG"), Ts::from("1760000001.000100"), cx);
            });
            assert!(
                !view
                    .read(cx)
                    .is_thread_unread(&ChannelId::from("C0ENG"), &Ts::from("1760000001.000100"))
            );
            assert!(view.read(cx).has_unreads());

            // Explicit Mark all read clears remaining unread cards.
            view.update(cx, |v, cx| v.mark_all_read(cx));
            assert!(!view.read(cx).has_unreads());

            // Moving cursor backward (Mark unread) restores unread count.
            view.update(cx, |v, cx| {
                v.mark_thread_read(
                    &ChannelId::from("C0ENG"),
                    &Ts::from("1760000001.000100"),
                    Some(&Ts::from("1760000001.000200")),
                    false,
                    cx,
                );
            });
            assert!(
                view.read(cx)
                    .is_thread_unread(&ChannelId::from("C0ENG"), &Ts::from("1760000001.000100"))
            );
        });

        assert_eq!(
            *marked.lock().unwrap(),
            vec![
                (
                    ChannelId::from("C0ENG"),
                    Ts::from("1760000001.000100"),
                    Ts::from("1760000001.000300"),
                ),
                (
                    ChannelId::from("C0GENERAL"),
                    Ts::from("1760000002.000100"),
                    Ts::from("1760000002.000200"),
                ),
            ]
        );
    }

    #[gpui::test]
    fn threads_view_upserts_preserves_and_filters_list_item_threads(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().unwrap();

        cx.update(|_, cx| {
            let meta = ListItemThreadMeta {
                list_id: "F0LIST1".into(),
                list_title: "Launch tasks".into(),
                record_id: "Rec42".into(),
                item_title: "Ship v2".into(),
            };
            let inserted = view.update(cx, |v, cx| {
                v.upsert_list_item_thread(
                    meta.clone(),
                    vec![
                        Message {
                            ts: Ts::from("1760000010.000100"),
                            text: "First list comment".into(),
                            ..Default::default()
                        },
                        Message {
                            ts: Ts::from("1760000011.000100"),
                            text: "Second list comment".into(),
                            ..Default::default()
                        },
                    ],
                    cx,
                )
            });
            assert!(inserted);
            assert_eq!(view.read(cx).cards.len(), 1);
            assert_eq!(view.read(cx).cards[0].list_item.as_ref(), Some(&meta));

            // Subsequent remote message-thread refresh preserves fetched list item threads.
            let remote = SlackThreads {
                threads: vec![ThreadSubscription {
                    root: Message {
                        channel: Some(ChannelId::from("C0ENG")),
                        ts: Ts::from("1760000001.000100"),
                        text: "Channel thread".into(),
                        reply_count: Some(1),
                        ..Default::default()
                    },
                    latest_replies: vec![],
                    unread_replies: vec![],
                }],
                has_more: false,
                total_unread_replies: 0,
            };
            view.update(cx, |v, cx| v.set_remote(remote, cx));
            assert_eq!(view.read(cx).cards.len(), 2);
            assert!(view.read(cx).cards.iter().any(|c| c.list_item.is_some()));
            assert!(view.read(cx).cards.iter().any(|c| c.list_item.is_none()));

            // Filter toggles cleanly between All, Messages, and ListItems.
            view.update(cx, |v, cx| v.set_filter(ThreadsFilter::ListItems, cx));
            assert_eq!(view.read(cx).filter, ThreadsFilter::ListItems);
            view.update(cx, |v, cx| v.set_filter(ThreadsFilter::Messages, cx));
            assert_eq!(view.read(cx).filter, ThreadsFilter::Messages);
        });
    }

    /// The docked reply composer follows its thread, not its position: a refresh that re-sorts
    /// the cards (another reply makes the thread unread, which sorts first) must not send the
    /// draft to whichever thread took the card's place.
    #[gpui::test]
    fn reply_stays_on_its_thread_when_the_cards_are_resorted(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().unwrap();
        let replies: Arc<std::sync::Mutex<Vec<(ChannelId, Ts)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sent = replies.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &ThreadsEvent, _| {
                if let ThreadsEvent::Reply {
                    channel, thread_ts, ..
                } = event
                {
                    sent.lock()
                        .unwrap()
                        .push((channel.clone(), thread_ts.clone()));
                }
            })
            .detach();
        });

        let eng = ChannelId::from("C0ENG");
        let a_ts = Ts::from("1760000001.000100");
        let subscription = |channel: &str, ts: &str, unread: Vec<Message>| ThreadSubscription {
            root: Message {
                channel: Some(ChannelId::from(channel)),
                ts: Ts::from(ts),
                text: "root".into(),
                ..Default::default()
            },
            latest_replies: vec![],
            unread_replies: unread,
        };
        let threads = |unread: Vec<Message>| SlackThreads {
            threads: vec![
                subscription("C0ENG", "1760000001.000100", unread),
                subscription("C0GENERAL", "1760000002.000100", vec![]),
            ],
            has_more: false,
            total_unread_replies: 0,
        };

        cx.update(|window, cx| {
            // The later thread sorts first, so thread A sits at index 1; the composer docks on it.
            view.update(cx, |v, cx| v.set_remote(threads(vec![]), cx));
            view.update(cx, |v, cx| v.activate_thread(&eng, &a_ts, window, cx));
            assert_eq!(
                view.read(cx).active_thread(),
                Some((eng.clone(), a_ts.clone()))
            );

            // A new reply makes A unread, so A moves to the front and B takes its index.
            let new_reply = Message {
                ts: Ts::from("1760000001.000300"),
                text: "new".into(),
                ..Default::default()
            };
            view.update(cx, |v, cx| v.set_remote(threads(vec![new_reply]), cx));
            let cards = &view.read(cx).cards;
            assert_eq!(
                (cards[0].channel.as_str(), cards[1].channel.as_str()),
                ("C0ENG", "C0GENERAL"),
                "A moved to the front"
            );

            view.update(cx, |v, cx| v.reply(MessageContent::plain("draft"), cx));
        });
        assert_eq!(*replies.lock().unwrap(), vec![(eng, a_ts)]);
    }

    #[gpui::test]
    fn threads_view_card_images_rollback_editing_read_cursor_and_removals_work(
        cx: &mut TestAppContext,
    ) {
        use slackless_core::types::{File, FileId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let me = fixtures.self_user.clone();
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().expect("mounted ThreadsView");
        let eng = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1760000100.000100");
        let r1_ts = Ts::from("1760000100.000200");
        let r2_ts = Ts::from("1760000100.000300");

        let root_msg = Message {
            channel: Some(eng.clone()),
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "Root with diagram".into(),
            files: vec![File {
                id: FileId::from("F_THREAD_IMG"),
                name: Some("diagram.png".into()),
                mimetype: Some("image/png".into()),
                filetype: Some("png".into()),
                original_w: Some(400),
                original_h: Some(300),
                url_private: Some("https://files.slack.com/pri/diagram.png".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let reply1 = Message {
            ts: r1_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            text: "First reply".into(),
            ..Default::default()
        };
        let reply2 = Message {
            ts: r2_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            text: "Second reply".into(),
            ..Default::default()
        };

        let edits: std::rc::Rc<std::cell::RefCell<Vec<(Ts, String)>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let edits_cb = edits.clone();
        cx.update(|window, cx| {
            cx.subscribe(&view, move |_, ev: &ThreadsEvent, _| {
                if let ThreadsEvent::EditMessage { ts, content, .. } = ev {
                    edits_cb
                        .borrow_mut()
                        .push((ts.clone(), content.text.clone()));
                }
            })
            .detach();
            view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![ThreadSubscription {
                            root: root_msg.clone(),
                            latest_replies: vec![reply1.clone()],
                            unread_replies: vec![reply2.clone()],
                        }],
                        has_more: false,
                        total_unread_replies: 1,
                    },
                    cx,
                );
                // card_images locates image on root; message_in finds root & reply; cursor_before steps back.
                let (imgs, ix) = v
                    .card_images(&eng, &root_ts, &root_ts, &ImageOrigin::File(0))
                    .expect("card_images must locate root attachment");
                assert_eq!(imgs.len(), 1);
                assert_eq!(ix, 0);
                assert_eq!(
                    v.message_in(&eng, &root_ts, &root_ts)
                        .map(|m| m.text.as_str()),
                    Some("Root with diagram")
                );
                assert_eq!(
                    v.message_in(&eng, &root_ts, &r2_ts)
                        .map(|m| m.text.as_str()),
                    Some("Second reply")
                );
                assert_eq!(v.cursor_before(&eng, &root_ts, &r2_ts), r1_ts);

                // set_card_replies populates full reply list & updates reply_total.
                v.set_card_replies(&eng, &root_ts, vec![reply1.clone(), reply2.clone()], cx);
                assert_eq!(v.cards[0].reply_total, 2);

                // mark_thread_read sets and clears unread counts cleanly.
                assert!(v.mark_thread_read(&eng, &root_ts, Some(&r1_ts), false, cx));
                assert!(v.is_thread_unread(&eng, &root_ts));
                assert!(v.mark_thread_read(&eng, &root_ts, Some(&r2_ts), true, cx));
                assert!(!v.is_thread_unread(&eng, &root_ts));

                // Optimistic reply + rollback removes reply and restores draft to composer.
                v.activate_thread(&eng, &root_ts, window, cx);
                v.reply(MessageContent::plain("secret draft"), cx);
                assert_eq!(v.cards[0].replies.len(), 3);
                v.rollback_pending_reply(&eng, &root_ts, "secret draft", cx);
                assert_eq!(v.cards[0].replies.len(), 2);
                assert_eq!(v.composer.read(cx).text(), "secret draft");

                // insert_emoji & stage_gif forward into the docked composer.
                v.insert_emoji(
                    &crate::emoji::EmojiChoice {
                        name: "sparkles".into(),
                        glyph: Some("✨".into()),
                    },
                    window,
                    cx,
                );
                assert!(v.composer.read(cx).text().contains(":sparkles:"));
                v.stage_gif(
                    slackless_core::api::GifItem {
                        id: "g1".into(),
                        title: "party".into(),
                        preview_url: "https://example.com/p.gif".into(),
                        url: "https://example.com/f.gif".into(),
                        still_url: String::new(),
                    },
                    window,
                    cx,
                );
                assert!(v.composer.read(cx).pending_gif.is_some());

                v.start_edit(eng.clone(), &reply1, window, cx);
                assert!(v.editing.is_some());
            });
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                let inp = v.editing.as_ref().expect("editing").2.clone();
                inp.update(cx, |st, cx| {
                    st.set_value("First reply edited", window, cx);
                });
                v.save_edit(cx);
                assert!(v.editing.is_none());
                assert_eq!(
                    v.message_in(&eng, &root_ts, &r1_ts)
                        .map(|m| m.text.as_str()),
                    Some("First reply edited")
                );

                v.start_edit(eng.clone(), &reply1, window, cx);
                let inp = v.editing.as_ref().expect("editing blank").2.clone();
                inp.update(cx, |st, cx| st.set_value("   ", window, cx));
                v.save_edit(cx);
                assert!(v.editing.is_none());

                v.start_edit(eng.clone(), &reply1, window, cx);
                assert!(v.editing.is_some());
                v.cancel_edit(cx);
                assert!(v.editing.is_none());

                assert!(v.message_in(&eng, &root_ts, &root_ts).is_some());
                assert!(v.message_in(&eng, &root_ts, &r2_ts).is_some());
                assert!(v.is_remote());
                v.expand(eng.clone(), root_ts.clone(), cx);
                assert_eq!(v.expanded_in(&eng), vec![root_ts.clone()]);

                v.remove_message(&eng, &r2_ts, cx);
                assert_eq!(v.cards[0].replies.len(), 1);
                v.remove_message(&eng, &root_ts, cx);
                assert!(v.cards.is_empty());
            });
            let _ = window.draw(cx);
        });
        assert_eq!(
            edits.borrow().as_slice(),
            &[(r1_ts, "First reply edited".to_owned())]
        );
    }

    #[gpui::test]
    fn activating_another_thread_isolates_drafts_attachments_and_gifs(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().expect("mounted ThreadsView");

        let eng = ChannelId::from("C0ENG");
        let general = ChannelId::from("C0GENERAL");
        let ts_a = Ts::from("1760000201.000100");
        let ts_b = Ts::from("1760000202.000100");
        let remote = SlackThreads {
            threads: vec![
                ThreadSubscription {
                    root: Message {
                        channel: Some(eng.clone()),
                        ts: ts_a.clone(),
                        text: "thread A".into(),
                        ..Default::default()
                    },
                    latest_replies: vec![],
                    unread_replies: vec![],
                },
                ThreadSubscription {
                    root: Message {
                        channel: Some(general.clone()),
                        ts: ts_b.clone(),
                        text: "thread B".into(),
                        ..Default::default()
                    },
                    latest_replies: vec![],
                    unread_replies: vec![],
                },
            ],
            has_more: false,
            total_unread_replies: 0,
        };

        cx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(remote, cx);
                v.activate_thread(&eng, &ts_a, window, cx);
                v.composer
                    .update(cx, |c, cx| c.load_draft("draft for thread A", cx));
                v.composer.update(cx, |c, cx| {
                    c.restore_attachments(
                        vec![PendingAttachment {
                            id: 91,
                            filename: "a.pdf".into(),
                            bytes: b"pdf".to_vec(),
                            preview: None,
                        }],
                        cx,
                    );
                });
                v.stage_gif(
                    slackless_core::api::GifItem {
                        id: "gA".into(),
                        title: "Party".into(),
                        preview_url: "https://example.com/a_p.gif".into(),
                        url: "https://example.com/a.gif".into(),
                        still_url: String::new(),
                    },
                    window,
                    cx,
                );
                assert_eq!(v.composer.read(cx).text(), "draft for thread A");
                assert_eq!(v.composer.read(cx).attachments().len(), 1);
                assert!(v.composer.read(cx).pending_gif.is_some());

                // Switching to thread B clears A's text, attachments, and GIF.
                v.activate_thread(&general, &ts_b, window, cx);
                assert_eq!(v.composer.read(cx).text(), "");
                assert!(v.composer.read(cx).attachments().is_empty());
                assert!(v.composer.read(cx).pending_gif.is_none());

                // Drafting in B and switching back to A restores A's draft cleanly.
                v.composer
                    .update(cx, |c, cx| c.load_draft("draft for thread B", cx));
                v.activate_thread(&eng, &ts_a, window, cx);
                assert_eq!(v.composer.read(cx).text(), "draft for thread A");
                v.activate_thread(&general, &ts_b, window, cx);
                assert_eq!(v.composer.read(cx).text(), "draft for thread B");

                // Switching workspace wipes saved per-thread drafts too.
                v.clear_for_workspace(fixtures.clone(), cx);
                assert!(v.drafts.is_empty());
                assert_eq!(v.composer.read(cx).text(), "");
            });
        });
    }

    #[gpui::test]
    fn update_card_from_store_refreshes_collapsed_cards_without_clobbering_reply_total(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().expect("mounted ThreadsView");

        let eng = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1760000300.000100");
        let r1 = Message {
            channel: Some(eng.clone()),
            ts: Ts::from("1760000301.000100"),
            thread_ts: Some(root_ts.clone()),
            user: Some(fixtures.self_user.clone()),
            text: "first".into(),
            ..Default::default()
        };
        let remote = SlackThreads {
            threads: vec![ThreadSubscription {
                root: Message {
                    channel: Some(eng.clone()),
                    ts: root_ts.clone(),
                    text: "original root".into(),
                    reply_count: Some(5),
                    ..Default::default()
                },
                latest_replies: vec![r1.clone()],
                unread_replies: vec![],
            }],
            has_more: false,
            total_unread_replies: 0,
        };

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(remote, cx);
                assert_eq!(v.cards_in(&eng), vec![root_ts.clone()]);
                assert_eq!(v.cards[0].reply_total, 5);

                // Collapsed card receives a live update with only 2 replies in SQLite:
                // updates root + replies, preserves reply_total >= 5 (never clobbers to 2).
                let mut edited_root = v.cards[0].root.clone();
                edited_root.text = "edited root".into();
                edited_root.reply_count = None;
                let r2 = Message {
                    channel: Some(eng.clone()),
                    ts: Ts::from("1760000302.000100"),
                    thread_ts: Some(root_ts.clone()),
                    text: "new live reply".into(),
                    ..Default::default()
                };
                v.update_card_from_store(
                    &eng,
                    &root_ts,
                    Some(edited_root),
                    vec![r1.clone(), r2],
                    cx,
                );
                assert_eq!(v.cards[0].root.text, "edited root");
                assert_eq!(v.cards[0].replies.len(), 2);
                assert_eq!(v.cards[0].reply_total, 5);

                // Sole-reply deletion clears replies when root reports 0 replies.
                let mut empty_root = v.cards[0].root.clone();
                empty_root.reply_count = Some(0);
                v.update_card_from_store(&eng, &root_ts, Some(empty_root), vec![], cx);
                assert!(v.cards[0].replies.is_empty());
                assert_eq!(v.cards[0].reply_total, 0);
            });
        });
    }

    #[gpui::test]
    fn set_remote_preserves_and_merges_expanded_replies_drops_incomplete_and_prunes_stale(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().expect("mounted ThreadsView");

        let eng = ChannelId::from("C0ENG");
        let general = ChannelId::from("C0GENERAL");
        let ts_a = Ts::from("1760001000.000100");
        let ts_b = Ts::from("1760002000.000100");
        let ts_gone = Ts::from("1760003000.000100");
        let mk_reply = |ts: &str, text: &str| Message {
            ts: Ts::from(ts),
            text: text.into(),
            ..Default::default()
        };

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                // Initial remote load with 3 cards.
                v.set_remote(
                    SlackThreads {
                        threads: vec![
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(eng.clone()),
                                    ts: ts_a.clone(),
                                    text: "thread A".into(),
                                    reply_count: Some(4),
                                    ..Default::default()
                                },
                                latest_replies: vec![
                                    mk_reply("1760001003.000100", "r3"),
                                    mk_reply("1760001004.000100", "r4"),
                                ],
                                unread_replies: vec![],
                            },
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(general.clone()),
                                    ts: ts_b.clone(),
                                    text: "thread B".into(),
                                    reply_count: Some(5),
                                    ..Default::default()
                                },
                                latest_replies: vec![
                                    mk_reply("1760002004.000100", "b4"),
                                    mk_reply("1760002005.000100", "b5"),
                                ],
                                unread_replies: vec![],
                            },
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(eng.clone()),
                                    ts: ts_gone.clone(),
                                    text: "gone thread".into(),
                                    reply_count: Some(1),
                                    ..Default::default()
                                },
                                latest_replies: vec![mk_reply("1760003001.000100", "g1")],
                                unread_replies: vec![],
                            },
                        ],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                // Expand all 3; only thread A receives its full reply history before refresh.
                v.expand(eng.clone(), ts_a.clone(), cx);
                v.set_card_replies(
                    &eng,
                    &ts_a,
                    vec![
                        mk_reply("1760001001.000100", "r1"),
                        mk_reply("1760001002.000100", "r2"),
                        mk_reply("1760001003.000100", "r3"),
                        mk_reply("1760001004.000100", "r4"),
                    ],
                    cx,
                );
                v.expand(general.clone(), ts_b.clone(), cx);
                v.expand(eng.clone(), ts_gone.clone(), cx);

                // Refresh lands:
                // - thread A has a newer reply r5 + edited r4, remote only sends [r4', r5].
                // - thread B still only has 2 of 5 replies without prior full history.
                // - ts_gone is no longer in the remote response.
                v.set_remote(
                    SlackThreads {
                        threads: vec![
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(eng.clone()),
                                    ts: ts_a.clone(),
                                    text: "thread A".into(),
                                    reply_count: Some(5),
                                    ..Default::default()
                                },
                                latest_replies: vec![
                                    mk_reply("1760001004.000100", "r4 edited"),
                                    mk_reply("1760001005.000100", "r5"),
                                ],
                                unread_replies: vec![],
                            },
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(general.clone()),
                                    ts: ts_b.clone(),
                                    text: "thread B".into(),
                                    reply_count: Some(5),
                                    ..Default::default()
                                },
                                latest_replies: vec![
                                    mk_reply("1760002004.000100", "b4"),
                                    mk_reply("1760002005.000100", "b5"),
                                ],
                                unread_replies: vec![],
                            },
                        ],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );

                // Thread A stays expanded with all 5 replies merged and r4 updated.
                assert!(v.expanded.contains(&(eng.clone(), ts_a.clone())));
                let card_a = v
                    .cards
                    .iter()
                    .find(|c| c.thread_ts == ts_a)
                    .expect("card A present");
                let a_texts: Vec<&str> = card_a.replies.iter().map(|m| m.text.as_str()).collect();
                assert_eq!(a_texts, vec!["r1", "r2", "r3", "r4 edited", "r5"]);

                // Thread B had no prior loaded replies beyond the 2-row preview, so it drops
                // from `expanded` and shows its "Show 3 more replies" bar again.
                assert!(
                    !v.expanded.contains(&(general.clone(), ts_b.clone())),
                    "incomplete expanded card without prior history must drop from expanded"
                );
                assert!(v.rows.iter().any(|r| matches!(
                    r,
                    ThreadRow::ExpandBar { thread_ts, hidden: 3, .. } if *thread_ts == ts_b
                )));

                // Removed thread is pruned from `expanded`.
                assert!(!v.expanded.contains(&(eng.clone(), ts_gone.clone())));
            });
        });
    }

    #[gpui::test]
    fn update_card_from_store_merges_partial_sqlite_replies_without_clobbering_remote(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().expect("mounted ThreadsView");
        let eng = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1760004000.000100");
        let mk = |ts: &str, text: &str| Message {
            channel: Some(eng.clone()),
            ts: Ts::from(ts),
            thread_ts: Some(root_ts.clone()),
            text: text.into(),
            ..Default::default()
        };

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![ThreadSubscription {
                            root: Message {
                                channel: Some(eng.clone()),
                                ts: root_ts.clone(),
                                text: "root".into(),
                                reply_count: Some(5),
                                ..Default::default()
                            },
                            latest_replies: vec![
                                mk("1760004004.000100", "r4"),
                                mk("1760004005.000100", "r5"),
                            ],
                            unread_replies: vec![],
                        }],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );

                // 1. Collapsed card receives a 1-row partial SQLite update for new reply r6:
                //    must merge with r4, r5 rather than clobbering them.
                v.update_card_from_store(
                    &eng,
                    &root_ts,
                    None,
                    vec![mk("1760004006.000100", "r6")],
                    cx,
                );
                let texts: Vec<&str> = v.cards[0].replies.iter().map(|m| m.text.as_str()).collect();
                assert_eq!(texts, vec!["r4", "r5", "r6"]);
                assert_eq!(v.cards[0].reply_total, 5);

                // 2. Partial SQLite update editing r5 updates it in place.
                v.update_card_from_store(
                    &eng,
                    &root_ts,
                    None,
                    vec![mk("1760004005.000100", "r5 edited")],
                    cx,
                );
                let texts: Vec<&str> = v.cards[0].replies.iter().map(|m| m.text.as_str()).collect();
                assert_eq!(texts, vec!["r4", "r5 edited", "r6"]);

                // 3. Expanded card with full history receiving a 1-row partial SQLite update
                //    merges instead of clobbering.
                v.expand(eng.clone(), root_ts.clone(), cx);
                v.update_card_from_store(
                    &eng,
                    &root_ts,
                    None,
                    vec![mk("1760004007.000100", "r7")],
                    cx,
                );
                let texts: Vec<&str> = v.cards[0].replies.iter().map(|m| m.text.as_str()).collect();
                assert_eq!(texts, vec!["r4", "r5 edited", "r6", "r7"]);
                assert_eq!(v.cards[0].reply_total, 5);
            });
        });
    }

    #[gpui::test]
    fn start_edit_enter_saves_and_escape_capture_cancels_inline_edit(cx: &mut TestAppContext) {
        use gpui_kit::VisualTestContext;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let cards = crate::threads_cards::local_cards(&fixtures);
        let edited: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let edited_cb = edited.clone();
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(800.), px(700.)), move |window, cx| {
            let view = ThreadsView::new(fx_in, window, cx);
            cx.subscribe(&view, move |_, _, ev: &ThreadsEvent, _| {
                if let ThreadsEvent::EditMessage { content, .. } = ev {
                    edited_cb.borrow_mut().push(content.text.clone());
                }
            })
            .detach();
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted ThreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let card = cards[0].clone();
        let ch = card.channel.clone();
        let reply = card.replies.last().expect("visible reply").clone();
        let reply_ts = reply.ts.clone();

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(cards.clone(), cx);
                v.start_edit(ch.clone(), &reply, window, cx);
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.read(|cx| view.read(cx).editing.is_some()));

        // Escape cancels inline edit via capture_key_down without emitting EditMessage.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(
            vcx.read(|cx| view.read(cx).editing.is_none()),
            "Escape must cancel inline edit even while textarea is focused"
        );
        assert!(edited.borrow().is_empty());

        // Enter saves inline edit via PressEnter subscription and emits EditMessage.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.start_edit(ch.clone(), &reply, window, cx);
                let input = v.editing.as_ref().expect("editing").2.clone();
                input.update(cx, |st, cx| {
                    st.set_value("Saved via enter".to_owned(), window, cx)
                });
                input.read(cx).focus_handle(cx).focus(window, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(
            vcx.read(|cx| view.read(cx).editing.is_none()),
            "Enter must save and close inline edit"
        );
        assert_eq!(*edited.borrow(), vec!["Saved via enter".to_owned()]);
        assert_eq!(
            vcx.read(|cx| {
                view.read(cx)
                    .message_in(&ch, &card.thread_ts, &reply_ts)
                    .map(|m| m.text.clone())
            }),
            Some("Saved via enter".to_owned())
        );
    }

    #[gpui::test]
    fn remove_message_prunes_expanded_reply_updates_latest_reply_and_clear_resets_saved_and_list(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(800.), px(700.)), move |window, cx| {
            let view = ThreadsView::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted ThreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let eng = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1760005000.000100");
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![ThreadSubscription {
                            root: Message {
                                channel: Some(eng.clone()),
                                ts: root_ts.clone(),
                                text: "root".into(),
                                reply_count: Some(1),
                                latest_reply: Some(Ts::from("1760005001.000100")),
                                ..Default::default()
                            },
                            latest_replies: vec![Message {
                                ts: Ts::from("1760005001.000100"),
                                text: "r1".into(),
                                ..Default::default()
                            }],
                            unread_replies: vec![],
                        }],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                assert_eq!(v.list_state.item_count(), v.rows.len());

                // reply() updates root.latest_reply so sort_key() reflects the new reply.
                v.activate_thread(&eng, &root_ts, window, cx);
                v.reply(MessageContent::plain("fresh reply"), cx);
                let new_reply_ts = v.cards[0]
                    .replies
                    .last()
                    .expect("new reply pushed")
                    .ts
                    .clone();
                assert_eq!(v.cards[0].root.latest_reply, Some(new_reply_ts.clone()));
                assert_eq!(v.cards[0].sort_key().1, new_reply_ts);
                assert_eq!(v.list_state.item_count(), v.rows.len());

                // remove_message on root also removes its key from self.expanded.
                v.expand(eng.clone(), root_ts.clone(), cx);
                assert!(v.expanded.contains(&(eng.clone(), root_ts.clone())));
                v.remove_message(&eng, &root_ts, cx);
                assert!(
                    !v.expanded.contains(&(eng.clone(), root_ts.clone())),
                    "removing root card must remove its key from expanded"
                );
                assert_eq!(v.list_state.item_count(), 0);

                // clear_for_workspace clears saved and resets list state cleanly.
                v.replace_saved(HashSet::from([root_ts.clone()]), cx);
                assert!(!v.saved.is_empty());
                v.show_local(crate::threads_cards::local_cards(&fixtures), cx);
                assert_eq!(v.list_state.item_count(), v.rows.len());
                assert!(!v.rows.is_empty());
            });
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.clear_for_workspace(fixtures.clone(), cx);
                assert!(v.saved.is_empty(), "clear_for_workspace must clear saved");
                assert!(v.rows.is_empty());
                assert_eq!(v.list_state.item_count(), 0);
            });
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn update_card_from_store_authoritative_deletion_removes_deleted_reply_on_collapsed_card(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let view_cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let cell = view_cell.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = ThreadsView::new(fixtures.clone(), window, cx);
            *cell.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = view_cell.borrow_mut().take().expect("mounted ThreadsView");

        let eng = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1760006000.000100");
        let mk = |ts: &str, text: &str| Message {
            channel: Some(eng.clone()),
            ts: Ts::from(ts),
            thread_ts: Some(root_ts.clone()),
            text: text.into(),
            ..Default::default()
        };
        let r1 = mk("1760006001.000100", "r1");
        let r2 = mk("1760006002.000100", "r2");
        let r3 = mk("1760006003.000100", "r3");

        cx.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![ThreadSubscription {
                            root: Message {
                                channel: Some(eng.clone()),
                                ts: root_ts.clone(),
                                text: "root".into(),
                                reply_count: Some(3),
                                ..Default::default()
                            },
                            latest_replies: vec![r1.clone(), r2, r3.clone()],
                            unread_replies: vec![],
                        }],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                assert!(
                    !v.expanded.contains(&(eng.clone(), root_ts.clone())),
                    "card must start collapsed"
                );
                assert_eq!(v.cards[0].replies.len(), 3);
                assert_eq!(v.cards[0].reply_total, 3);

                // Authoritative deletion on a collapsed card: root.reply_count drops from 3 to 2
                // and SQLite holds the complete 2 surviving replies [r1, r3].
                let mut updated_root = v.cards[0].root.clone();
                updated_root.reply_count = Some(2);
                v.update_card_from_store(&eng, &root_ts, Some(updated_root), vec![r1, r3], cx);
                assert!(!v.expanded.contains(&(eng, root_ts)));
                let texts: Vec<&str> = v.cards[0].replies.iter().map(|m| m.text.as_str()).collect();
                assert_eq!(
                    texts,
                    vec!["r1", "r3"],
                    "deleted reply r2 must be removed from collapsed card"
                );
                assert_eq!(
                    v.cards[0].reply_total, 2,
                    "reply_total must stay lowered to 2 after complete authoritative deletion"
                );
                assert_eq!(v.list_state.item_count(), v.rows.len());
            });
        });
    }

    #[gpui::test]
    fn activate_thread_scrolls_tall_expanded_card_reply_footer_into_view(cx: &mut TestAppContext) {
        use gpui_kit::VisualTestContext;
        use slackless_core::types::UserId;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let slot = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let win = cx.open_window(gpui::size(px(800.), px(260.)), move |window, cx| {
            let view = ThreadsView::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            gpui_kit::base::Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted ThreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        let general = ChannelId::from("C0GENERAL");
        let top_ts = Ts::from("1760100000.000100");
        let eng = ChannelId::from("C0ENG");
        let tall_ts = Ts::from("1760000000.000100");
        let replies: Vec<Message> = (1..=35_u64)
            .map(|i| Message {
                channel: Some(eng.clone()),
                ts: Ts::from(format!("{}.000100", 1_760_000_000 + i * 600)),
                thread_ts: Some(tall_ts.clone()),
                user: Some(UserId::from("U0OTHER")),
                text: format!("Tall thread reply #{i}"),
                ..Default::default()
            })
            .collect();
        let latest_reply = replies.last().expect("tall thread has replies").ts.clone();

        let footer_ix = vcx.update(|window, cx| {
            let footer_ix = view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(general),
                                    ts: top_ts,
                                    text: "Top card".into(),
                                    reply_count: Some(0),
                                    ..Default::default()
                                },
                                latest_replies: vec![],
                                unread_replies: vec![],
                            },
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(eng.clone()),
                                    ts: tall_ts.clone(),
                                    text: "Tall expanded thread root".into(),
                                    reply_count: Some(replies.len() as u32),
                                    latest_reply: Some(latest_reply),
                                    ..Default::default()
                                },
                                latest_replies: replies[replies.len() - 2..].to_vec(),
                                unread_replies: vec![],
                            },
                        ],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                v.expand(eng.clone(), tall_ts.clone(), cx);
                v.set_card_replies(&eng, &tall_ts, replies, cx);
                v.rows
                    .iter()
                    .position(|row| {
                        matches!(
                            row,
                            ThreadRow::ReplyFooter {
                                channel,
                                thread_ts,
                                ..
                            } if *channel == eng && *thread_ts == tall_ts
                        )
                    })
                    .expect("ReplyFooter row must exist for tall expanded card")
            });
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).list_state.logical_scroll_top().item_ix, 0);
            assert!(
                view.read(cx)
                    .list_state
                    .bounds_for_item(footer_ix)
                    .is_none(),
                "ReplyFooter (ix={footer_ix}) must start below the small viewport"
            );

            // Switching to the tall expanded card scrolls its ReplyFooter into view.
            view.update(cx, |v, cx| {
                v.activate_thread(&eng, &tall_ts, window, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            footer_ix
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let v = view.read(cx);
            assert_eq!(v.active_thread(), Some((eng.clone(), tall_ts.clone())));
            let top_after = v.list_state.logical_scroll_top().item_ix;
            assert!(
                top_after > 0,
                "activate_thread must scroll list_state down to reveal ReplyFooter (top={top_after})"
            );
            assert!(
                v.list_state.bounds_for_item(footer_ix).is_some(),
                "ReplyFooter (ix={footer_ix}) must be painted inside the visible viewport"
            );

            // Re-activating the already-active tall card after scrolling back to top also reveals
            // its ReplyFooter.
            view.update(cx, |v, _| {
                v.list_state.scroll_to(gpui::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
            });
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).list_state.logical_scroll_top().item_ix, 0);
            let vp = view.read(cx).list_state.viewport_bounds();
            assert!(
                view.read(cx)
                    .list_state
                    .bounds_for_item(footer_ix)
                    .is_none_or(|b| b.top() >= vp.bottom()),
                "ReplyFooter must be below the visible viewport after scrolling to top"
            );

            view.update(cx, |v, cx| {
                v.activate_thread(&eng, &tall_ts, window, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let vp_after = view.read(cx).list_state.viewport_bounds();
            assert!(
                view.read(cx).list_state.logical_scroll_top().item_ix > 0,
                "re-activating an already-active tall card must still scroll to its ReplyFooter"
            );
            assert!(
                view.read(cx)
                    .list_state
                    .bounds_for_item(footer_ix)
                    .is_some_and(|b| b.bottom() > vp_after.top() && b.top() < vp_after.bottom()),
                "ReplyFooter (ix={footer_ix}) must be painted inside the viewport after re-activation"
            );
        });
    }

    #[gpui::test]
    fn block_kit_state_and_callbacks_work_and_clear_on_workspace_switch(cx: &mut TestAppContext) {
        use gpui::Modifiers;
        use gpui_kit::VisualTestContext;
        use serde_json::json;
        use slackless_core::types::{Block, UserId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let eng = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1700092000.000100");
        let root = Message {
            channel: Some(eng.clone()),
            ts: root_ts.clone(),
            user: Some(UserId::from("U0OTHER")),
            text: "interactive threads block kit".into(),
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
                                "text": { "type": "plain_text", "text": "Approve" },
                                "value": "approve"
                            }]
                        }]
                    }),
                },
                Block::Unknown {
                    r#type: "input".into(),
                    raw: json!({
                        "type": "input",
                        "block_id": "b_ext",
                        "label": { "type": "plain_text", "text": "Owner" },
                        "element": {
                            "type": "external_select",
                            "action_id": "a_ext",
                            "placeholder": { "type": "plain_text", "text": "Pick owner" }
                        }
                    }),
                },
                Block::Unknown {
                    r#type: "context".into(),
                    raw: json!({
                        "type": "context",
                        "elements": [{
                            "type": "workflow",
                            "title": "Release",
                            "trigger": {
                                "id": "Ft09THREADS",
                                "url": "https://slack.com/shortcuts/Ft09THREADS/xyz"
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
        let slot: Rc<RefCell<Option<Entity<ThreadsView>>>> = Rc::new(RefCell::new(None));
        let slot_in = Rc::clone(&slot);
        let fx_in = fixtures.clone();

        let win = cx.open_window(gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = ThreadsView::new(fx_in, window, cx);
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
            cx.subscribe(&view, move |_, _, ev: &ThreadsEvent, _| {
                if let ThreadsEvent::MessageAction {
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
        let view = slot.borrow_mut().take().expect("mounted ThreadsView");
        let mut vcx = VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.show_local(
                    vec![ThreadCard {
                        channel: eng.clone(),
                        thread_ts: root_ts.clone(),
                        root,
                        replies: Vec::new(),
                        reply_total: 0,
                        unread: 0,
                        last_read: None,
                        list_item: None,
                    }],
                    cx,
                );
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // 1. Clicking checkbox twice toggles persisted BlockKitState: checked then unchecked.
        let chk_pt = vcx
            .debug_bounds("bk-1700092000.000100/act_blk/chk1-approve")
            .expect("checkbox rendered in ThreadsView")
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
                "first click must check option in BlockKitState"
            );
            assert_eq!(
                fired[1]["selected_options"].as_array().map(Vec::len),
                Some(0),
                "second click must toggle persisted BlockKitState back to unchecked"
            );
        }

        // 2. External select search button forwards suggestions with channel and ts.
        let ext_pt = vcx
            .debug_bounds("bk-ext-load-1700092000.000100/b_ext/a_ext")
            .expect("external_select button rendered in ThreadsView")
            .center();
        vcx.simulate_click(ext_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            suggests.borrow().as_slice(),
            &[(eng, root_ts, "a_ext".to_owned())],
            "ThreadsView must forward external_select suggestions"
        );

        // 3. Workflow chip info button invokes on_workflow_details (block ix=2, element n=0 -> 38).
        let wf_pt = vcx
            .debug_bounds("bk-wf-info-1700092000.000100-38")
            .expect("workflow info button rendered in ThreadsView")
            .center();
        vcx.simulate_click(wf_pt, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(wf_reqs.borrow().len(), 1);
        assert_eq!(
            wf_reqs.borrow()[0].trigger_id.as_deref(),
            Some("Ft09THREADS")
        );

        // 4. clear_for_workspace resets BlockKitState completely.
        vcx.update(|_, cx| {
            let kit = view.read(cx).block_kit_for_test();
            view.update(cx, |v, cx| {
                v.set_call_info(
                    "R0THREAD".into(),
                    slackless_core::api::CallInfo {
                        id: "R0THREAD".into(),
                        title: Some("Sync".into()),
                        ..Default::default()
                    },
                    cx,
                );
            });
            kit.update(cx, |k, _| {
                k.set_block_errors(HashMap::from([("b_ext".into(), "Required".into())]));
            });
            assert!(kit.read(cx).call_info("R0THREAD").is_some());
            assert!(kit.read(cx).block_error("b_ext").is_some());

            view.update(cx, |v, cx| v.clear_for_workspace(fixtures.clone(), cx));
            assert!(
                kit.read(cx).call_info("R0THREAD").is_none(),
                "clear_for_workspace must reset ThreadsView BlockKitState call info"
            );
            assert!(
                kit.read(cx).block_error("b_ext").is_none(),
                "clear_for_workspace must reset ThreadsView BlockKitState block errors"
            );
        });
    }

    /// Regression (Wave 23-2):
    /// 1. `/shrug` in ThreadsView produces rich-text blocks preserving mentions and emoji.
    /// 2. `start_edit` -> `save_edit` seeds from `Doc::to_draft()` and preserves underline styling.
    /// 3. `SubmitWithFiles` captures & resets `also_send` (`broadcast`) and rollback restores both
    ///    caption text and staged files (both active and switched-away cards).
    #[gpui::test]
    fn shrug_rich_text_inline_edit_underline_and_file_upload_broadcast_rollback(
        cx: &mut TestAppContext,
    ) {
        use gpui::{BorrowAppContext as _, Modifiers};
        use gpui_kit::base::Root;
        use slackless_core::types::rich_text::{RichTextContainer, RichTextElement};
        use slackless_core::types::{Block, UserId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.update_default_global::<crate::preferences::DisplayPrefs, _>(|_, _| {});
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let eng = fixtures.channels[0].id.clone();
        let me = fixtures.self_user.clone();
        let peer_id = fixtures
            .dms
            .iter()
            .find_map(|d| d.user.clone())
            .filter(|id| *id != me)
            .unwrap_or_else(|| UserId::from("U0ALICE"));
        let root_a = Ts::from("1760095000.000100");
        let root_b = Ts::from("1760095001.000100");
        let reply_ts = Ts::from("1760095000.000200");

        let underlined_content = crate::composer::content_of(
            &format!("<u>important</u> ping <@{}>", peer_id.as_str()),
            &fixtures,
        );
        let underlined_reply = Message {
            channel: Some(eng.clone()),
            ts: reply_ts.clone(),
            thread_ts: Some(root_a.clone()),
            user: Some(me.clone()),
            text: underlined_content.text.clone(),
            blocks: underlined_content.blocks.clone(),
            ..Default::default()
        };

        let view_slot: Rc<RefCell<Option<Entity<ThreadsView>>>> = Rc::new(RefCell::new(None));
        let slot_in = view_slot.clone();
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = ThreadsView::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = view_slot.borrow_mut().take().expect("mounted ThreadsView");

        let replies_emitted: Rc<RefCell<Vec<MessageContent>>> = Rc::new(RefCell::new(Vec::new()));
        let edits_emitted: Rc<RefCell<Vec<MessageContent>>> = Rc::new(RefCell::new(Vec::new()));
        let r_in = replies_emitted.clone();
        let e_in = edits_emitted.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&view, move |_, event, _| match event {
                ThreadsEvent::Reply { content, .. } => r_in.borrow_mut().push(content.clone()),
                ThreadsEvent::EditMessage { content, .. } => {
                    e_in.borrow_mut().push(content.clone());
                }
                _ => {}
            })
        });

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(eng.clone()),
                                    ts: root_a.clone(),
                                    user: Some(me.clone()),
                                    text: "thread A".into(),
                                    reply_count: Some(1),
                                    ..Default::default()
                                },
                                latest_replies: vec![underlined_reply.clone()],
                                unread_replies: vec![],
                            },
                            ThreadSubscription {
                                root: Message {
                                    channel: Some(eng.clone()),
                                    ts: root_b.clone(),
                                    user: Some(me.clone()),
                                    text: "thread B".into(),
                                    reply_count: Some(0),
                                    ..Default::default()
                                },
                                latest_replies: vec![],
                                unread_replies: vec![],
                            },
                        ],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );
                v.activate_thread(&eng, &root_a, window, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // 1. `/shrug` with a mention and emoji emits rich_text blocks (not plain text only).
        vcx.update(|_, cx| {
            let composer = view.read(cx).composer.clone();
            let inv = crate::slash::parse(&format!("/shrug hi <@{}> :rocket:", peer_id.as_str()))
                .expect("parse /shrug");
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SlashCommand(inv));
            });
        });
        vcx.run_until_parked();
        {
            let sent = replies_emitted.borrow();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].text.contains("¯\\_(ツ)_/¯"));
            let has_user_and_emoji = sent[0].blocks.iter().any(|b| match b {
                Block::RichText(rt) => rt.elements.iter().any(|c| match c {
                    RichTextContainer::Section(sec) => {
                        let has_user = sec
                            .elements
                            .iter()
                            .any(|el| matches!(el, RichTextElement::User { .. }));
                        let has_emoji = sec
                            .elements
                            .iter()
                            .any(|el| matches!(el, RichTextElement::Emoji { .. }));
                        has_user && has_emoji
                    }
                    _ => false,
                }),
                _ => false,
            });
            assert!(
                has_user_and_emoji,
                "/shrug in ThreadsView must preserve rich_text mention and emoji blocks: {:?}",
                sent[0]
            );
        }

        // 2. `start_edit` -> `save_edit` preserves underline formatting via `Doc::to_draft()`.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.start_edit(eng.clone(), &underlined_reply, window, cx);
                let seeded = v
                    .editing
                    .as_ref()
                    .map(|(_, _, input, _)| input.read(cx).value().to_string())
                    .expect("edit input seeded");
                assert!(
                    seeded.contains("<u>important</u>"),
                    "start_edit must seed from Doc::to_draft() with <u>...</u>: {seeded:?}"
                );
                v.save_edit(cx);
            });
        });
        vcx.run_until_parked();
        {
            let edits = edits_emitted.borrow();
            assert_eq!(edits.len(), 1);
            let has_underline = edits[0].blocks.iter().any(|b| match b {
                Block::RichText(rt) => rt.elements.iter().any(|c| match c {
                    RichTextContainer::Section(sec) => sec.elements.iter().any(|el| match el {
                        RichTextElement::Text(t) => {
                            t.text.contains("important")
                                && t.style.as_ref().is_some_and(|s| s.underline)
                        }
                        _ => false,
                    }),
                    _ => false,
                }),
                _ => false,
            });
            assert!(
                has_underline,
                "save_edit must preserve underline rich_text styling: {:?}",
                edits[0]
            );
        }

        // 3. Tick "Also send to", submit files -> `take_pending_upload_broadcast()` returns true
        //    then resets to false for the next upload.
        let also_pt = vcx
            .debug_bounds("also-send")
            .expect("also-send checkbox rendered in ThreadsView")
            .center();
        vcx.simulate_click(also_pt, Modifiers::default());
        vcx.run_until_parked();

        let att = PendingAttachment {
            id: 91,
            filename: "spec.txt".into(),
            bytes: b"data".to_vec(),
            preview: None,
        };
        vcx.update(|_, cx| {
            let composer = view.read(cx).composer.clone();
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("upload caption")),
                    files: vec![att.clone()],
                });
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("second upload")),
                    files: vec![att.clone()],
                });
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            view.update(cx, |v, _| {
                assert!(
                    v.take_pending_upload_broadcast(),
                    "first file upload must capture also_send=true"
                );
                assert!(
                    !v.take_pending_upload_broadcast(),
                    "second file upload must see checkbox reset to false"
                );
            });
        });

        // 4. Rolling back a file upload restores BOTH caption text and staged files on the active
        //    card, AND preserves both across card switches.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.rollback_pending_reply(&eng, &root_a, "ghp_upload_secret", cx);
                v.restore_reply_attachments(&eng, &root_a, vec![att.clone()], cx);
                assert_eq!(v.composer.read(cx).text(), "ghp_upload_secret");
                assert_eq!(v.composer.read(cx).attachments().len(), 1);
                assert_eq!(v.composer.read(cx).attachments()[0].filename, "spec.txt");

                // Switch to card B, then roll back an upload for card A -> preserved until return.
                v.composer.update(cx, |c, cx| {
                    c.load_draft("", cx);
                });
                v.activate_thread(&eng, &root_b, window, cx);
                v.rollback_pending_reply(&eng, &root_a, "switched caption", cx);
                v.restore_reply_attachments(&eng, &root_a, vec![att.clone()], cx);
                assert_eq!(v.composer.read(cx).text(), "");
                v.activate_thread(&eng, &root_a, window, cx);
                assert_eq!(v.composer.read(cx).text(), "switched caption");
                assert!(
                    v.composer
                        .read(cx)
                        .attachments()
                        .iter()
                        .any(|a| a.filename == "spec.txt"),
                    "switching back to card A must restore staged attachments"
                );
            });
        });
    }

    /// Regression (Wave 23R-3):
    /// 1. Switching thread cards preserves staged file attachments per card.
    /// 2. `discard_pending_optimistic` immediately removes synthetic optimistic replies on
    ///    uncached/collapsed cards (decrementing `reply_total` and restoring `latest_reply`),
    ///    while confirmed echoes via `update_card_from_store` clear `pending_optimistic` without
    ///    duplicating replies.
    #[gpui::test]
    fn switching_cards_preserves_staged_files_and_discard_pending_optimistic_rolls_back(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::base::Root;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let eng = fixtures.channels[0].id.clone();
        let me = fixtures.self_user.clone();
        let root_a = Ts::from("1700040000.000100");
        let existing_reply_ts = Ts::from("1700040000.000150");
        let root_b = Ts::from("1700040000.000200");

        let card_a_root = Message {
            channel: Some(eng.clone()),
            ts: root_a.clone(),
            user: Some(me.clone()),
            text: "card A root".into(),
            reply_count: Some(1),
            latest_reply: Some(existing_reply_ts.clone()),
            ..Default::default()
        };
        let card_a_reply = Message {
            channel: Some(eng.clone()),
            ts: existing_reply_ts.clone(),
            thread_ts: Some(root_a.clone()),
            user: Some(me.clone()),
            text: "existing reply".into(),
            ..Default::default()
        };
        let card_b_root = Message {
            channel: Some(eng.clone()),
            ts: root_b.clone(),
            user: Some(me.clone()),
            text: "card B root".into(),
            ..Default::default()
        };

        let slot: Rc<RefCell<Option<Entity<ThreadsView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let v = ThreadsView::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(v.clone());
            Root::new(v, window, cx)
        });
        let view = slot.borrow_mut().take().expect("mounted ThreadsView");

        let att = PendingAttachment {
            id: 101,
            filename: "capture.png".into(),
            bytes: b"png".to_vec(),
            preview: None,
        };

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.set_remote(
                    SlackThreads {
                        threads: vec![
                            slackless_core::api::ThreadSubscription {
                                root: card_a_root.clone(),
                                latest_replies: vec![card_a_reply.clone()],
                                unread_replies: vec![],
                            },
                            slackless_core::api::ThreadSubscription {
                                root: card_b_root.clone(),
                                latest_replies: vec![],
                                unread_replies: vec![],
                            },
                        ],
                        has_more: false,
                        total_unread_replies: 0,
                    },
                    cx,
                );

                // 1. Staged files on card A survive switching to card B and back to card A.
                v.activate_thread(&eng, &root_a, window, cx);
                v.composer
                    .update(cx, |c, cx| c.load_draft("draft on A", cx));
                v.restore_reply_attachments(&eng, &root_a, vec![att.clone()], cx);
                assert_eq!(v.composer.read(cx).attachments().len(), 1);

                v.activate_thread(&eng, &root_b, window, cx);
                assert!(v.composer.read(cx).attachments().is_empty());

                v.activate_thread(&eng, &root_a, window, cx);
                assert_eq!(v.composer.read(cx).text(), "draft on A");
                let restored = v.composer.read(cx).attachments();
                assert_eq!(
                    restored.len(),
                    1,
                    "switching cards must preserve staged attachments on card A"
                );
                assert_eq!(restored[0].filename, "capture.png");

                // 2. Optimistic reply on collapsed uncached card A is removed by
                //    `discard_pending_optimistic`, restoring `reply_total` and `latest_reply`.
                assert!(!v.expanded.contains(&(eng.clone(), root_a.clone())));
                v.reply(MessageContent::plain("phantom failed reply"), cx);
                let card_a = v
                    .cards
                    .iter()
                    .find(|c| c.channel == eng && c.thread_ts == root_a)
                    .expect("card A present");
                assert_eq!(card_a.replies.len(), 2);
                assert_eq!(card_a.reply_total, 2);
                assert!(v.pending_optimistic.contains_key(&(eng.clone(), root_a.clone())));

                v.discard_pending_optimistic(cx);
                let card_a = v
                    .cards
                    .iter()
                    .find(|c| c.channel == eng && c.thread_ts == root_a)
                    .expect("card A present after discard");
                assert_eq!(
                    card_a.replies.len(),
                    1,
                    "discard_pending_optimistic must strip synthetic reply on collapsed uncached card"
                );
                assert_eq!(card_a.reply_total, 1);
                assert_eq!(
                    card_a.root.latest_reply.as_ref(),
                    Some(&existing_reply_ts),
                    "discard_pending_optimistic must restore latest_reply"
                );
                assert!(v.pending_optimistic.is_empty());

                // 3. Confirmed echo via `update_card_from_store` clears `pending_optimistic`
                //    and replaces the synthetic reply without duplication.
                v.reply(MessageContent::plain("confirmed reply"), cx);
                assert_eq!(v.pending_optimistic.len(), 1);
                let echoed_ts = Ts::from("1700040001.000500");
                let echoed = Message {
                    channel: Some(eng.clone()),
                    ts: echoed_ts.clone(),
                    thread_ts: Some(root_a.clone()),
                    user: Some(me.clone()),
                    text: "confirmed reply".into(),
                    ..Default::default()
                };
                let mut updated_root = card_a_root.clone();
                updated_root.reply_count = Some(2);
                updated_root.latest_reply = Some(echoed_ts.clone());
                v.update_card_from_store(
                    &eng,
                    &root_a,
                    Some(updated_root),
                    vec![card_a_reply.clone(), echoed],
                    cx,
                );
                assert!(
                    v.pending_optimistic.is_empty(),
                    "confirmed store echo must clear pending_optimistic"
                );
                let card_a = v
                    .cards
                    .iter()
                    .find(|c| c.channel == eng && c.thread_ts == root_a)
                    .expect("card A present after confirm");
                assert_eq!(
                    card_a.replies.len(),
                    2,
                    "confirmed store echo must replace synthetic reply without duplicating"
                );
                assert!(card_a.replies.iter().any(|m| m.ts == echoed_ts));
            });
        });
    }
}
