//! Right-hand thread panel: the root message, its replies and a dedicated reply composer.
//!
//! Messages render through [`crate::messages::message_row`] (the shared card renderer), so the
//! thread column and the transcript column render identically; the interactive layer comes from
//! [`crate::actions`], shared with the transcript (gpui-kit-guide section 6):
//!
//! - reaction chips that toggle the signed-in user's reaction on click, plus an add-reaction
//!   control; picking from the emoji picker goes through the root
//!   ([`ThreadPanelEvent::PickReaction`], then [`ThreadPanel::add_reaction`]);
//! - the hover action bar and a right-click `ContextMenu` sharing one action set: Add
//!   reaction, Reply in thread, Copy link (clipboard + toast), Forward, Save for later and
//!   Remind me (handed to the root's Later list), Mark unread (New divider above the chosen message), and Edit (inline draft in place of the
//!   row) / Delete for the signed-in user's messages;
//! - a "Replying in thread" hint above the composer while the reply box is summoned.
//!
//! Design tokens: colors and fonts come from the active gpui-kit theme via `cx.theme()`.
//! Spacing rides the 4px utility scale; the only layout constants are the avatar metrics
//! copied from `messages.rs`. Typography: body at `text_sm`, meta text at `text_xs`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ListAlignment, ListOffset, ListState, ParentElement as _,
    Pixels, Point, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, list, px,
};
use slackless_core::api::MessageContent;
use slackless_core::types::{ChannelId, Message, Ts, UserId};

use crate::actions::{self, ActionHandler, ActionSet, MessageAction, MessageChange};
use crate::blockkit::BlockKitState;
use crate::composer::{
    AlsoSendTarget, Composer, ComposerEvent, ContextBar, PendingAttachment, TypingNames,
};
use crate::emoji::EmojiChoice;
use crate::fixtures::Fixtures;
use crate::later::SaveRequest;
use crate::messages::{
    BodyCache, DeletedRow, LinkHandler, LinkTarget, editing_avatar, message_row_in_thread_cached,
    same_group,
};
use crate::slash::{Invocation, SlashKind};

pub enum ThreadPanelEvent {
    Close,
    /// The user is typing a reply: the root tells the thread.
    Typing,
    /// A message's avatar or name was clicked: show that user's profile.
    OpenProfile(UserId),
    /// A thread image was clicked: the root opens the image viewer over the thread's
    /// `images`, at `index`.
    OpenImage {
        channel: ChannelId,
        images: Rc<Vec<crate::image_viewer::ViewerImage>>,
        index: usize,
    },
    /// A link in message text was clicked: profile, channel, thread or URL (permalinks
    /// resolved in-app by the root).
    OpenLink(LinkTarget),
    /// Forward this message (its permalink): the root opens New message with it drafted.
    Forward(String),
    /// Open the local SQLite revision history inspector for `(channel, ts)`.
    ViewHistory {
        channel: ChannelId,
        ts: Ts,
    },
    /// Add this message to a Slack List (`lists.addToList`, `F-COLLAB-231`).
    AddToList {
        channel: ChannelId,
        ts: Ts,
    },
    /// Export the open thread (root + replies) to Markdown (`markdown = true`) or JSON.
    Export {
        channel: ChannelId,
        thread_ts: Ts,
        markdown: bool,
    },
    /// Summarize the open thread (root + replies) using the configured local/BYO-key AI provider.
    Summarize {
        channel: ChannelId,
        thread_ts: Ts,
    },
    /// Broadcast an existing thread reply back into the parent channel (`F-CORE-106`).
    SendToChannel {
        channel: ChannelId,
        thread_ts: Ts,
        content: MessageContent,
    },
    /// A huddle card's "Join huddle" button was clicked in the thread panel.
    JoinHuddle(ChannelId),
    /// The header menu followed or unfollowed the open thread (already shown here); the root
    /// tells Slack. `last_read` is the thread's newest message.
    SetSubscribed {
        channel: ChannelId,
        thread_ts: Ts,
        last_read: Ts,
        subscribed: bool,
    },
    /// User marked a message inside the thread unread; move the thread's read cursor back to `ts`.
    MarkThreadRead {
        channel: ChannelId,
        thread_ts: Ts,
        ts: Ts,
    },
    /// The user reacted to, edited or deleted a message of the open thread (already shown
    /// here); the root posts the change to Slack.
    Changed {
        channel: ChannelId,
        change: MessageChange,
    },
    /// The user replied; the panel has already shown the reply locally. `broadcast`: "Also
    /// send to" was ticked, so the reply posts to the conversation too.
    Reply {
        channel: ChannelId,
        thread_ts: Ts,
        content: MessageContent,
        broadcast: bool,
    },
    /// The user replied with attached files (and optional message text). `broadcast`: "Also
    /// send to" was ticked, so the upload posts to the parent conversation too.
    ReplyWithFiles {
        channel: ChannelId,
        thread_ts: Ts,
        content: Option<MessageContent>,
        files: Vec<PendingAttachment>,
        broadcast: bool,
    },
    /// An add-reaction control asked for the emoji picker at `position`; the root routes the
    /// pick back through [`ThreadPanel::add_reaction`].
    PickReaction {
        ts: Ts,
        position: Point<Pixels>,
    },
    /// The reply composer's emoji button asked for the picker; picks come back through
    /// [`ThreadPanel::insert_emoji`].
    PickEmoji(Point<Pixels>),
    /// `+` -> `GIF` in the reply composer: open the picker on the GIFs tab.
    PickGif(Point<Pixels>),
    /// The inline edit composer's emoji button asked for the picker; picks come back through
    /// [`ThreadPanel::insert_edit_emoji`].
    PickEditEmoji(Point<Pixels>),
    /// A slash command other than /shrug (which replies in the thread) was sent from the
    /// reply composer; the root dispatches it.
    SlashCommand(Invocation),
    /// The reply composer scheduled a thread reply for later.
    Schedule {
        channel: ChannelId,
        thread_ts: Ts,
        text: String,
        when: crate::drafts::SendLater,
    },
    /// Open the open thread in a separate native GPUI window (`F-CORE-109`).
    PopOut {
        channel: ChannelId,
        thread_ts: Ts,
    },
    /// The reply composer asked for the Custom Schedule Send dialog.
    ScheduleCustom {
        channel: ChannelId,
        thread_ts: Ts,
        text: String,
    },
    /// Save for later / Remind me / unsave; the root keeps the Later list.
    Later(SaveRequest),
    /// Retry a durable V13 outbox reply shown inline at the bottom of this thread.
    RetryOutbox(i64),
    /// Discard a durable V13 outbox reply shown inline at the bottom of this thread.
    DiscardOutbox(i64),
    /// A thread reply draft changed (saved, updated, or cleared) and should be synced to Slack.
    SyncDraft {
        channel: ChannelId,
        thread_ts: Ts,
        text: String,
    },
}

/// Avatar chip size and the text-column inset (avatar plus its gap), mirroring `messages.rs`
/// so reaction chips align with the message text column.
const AVATAR_SIZE: f32 = 36.;
const AVATAR_GAP: f32 = 12.;
const TEXT_INSET: f32 = AVATAR_SIZE + AVATAR_GAP;

/// Recently opened threads cached in memory so reopening a thread renders on frame 0.
const THREAD_CACHE_MAX: usize = 16;

type CachedThread = (Option<Rc<Message>>, Vec<Rc<Message>>);

/// Virtualized row descriptors for [`ThreadPanel`]'s GPUI `ListState`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ThreadListItem {
    NewDivider,
    Root(Ts),
    LoadingReplies,
    RepliesDivider {
        reply_count: usize,
        new_count: usize,
    },
    Reply {
        index: usize,
        ts: Ts,
        grouped: bool,
    },
    EmptyState,
}

impl ThreadListItem {
    /// Compare logical row identity for surgical `ListState` splicing.
    ///
    /// Ignores `Reply::index` so deleting/inserting an earlier reply only splices the changed slot
    /// while preserving later replies' measured heights and scroll anchor, whereas replacing a
    /// reply at the same index with a different `Ts` invalidates that row.
    fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::NewDivider, Self::NewDivider)
            | (Self::LoadingReplies, Self::LoadingReplies)
            | (Self::EmptyState, Self::EmptyState) => true,
            (Self::Root(a), Self::Root(b)) => a == b,
            (
                Self::RepliesDivider {
                    reply_count: a_rc,
                    new_count: a_nc,
                },
                Self::RepliesDivider {
                    reply_count: b_rc,
                    new_count: b_nc,
                },
            ) => a_rc == b_rc && a_nc == b_nc,
            (
                Self::Reply {
                    ts: a_ts,
                    grouped: a_g,
                    ..
                },
                Self::Reply {
                    ts: b_ts,
                    grouped: b_g,
                    ..
                },
            ) => a_ts == b_ts && a_g == b_g,
            _ => false,
        }
    }
}

/// Payload forwarded when a Block Kit `external_select` / legacy external attachment menu inside
/// [`ThreadPanel`] requests live `blocks.suggestions` / `chat.attachmentSuggestion` options.
pub struct ThreadBlockSuggestions {
    pub channel: ChannelId,
    pub message_ts: Ts,
    pub bot: slackless_core::types::BotId,
    pub app_id: String,
    pub team: Option<slackless_core::types::TeamId>,
    pub is_ephemeral: bool,
    pub request: crate::blockkit::SuggestRequest,
}

pub type ThreadSuggestHandler = Rc<dyn Fn(ThreadBlockSuggestions, &mut App)>;

/// Build the [`MessageContent`] payload when broadcasting an existing thread reply back into its
/// parent channel (`F-CORE-106`), preserving original `blocks` and `attachments` instead of
/// rebuilding from plain `text` alone.
pub(crate) fn broadcast_content_of(reply: &Message, fixtures: &Fixtures) -> MessageContent {
    if !reply.blocks.is_empty() {
        MessageContent {
            text: reply.text.clone(),
            blocks: reply.blocks.clone(),
            attachments: reply.attachments.clone(),
        }
    } else if reply.text.is_empty() && !reply.attachments.is_empty() {
        MessageContent {
            text: String::new(),
            blocks: Vec::new(),
            attachments: reply.attachments.clone(),
        }
    } else {
        let mut content = crate::composer::content_of(&reply.text, fixtures);
        content.attachments = reply.attachments.clone();
        content
    }
}

pub struct ThreadPanel {
    fixtures: Arc<Fixtures>,
    /// `(channel, root ts)` of the open thread.
    thread: Option<(ChannelId, Ts)>,
    root: Option<Rc<Message>>,
    replies: Vec<Rc<Message>>,
    /// True while waiting for the first SQLite/remote replies load on an uncached live thread.
    loading: bool,
    /// Bounded LRU cache of `(root, replies)` per `(channel, thread_ts)`.
    cache: std::collections::HashMap<(ChannelId, Ts), CachedThread>,
    cache_lru: Vec<(ChannelId, Ts)>,
    /// Unsent per-thread reply drafts keyed by `(channel, thread_ts)`.
    drafts: std::collections::HashMap<(ChannelId, Ts), String>,
    /// Staged file attachments preserved per thread when a guard-canceled upload happened while
    /// another thread (or no thread) was open.
    draft_attachments: std::collections::HashMap<(ChannelId, Ts), Vec<PendingAttachment>>,
    /// Last draft text synced to (or merged from) Slack cloud per `(channel, thread_ts)`, used to
    /// suppress redundant `ThreadPanelEvent::SyncDraft` emissions when a draft is unchanged.
    synced_drafts: std::collections::HashMap<(ChannelId, Ts), String>,
    /// Whether the "Replying in thread" hint above the composer shows (Reply in thread action).
    reply_hint: bool,
    /// Message currently edited in place; its WYSIWYG draft lives in `edit_composer`.
    editing: Option<Ts>,
    edit_composer: Entity<Composer>,
    /// Fixture-mode unread marker: the New divider renders above this message.
    unread_after: Option<Ts>,
    /// Messages saved for later (fixture mode: in memory).
    saved: HashSet<Ts>,
    /// Per-message expand/collapse overrides for deleted thread replies.
    toggled_deleted: HashSet<Ts>,
    composer: Entity<Composer>,
    /// Virtualized list state for the thread body, keeping layout O(visible).
    list_state: ListState,
    /// Precomputed item descriptors backing `list_state`.
    list_items: Vec<ThreadListItem>,
    /// `DisplayPrefs::show_deleted_messages` snapshot used to build `list_items`.
    list_show_deleted: bool,
    /// Cached parsed message bodies keyed by `Rc<Message>` allocation.
    bodies: RefCell<BodyCache>,
    /// Interactive Block Kit control state for blocks rendered in this thread.
    kit: Entity<BlockKitState>,
    /// A reply permalink's message, scrolled into view once it is loaded.
    reveal: Option<Ts>,
    /// Target message persistently highlighted with Slack's yellow wash (e.g. opened from an
    /// Activity thread row).
    highlighted: Option<Ts>,
    /// Show the parent channel/DM beside `"Thread"` in the header (true when rendered standalone
    /// in the Activity split pane, where no channel column sits beside the thread).
    show_channel_context: bool,
    /// Durable V13 outbox items for the active workspace (filtered to this thread on render).
    outbox: Vec<slackless_core::store::OutboxItem>,
    /// True when the live workspace RTM connection is offline (skips optimistic local echo so
    /// the inline outbox card does not duplicate the reply).
    offline: bool,
    /// Synthetic `(channel, thread_ts, optimistic_ts)` replies pushed locally by `reply()`, so
    /// `rollback_pending_reply` only removes an optimistic echo that was actually inserted.
    pending_optimistic: Vec<(ChannelId, Ts, Ts)>,
    /// Pre-edit snapshot captured in `save_edit` immediately before `actions::apply_edit`,
    /// consumed by `App::post_change_in` so canceling a secret guard restores the exact original.
    pre_edit_backup: Option<(ChannelId, Ts, Message)>,
    /// Optional Block Kit callback for live `external_select` suggestions in threads.
    on_block_suggestions: Option<ThreadSuggestHandler>,
    /// Optional Block Kit callback for opening the Workflow Details dialog from threads.
    on_workflow_details: Option<crate::blockkit::WorkflowDetailsHandler>,
    /// Optional Block Kit callback for hydrating `call` blocks via `calls.info` in threads.
    on_call_refresh: Option<crate::blockkit::CallRefreshHandler>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ThreadPanelEvent> for ThreadPanel {}

impl ThreadPanel {
    /// Focus the thread reply composer (used by `F6` / `Shift+F6` pane focus cycling).
    pub(crate) fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |c, cx| c.focus_input(window, cx));
    }

    pub fn new(
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut gpui_kit::gpui::App,
    ) -> Entity<ThreadPanel> {
        cx.new(|cx| {
            let composer = Composer::new("Reply to thread…".into(), fixtures.clone(), window, cx);
            composer.update(cx, |composer, cx| composer.set_scheduling(true, cx));
            let edit_composer = Composer::new_edit(fixtures.clone(), window, cx);
            let kit = cx.new(|_| BlockKitState::default());
            let subscriptions = vec![
                cx.observe(&kit, |_, _, cx| cx.notify()),
                cx.subscribe_in(
                    &composer,
                    window,
                    |this: &mut ThreadPanel, _, event: &ComposerEvent, window, cx| match event {
                        ComposerEvent::Submit(content) => this.reply(content.clone(), cx),
                        ComposerEvent::SubmitWithFiles { content, files } => {
                            if let Some((channel, thread_ts)) = this.thread.clone() {
                                let key = (channel.clone(), thread_ts.clone());
                                this.drafts.remove(&key);
                                this.draft_attachments.remove(&key);
                                this.emit_draft_sync(key, String::new(), cx);
                                this.reply_hint = false;
                                let broadcast = this
                                    .composer
                                    .update(cx, |composer, cx| composer.take_also_send(cx));
                                cx.emit(ThreadPanelEvent::ReplyWithFiles {
                                    channel,
                                    thread_ts,
                                    content: content.clone(),
                                    files: files.clone(),
                                    broadcast,
                                });
                            }
                        }
                        ComposerEvent::OpenEmojiPicker(position) => {
                            cx.emit(ThreadPanelEvent::PickEmoji(*position));
                        }
                        ComposerEvent::OpenGifPicker(position) => {
                            cx.emit(ThreadPanelEvent::PickGif(*position));
                        }
                        ComposerEvent::SlashCommand(invocation) => {
                            match invocation.command.map(|command| command.kind) {
                                Some(SlashKind::Shrug) => {
                                    let text = crate::composer::format_shrug(&invocation.args);
                                    let content =
                                        crate::composer::content_of(&text, &this.fixtures);
                                    this.reply(content, cx);
                                }
                                _ => cx.emit(ThreadPanelEvent::SlashCommand(invocation.clone())),
                            }
                        }
                        ComposerEvent::Schedule { text, when } => {
                            if let Some((channel, thread_ts)) = this.thread.clone() {
                                let key = (channel.clone(), thread_ts.clone());
                                this.drafts.remove(&key);
                                this.emit_draft_sync(key, String::new(), cx);
                                cx.emit(ThreadPanelEvent::Schedule {
                                    channel,
                                    thread_ts,
                                    text: text.clone(),
                                    when: *when,
                                });
                            }
                        }
                        ComposerEvent::ScheduleCustom(text) => {
                            if let Some((channel, thread_ts)) = this.thread.clone() {
                                cx.emit(ThreadPanelEvent::ScheduleCustom {
                                    channel,
                                    thread_ts,
                                    text: text.clone(),
                                });
                            }
                        }
                        ComposerEvent::Cancel => {}
                        ComposerEvent::EditLast => this.edit_last_reply(window, cx),
                        ComposerEvent::Typing => cx.emit(ThreadPanelEvent::Typing),
                    },
                ),
                cx.subscribe(
                    &edit_composer,
                    |this: &mut ThreadPanel, _, event: &ComposerEvent, cx| match event {
                        ComposerEvent::Submit(content) => this.save_edit(content.clone(), cx),
                        ComposerEvent::Cancel => this.cancel_edit(cx),
                        ComposerEvent::OpenEmojiPicker(position) => {
                            cx.emit(ThreadPanelEvent::PickEditEmoji(*position));
                        }
                        ComposerEvent::OpenGifPicker(_)
                        | ComposerEvent::SlashCommand(_)
                        | ComposerEvent::SubmitWithFiles { .. }
                        | ComposerEvent::Schedule { .. }
                        | ComposerEvent::ScheduleCustom(_)
                        | ComposerEvent::EditLast
                        | ComposerEvent::Typing => {}
                    },
                ),
            ];
            let mut panel = ThreadPanel {
                fixtures,
                thread: None,
                root: None,
                replies: Vec::new(),
                loading: false,
                cache: std::collections::HashMap::new(),
                cache_lru: Vec::new(),
                drafts: std::collections::HashMap::new(),
                draft_attachments: std::collections::HashMap::new(),
                synced_drafts: std::collections::HashMap::new(),
                reply_hint: false,
                editing: None,
                edit_composer,
                unread_after: None,
                saved: HashSet::new(),
                toggled_deleted: HashSet::new(),
                composer,
                list_state: ListState::new(0, ListAlignment::Top, px(400.)),
                list_items: Vec::new(),
                list_show_deleted: false,
                bodies: RefCell::default(),
                kit,
                reveal: None,
                highlighted: None,
                show_channel_context: false,
                outbox: Vec::new(),
                offline: false,
                pending_optimistic: Vec::new(),
                pre_edit_backup: None,
                on_block_suggestions: None,
                on_workflow_details: None,
                on_call_refresh: None,
                _subscriptions: subscriptions,
            };
            panel.sync_list(false, true);
            panel
        })
    }

    /// Wire live `blocks.suggestions` / `chat.attachmentSuggestion` fetching for Block Kit
    /// `external_select` elements rendered inside the thread panel.
    pub fn set_block_suggestions_handler(&mut self, handler: ThreadSuggestHandler) {
        self.on_block_suggestions = Some(handler);
    }

    /// Deliver fetched `blocks.suggestions` options into the thread panel's Block Kit state.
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

    /// Wire the Workflow Details dialog callback for workflow buttons and chips in threads.
    pub fn set_workflow_details_handler(
        &mut self,
        handler: crate::blockkit::WorkflowDetailsHandler,
    ) {
        self.on_workflow_details = Some(handler);
    }

    /// Wire live `calls.info` hydration for `call` blocks rendered inside threads.
    pub fn set_call_refresh_handler(&mut self, handler: crate::blockkit::CallRefreshHandler) {
        self.on_call_refresh = Some(handler);
    }

    /// Store a hydrated `calls.info` payload in the thread panel's Block Kit state.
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

    /// Update the workspace's durable V13 outbox snapshot shown inline at the bottom of the thread.
    pub fn set_outbox(
        &mut self,
        items: Vec<slackless_core::store::OutboxItem>,
        cx: &mut Context<Self>,
    ) {
        self.outbox = items;
        cx.notify();
    }

    /// Track live connection offline state so offline replies render exclusively via outbox cards.
    pub fn set_offline(&mut self, offline: bool, cx: &mut Context<Self>) {
        if self.offline != offline {
            self.offline = offline;
            cx.notify();
        }
    }

    /// Clear per-message deleted overrides when the global setting changes.
    pub fn reset_deleted_overrides(&mut self, cx: &mut Context<Self>) {
        let had = std::mem::take(&mut self.toggled_deleted);
        for ts in &had {
            self.invalidate_item_for_ts(ts);
        }
        cx.notify();
    }

    fn toggle_deleted(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        if !self.toggled_deleted.remove(ts) {
            self.toggled_deleted.insert(ts.clone());
        }
        self.invalidate_item_for_ts(ts);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_saved_for_test(&self, ts: &Ts) -> bool {
        self.saved.contains(ts)
    }

    #[cfg(test)]
    pub(crate) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    #[cfg(test)]
    pub(crate) fn toggle_deleted_for_test(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        self.toggle_deleted(ts, cx);
    }

    #[cfg(test)]
    pub(crate) fn is_deleted_expanded_for_test(&self, ts: &Ts) -> bool {
        self.toggled_deleted.contains(ts)
    }

    #[cfg(test)]
    pub(crate) fn run_action_for_test(
        &mut self,
        ts: &Ts,
        action: MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_action(ts, action, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn block_kit_for_test(&self) -> Entity<BlockKitState> {
        self.kit.clone()
    }

    #[cfg(test)]
    pub(crate) fn block_suggestions_handler_for_test(&self) -> Option<ThreadSuggestHandler> {
        self.on_block_suggestions.clone()
    }

    /// Live refresh: the open thread stays open, drawn from `fixtures`.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| {
            composer.set_fixtures(fixtures.clone(), cx)
        });
        self.edit_composer.update(cx, |composer, cx| {
            composer.set_fixtures(fixtures.clone(), cx)
        });
        if !self.fixtures.shares_data(&fixtures) {
            self.bodies.borrow_mut().clear();
        }
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Show the conversation's context bar (Slack Connect notice) over the reply composer.
    pub fn set_context_bar(&mut self, bar: Option<ContextBar>, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.set_context_bar(bar, cx));
    }

    /// Forward the Enter-to-send preference to the reply and edit composers.
    pub fn set_enter_sends(&mut self, enter_sends: bool, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.set_enter_sends(enter_sends, cx));
        self.edit_composer
            .update(cx, |composer, cx| composer.set_enter_sends(enter_sends, cx));
    }

    /// Record a draft text change for `key` if it differs from the last cloud-synced value,
    /// returning `Some((channel, thread_ts, normalized_text))` when a cloud sync is needed.
    fn take_draft_sync(
        &mut self,
        key: (ChannelId, Ts),
        text: String,
    ) -> Option<(ChannelId, Ts, String)> {
        let normalized = if text.trim().is_empty() {
            String::new()
        } else {
            text
        };
        let prev = self.synced_drafts.get(&key).map_or("", String::as_str);
        if normalized == prev {
            return None;
        }
        if normalized.is_empty() {
            self.synced_drafts.remove(&key);
        } else {
            self.synced_drafts.insert(key.clone(), normalized.clone());
        }
        Some((key.0, key.1, normalized))
    }

    fn emit_draft_sync(&mut self, key: (ChannelId, Ts), text: String, cx: &mut Context<Self>) {
        if let Some((channel, thread_ts, text)) = self.take_draft_sync(key, text) {
            cx.emit(ThreadPanelEvent::SyncDraft {
                channel,
                thread_ts,
                text,
            });
        }
    }

    fn defer_draft_sync(
        &self,
        channel: ChannelId,
        thread_ts: Ts,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        cx.defer(move |cx| {
            let _ = entity.update(cx, |panel, cx| {
                if panel
                    .synced_drafts
                    .get(&(channel.clone(), thread_ts.clone()))
                    .map_or("", String::as_str)
                    == text
                {
                    cx.emit(ThreadPanelEvent::SyncDraft {
                        channel,
                        thread_ts,
                        text,
                    });
                }
            });
        });
    }

    /// Save the open thread's reply composer text and staged attachments into `self.drafts` /
    /// `self.draft_attachments` and return `Some((channel, thread_ts, text))` if text changed
    /// since the last cloud sync.
    pub fn save_draft(&mut self, cx: &mut Context<Self>) -> Option<(ChannelId, Ts, String)> {
        let key = self.thread.clone()?;
        let text = self.composer.read(cx).text();
        if text.trim().is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key.clone(), text.clone());
        }
        let attachments = self.composer.read(cx).attachments().to_vec();
        if attachments.is_empty() {
            self.draft_attachments.remove(&key);
        } else {
            self.draft_attachments.insert(key.clone(), attachments);
        }
        self.take_draft_sync(key, text)
    }

    /// Merge a cloud-synced thread draft from Slack (`Event::CloudDrafts`) without clobbering
    /// an existing non-empty local draft or text the user is actively typing in the open composer.
    /// Returns `true` when the cloud draft was applied.
    pub fn merge_cloud_draft(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        text: String,
        cx: &mut Context<Self>,
    ) -> bool {
        if thread_ts.as_str().is_empty() || text.trim().is_empty() {
            return false;
        }
        let key = (channel, thread_ts);
        if self.thread.as_ref() == Some(&key) {
            let current = self.composer.read(cx).text();
            if !current.trim().is_empty() {
                self.synced_drafts.insert(key, text);
                return false;
            }
            self.drafts.insert(key.clone(), text.clone());
            self.synced_drafts.insert(key, text.clone());
            self.composer
                .update(cx, |composer, cx| composer.load_draft(&text, cx));
            cx.notify();
            return true;
        }
        if self
            .drafts
            .get(&key)
            .is_some_and(|existing| !existing.trim().is_empty())
        {
            self.synced_drafts.insert(key, text);
            return false;
        }
        self.drafts.insert(key.clone(), text.clone());
        self.synced_drafts.insert(key, text);
        true
    }

    /// Clear the reply composer's draft (e.g. after confirming a Custom Schedule Send).
    pub fn clear_composer(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(key) = self.thread.clone() {
            self.drafts.remove(&key);
            self.draft_attachments.remove(&key);
            if let Some((channel, thread_ts, text)) = self.take_draft_sync(key, String::new()) {
                self.defer_draft_sync(channel, thread_ts, text, cx);
            }
        }
        self.composer
            .update(cx, |composer, cx| composer.load_draft("", cx));
    }

    /// Insert a picked emoji into the inline edit composer.
    pub fn insert_edit_emoji(
        &mut self,
        choice: &EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.edit_composer
            .update(cx, |composer, cx| composer.insert_emoji(choice, window, cx));
    }

    fn cache_put(
        &mut self,
        key: (ChannelId, Ts),
        root: Option<Rc<Message>>,
        replies: Vec<Rc<Message>>,
    ) {
        self.cache.insert(key.clone(), (root, replies));
        self.cache_lru.retain(|k| k != &key);
        self.cache_lru.push(key);
        while self.cache_lru.len() > THREAD_CACHE_MAX {
            let oldest = self.cache_lru.remove(0);
            self.cache.remove(&oldest);
        }
    }

    /// Mirror the open thread's current `root` / `replies` back into `self.cache` so closing and
    /// immediately reopening the thread never flashes stale pre-edit / pre-delete / pre-react state.
    fn sync_cache(&mut self) {
        if let Some(key) = self.thread.clone() {
            self.cache_put(key, self.root.clone(), self.replies.clone());
        }
    }

    /// Recompute `list_items` from the open thread state and synchronize `list_state` via surgical
    /// splices (preserving scroll position) or a full reset when switching threads.
    fn sync_list(&mut self, show_deleted: bool, reset_scroll: bool) {
        let new_items = build_list_items(
            self.root.as_deref(),
            &self.replies,
            self.loading,
            self.unread_after.as_ref(),
            show_deleted,
        );
        let prefs_changed = self.list_show_deleted != show_deleted;
        self.list_show_deleted = show_deleted;
        if reset_scroll || self.list_items.len() != self.list_state.item_count() {
            self.list_items = new_items;
            self.list_state.reset(self.list_items.len());
            return;
        }
        let same_identities = self.list_items.len() == new_items.len()
            && self
                .list_items
                .iter()
                .zip(new_items.iter())
                .all(|(a, b)| a.same_identity(b));
        if same_identities && !prefs_changed {
            self.list_items = new_items;
            return;
        }
        if !same_identities {
            let splices = diff_thread_list_splices(&self.list_items, &new_items);
            self.list_items = new_items;
            for (range, count) in splices {
                self.list_state.splice(range, count);
            }
        } else {
            self.list_items = new_items;
        }
        // When `show_deleted_messages` toggles, rows that kept the same logical identity (e.g. a
        // deleted ghost root or off-screen deleted row) still change height between collapsed and
        // expanded forms, so drop stale cached heights across the list.
        if prefs_changed {
            let count = self.list_state.item_count();
            if count > 0 {
                self.list_state.remeasure_items(0..count);
            }
        }
    }

    /// Resolve the index of `ts` (root or visible reply) in `self.list_items`.
    fn item_index_for_ts(&self, ts: &Ts) -> Option<usize> {
        self.list_items.iter().position(|item| match item {
            ThreadListItem::Root(item_ts) | ThreadListItem::Reply { ts: item_ts, .. } => {
                item_ts == ts
            }
            ThreadListItem::NewDivider
            | ThreadListItem::LoadingReplies
            | ThreadListItem::RepliesDivider { .. }
            | ThreadListItem::EmptyState => false,
        })
    }

    /// Invalidate cached height/layer state for the single row matching `ts` without moving the
    /// user's scroll anchor.
    fn invalidate_item_for_ts(&self, ts: &Ts) {
        if let Some(ix) = self.item_index_for_ts(ts)
            && ix < self.list_state.item_count()
        {
            self.list_state.splice(ix..ix + 1, 1);
        }
    }

    pub fn open(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        seed_root: Option<Message>,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        let switching = self.thread.as_ref() != Some(&key);
        if switching {
            if let Some((prev_channel, prev_thread_ts, prev_text)) = self.save_draft(cx) {
                self.defer_draft_sync(prev_channel, prev_thread_ts, prev_text, cx);
            }
            let next_draft = self.drafts.get(&key).cloned().unwrap_or_default();
            let next_files = self.draft_attachments.remove(&key).unwrap_or_default();
            self.composer.update(cx, |composer, cx| {
                composer.load_draft(&next_draft, cx);
                if !next_files.is_empty() {
                    composer.restore_attachments(next_files, cx);
                }
            });
        }
        let prev_root = self.root.clone();
        let cached = self.cache.get(&key).cloned();
        let fixture_root = self
            .fixtures
            .messages
            .get(&channel)
            .and_then(|history| history.iter().find(|m| m.ts == thread_ts))
            .cloned();
        if let Some((cached_root, cached_replies)) = cached {
            self.root = match (seed_root, cached_root) {
                (Some(seed), Some(cached_rc)) if cached_rc.as_ref() == &seed => Some(cached_rc),
                (Some(seed), _) => Some(Rc::new(seed)),
                (None, Some(cached_rc)) => Some(cached_rc),
                (None, None) => fixture_root.map(Rc::new),
            };
            self.replies = cached_replies;
            self.loading = false;
        } else {
            self.root = seed_root.or(fixture_root).map(Rc::new);
            self.replies = self
                .fixtures
                .threads
                .get(&key)
                .map(|replies| replies.iter().cloned().map(Rc::new).collect())
                .unwrap_or_default();
            self.loading = !self.fixtures.sample && self.replies.is_empty();
        }
        let target = AlsoSendTarget::for_channel(&self.fixtures, &channel);
        self.composer
            .update(cx, |composer, cx| composer.set_also_send(target, cx));
        self.thread = Some(key);
        self.reply_hint = false;
        let prev_editing = self.editing.take();
        self.unread_after = None;
        self.reveal = None;
        self.highlighted = None;
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_list(show_deleted, switching);
        if !switching {
            if let Some(ts) = prev_editing {
                self.invalidate_item_for_ts(&ts);
            }
            if let (Some(prev), Some(next)) = (&prev_root, &self.root)
                && prev.as_ref() != next.as_ref()
            {
                self.invalidate_item_for_ts(&next.ts);
            }
        }
        cx.notify();
    }

    /// Scroll `ts` of the open thread into view once it is loaded, as Slack does for a
    /// reply's permalink.
    pub fn reveal(&mut self, ts: Ts, cx: &mut Context<Self>) {
        self.reveal = Some(ts);
        cx.notify();
    }

    /// Scroll `ts` into view and keep Slack's yellow jump-highlight behind it (Activity thread
    /// split target).
    pub fn reveal_persistent(&mut self, ts: Ts, cx: &mut Context<Self>) {
        self.highlighted = Some(ts.clone());
        self.reveal = Some(ts);
        cx.notify();
    }

    /// Clear any persistent jump highlight on the open thread.
    pub fn clear_highlight(&mut self, cx: &mut Context<Self>) {
        if self.highlighted.take().is_some() {
            cx.notify();
        }
    }

    /// Control whether the header shows the parent channel/DM beside `"Thread"` (Activity split).
    pub fn set_show_channel_context(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_channel_context != show {
            self.show_channel_context = show;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn highlighted_for_test(&self) -> Option<Ts> {
        self.highlighted.clone()
    }

    #[cfg(test)]
    pub fn shows_channel_context_for_test(&self) -> bool {
        self.show_channel_context
    }

    /// `(channel, root ts)` of the open thread.
    /// Show who is typing in the open thread under the reply box.
    pub fn set_typing(&self, typing: Option<TypingNames>, cx: &mut App) {
        self.composer
            .update(cx, |composer, cx| composer.set_typing(typing, cx));
    }

    pub fn open_thread(&self) -> Option<(ChannelId, Ts)> {
        self.thread.clone()
    }

    /// Whether `(channel, thread_ts)` is already warm in the in-memory recent-thread LRU cache.
    pub fn has_cached(&self, channel: &ChannelId, thread_ts: &Ts) -> bool {
        self.cache
            .contains_key(&(channel.clone(), thread_ts.clone()))
    }

    #[cfg(test)]
    pub fn reply_count_for_test(&self) -> usize {
        self.replies.len()
    }

    #[cfg(test)]
    pub fn reply_for_test(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        self.reply(content, cx);
    }

    #[cfg(test)]
    pub(crate) fn composer_text_for_test(&self, cx: &App) -> String {
        self.composer.read(cx).text()
    }

    #[cfg(test)]
    pub(crate) fn draft_for_test(&self, channel: &ChannelId, thread_ts: &Ts) -> Option<String> {
        self.drafts
            .get(&(channel.clone(), thread_ts.clone()))
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn message_for_test(&self, ts: &Ts) -> Option<Message> {
        self.message_at(ts).map(|m| Message::clone(m))
    }

    #[cfg(test)]
    pub(crate) fn composer_attachments_for_test(&self, cx: &App) -> Vec<PendingAttachment> {
        self.composer.read(cx).attachments().to_vec()
    }

    #[cfg(test)]
    pub(crate) fn save_edit_for_test(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        self.save_edit(content, cx);
    }

    /// Replace the open thread's messages (live mode: re-read from the store after it
    /// changed; the read is oldest first, so the root leads). A read for another thread, or
    /// one landing after the panel closed, is ignored.
    pub fn set_thread(
        &mut self,
        channel: ChannelId,
        thread_ts: Ts,
        messages: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        let key = (channel, thread_ts.clone());
        if self.thread.as_ref() != Some(&key) {
            return;
        }
        let same_thread = self.root.as_ref().is_none_or(|root| {
            root.ts == thread_ts && root.channel.as_ref().is_none_or(|c| c == &key.0)
        });
        let loaded_root = messages
            .first()
            .filter(|message| message.ts == thread_ts)
            .cloned();
        let loaded_replies: Vec<Message> = match loaded_root.is_some() {
            true => messages.into_iter().skip(1).collect(),
            false => messages,
        };
        let mut updated_existing_ts: Vec<Ts> = Vec::new();
        if let Some(root_msg) = loaded_root {
            match self.root.as_ref() {
                Some(existing) if existing.as_ref() == &root_msg => {}
                Some(_) => {
                    updated_existing_ts.push(root_msg.ts.clone());
                    self.root = Some(Rc::new(root_msg));
                }
                None => {
                    self.root = Some(Rc::new(root_msg));
                }
            }
        }
        let was_loading = self.loading;
        if !loaded_replies.is_empty() || !was_loading {
            let pending_for_thread: HashSet<Ts> = self
                .pending_optimistic
                .iter()
                .filter(|(c, t, _)| c == &key.0 && t == &key.1)
                .map(|(_, _, opt_ts)| opt_ts.clone())
                .collect();
            let old_by_ts: std::collections::HashMap<Ts, Rc<Message>> = self
                .replies
                .iter()
                .map(|m| (m.ts.clone(), m.clone()))
                .collect();
            // Ephemeral / slash responses live only in memory; preserve them across same-thread
            // store reloads while dropping them on thread switches.
            let preserved_ephemerals: Vec<Rc<Message>> = if same_thread {
                self.replies
                    .iter()
                    .filter(|m| m.is_ephemeral)
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            // Authoritative timestamps already in the thread before this reload, so an in-flight
            // optimistic reply with repeated text (e.g. "ok") cannot match an older reply.
            let preexisting_ts: HashSet<&Ts> = self
                .replies
                .iter()
                .filter(|m| !m.is_ephemeral && !pending_for_thread.contains(&m.ts))
                .map(|m| &m.ts)
                .collect();

            let mut next_replies: Vec<Rc<Message>> = loaded_replies
                .into_iter()
                .map(|msg| match old_by_ts.get(&msg.ts) {
                    Some(existing) if existing.as_ref() == &msg => existing.clone(),
                    Some(_) => {
                        updated_existing_ts.push(msg.ts.clone());
                        Rc::new(msg)
                    }
                    None => Rc::new(msg),
                })
                .collect();

            // Reconcile pending optimistic replies for this thread: clear only those confirmed by
            // an echoed reply (or superseded by a durable outbox card) and preserve in-flight ones.
            let mut matched_loaded_ix: HashSet<usize> = HashSet::new();
            let mut preserved_optimistic: Vec<Rc<Message>> = Vec::new();
            let self_user = &self.fixtures.self_user;
            let mut remaining_pending = Vec::with_capacity(self.pending_optimistic.len());
            for (c, t, opt_ts) in std::mem::take(&mut self.pending_optimistic) {
                if c != key.0 || t != key.1 {
                    remaining_pending.push((c, t, opt_ts));
                    continue;
                }
                if !same_thread {
                    continue;
                }
                let Some(opt_msg) = old_by_ts.get(&opt_ts) else {
                    continue;
                };
                let superseded_by_outbox = self.outbox.iter().any(|item| {
                    item.channel_id == key.0
                        && item.thread_ts.as_ref() == Some(&key.1)
                        && matches!(
                            slackless_core::outbox::decode_outbox_payload(item),
                            Some(slackless_core::outbox::OutboxPayload::Reply { content, .. })
                                if content.text == opt_msg.text
                        )
                });
                if superseded_by_outbox {
                    continue;
                }
                let matched_ix = next_replies.iter().enumerate().position(|(ix, loaded)| {
                    if matched_loaded_ix.contains(&ix) {
                        return false;
                    }
                    if loaded.ts == opt_msg.ts {
                        return true;
                    }
                    if let (Some(opt_id), Some(loaded_id)) = (
                        opt_msg.client_msg_id.as_deref(),
                        loaded.client_msg_id.as_deref(),
                    ) && !opt_id.is_empty()
                        && opt_id == loaded_id
                    {
                        return true;
                    }
                    if loaded.user.as_ref() != Some(self_user) {
                        return false;
                    }
                    let text_matches = loaded.text == opt_msg.text
                        || slackless_core::domain::mrkdwn::mrkdwn_to_plain(&loaded.text)
                            == slackless_core::domain::mrkdwn::mrkdwn_to_plain(&opt_msg.text);
                    if !text_matches {
                        return false;
                    }
                    if was_loading {
                        loaded
                            .ts
                            .secs()
                            .zip(opt_msg.ts.secs())
                            .is_some_and(|(l, o)| l.saturating_add(60) >= o)
                    } else {
                        !preexisting_ts.contains(&loaded.ts)
                    }
                });
                if let Some(ix) = matched_ix {
                    matched_loaded_ix.insert(ix);
                } else {
                    preserved_optimistic.push(opt_msg.clone());
                    remaining_pending.push((c, t, opt_ts));
                }
            }
            self.pending_optimistic = remaining_pending;

            for msg in preserved_ephemerals.into_iter().chain(preserved_optimistic) {
                if !next_replies.iter().any(|existing| existing.ts == msg.ts) {
                    let pos = next_replies.partition_point(|existing| existing.ts <= msg.ts);
                    next_replies.insert(pos, msg);
                }
            }
            self.replies = next_replies;
        }
        self.loading = false;
        self.cache_put(key, self.root.clone(), self.replies.clone());
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_list(show_deleted, false);
        for ts in &updated_existing_ts {
            self.invalidate_item_for_ts(ts);
        }
        cx.notify();
    }

    /// Mark or unmark `ts` saved (the Later list changed elsewhere).
    pub fn set_saved(&mut self, ts: &Ts, saved: bool, cx: &mut Context<Self>) {
        let changed = if saved {
            self.saved.insert(ts.clone())
        } else {
            self.saved.remove(ts)
        };
        if changed {
            self.invalidate_item_for_ts(ts);
        }
        cx.notify();
    }

    pub fn replace_saved(&mut self, saved: HashSet<Ts>, cx: &mut Context<Self>) {
        let prev = std::mem::replace(&mut self.saved, saved);
        for ts in prev.symmetric_difference(&self.saved) {
            self.invalidate_item_for_ts(ts);
        }
        cx.notify();
    }

    /// Save (or unsave) `ts` of the open thread, optionally with a reminder, and hand the
    /// request to the root's Later list.
    fn save_for_later(
        &mut self,
        ts: &Ts,
        saved: bool,
        due: Option<u64>,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(channel) = self.thread.as_ref().map(|(channel, _)| channel.clone()) else {
            return;
        };
        let fixtures = self.fixtures.clone();
        let Some(message) = self.message_at(ts).cloned() else {
            return;
        };
        let request = actions::build_save_request(&fixtures, channel, &message, saved, due);
        actions::notify(title, request.text.clone(), window, cx);
        cx.emit(ThreadPanelEvent::Later(request));
        self.set_saved(ts, saved, cx);
    }

    /// Insert an emoji pick into the reply composer.
    pub fn insert_emoji(
        &mut self,
        choice: &EmojiChoice,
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

    /// Up in the empty reply box: edit the signed-in user's latest reply in this thread.
    fn edit_last_reply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let me = &self.fixtures.self_user;
        let latest = self.replies.iter().rev().find(|reply| {
            reply.user.as_ref() == Some(me)
                && !reply.is_ephemeral
                && !crate::messages::is_deleted_ghost(reply)
        });
        if let Some(ts) = latest.map(|reply| reply.ts.clone()) {
            self.begin_edit(ts, window, cx);
        }
    }

    /// Add the signed-in user's `name` reaction if they have not already reacted with it.
    pub fn add_reaction(&mut self, ts: &Ts, name: &str, cx: &mut Context<Self>) {
        let me = self.fixtures.self_user.clone();
        let added = self
            .message_at_mut(ts)
            .is_some_and(|message| actions::add_reaction(message, &me, name));
        if added {
            self.sync_cache();
            self.invalidate_item_for_ts(ts);
            self.post(
                MessageChange::React {
                    ts: ts.clone(),
                    name: name.to_owned(),
                    add: true,
                },
                cx,
            );
        }
        cx.notify();
    }

    /// Hand a change of the open thread's messages to the root, to post to Slack.
    fn post(&self, change: MessageChange, cx: &mut Context<Self>) {
        if let Some((channel, _)) = self.thread.clone() {
            cx.emit(ThreadPanelEvent::Changed { channel, change });
        }
    }

    fn reply(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        let Some((channel, thread_ts)) = self.thread.clone() else {
            return;
        };
        let key = (channel.clone(), thread_ts.clone());
        self.drafts.remove(&key);
        self.emit_draft_sync(key, String::new(), cx);
        // Skip synthetic optimistic echo while offline in live mode so the durable V13 inline
        // outbox card renders cleanly without duplicating the reply.
        if self.fixtures.sample || !self.offline {
            let mut message = self.fixtures.local_message(
                &channel,
                content.text.clone(),
                Some(thread_ts.clone()),
            );
            message.blocks = content.blocks.clone();
            message.attachments = content.attachments.clone();
            let optimistic_ts = message.ts.clone();
            self.replies.push(Rc::new(message));
            self.pending_optimistic
                .push((channel.clone(), thread_ts.clone(), optimistic_ts));
            self.sync_cache();
            let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
            self.sync_list(show_deleted, false);
            if !self.list_items.is_empty() {
                self.list_state.scroll_to_end();
            }
        }
        self.reply_hint = false;
        let broadcast = self
            .composer
            .update(cx, |composer, cx| composer.take_also_send(cx));
        cx.emit(ThreadPanelEvent::Reply {
            channel,
            thread_ts,
            content,
            broadcast,
        });
        cx.notify();
    }

    /// Append an ephemeral or slash-command response message directly to `(channel, thread_ts)`
    /// (both the live open panel and its cache) without polluting the main channel transcript.
    pub fn append_ephemeral(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        message: Message,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = (channel.clone(), thread_ts.clone());
        let message = Rc::new(message);
        if self.thread.as_ref() == Some(&key) {
            self.replies.push(message);
            self.sync_cache();
            let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
            self.sync_list(show_deleted, false);
            cx.notify();
            return true;
        }
        if let Some((_, cached_replies)) = self.cache.get_mut(&key) {
            cached_replies.push(message);
            return true;
        }
        false
    }

    /// Undo a synthetic optimistic reply and put `text` back in the reply composer (or saved
    /// per-thread draft if another thread or no thread is open) when a send guard (secret warning
    /// or `@channel` confirmation) was cancelled.
    pub fn rollback_pending_reply(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        let optimistic_ts = self
            .pending_optimistic
            .iter()
            .rposition(|(c, t, _)| c == channel && t == thread_ts)
            .map(|ix| self.pending_optimistic.remove(ix).2);
        if !text.trim().is_empty() {
            self.drafts.insert(key.clone(), text.to_owned());
        } else {
            self.drafts.remove(&key);
        }
        if self.thread.as_ref() == Some(&key) {
            if let Some(opt_ts) = optimistic_ts
                && let Some(pos) = self.replies.iter().rposition(|m| m.ts == opt_ts)
            {
                self.replies.remove(pos);
                self.sync_cache();
                let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
                self.sync_list(show_deleted, false);
            }
            self.composer
                .update(cx, |composer, cx| composer.load_draft(text, cx));
            cx.notify();
        } else if let Some(opt_ts) = optimistic_ts
            && let Some((_, cached_replies)) = self.cache.get_mut(&key)
            && let Some(pos) = cached_replies.iter().rposition(|m| m.ts == opt_ts)
        {
            cached_replies.remove(pos);
        }
        if let Some((ch, ts, sync_text)) = self.take_draft_sync(key, text.to_owned()) {
            self.defer_draft_sync(ch, ts, sync_text, cx);
        }
    }

    /// Drop tracked optimistic replies for `(channel, thread_ts)` so the subsequent SQLite
    /// `set_thread` reload removes permanently failed optimistic echoes instead of preserving them.
    pub fn discard_pending_optimistic(&mut self, channel: &ChannelId, thread_ts: &Ts) {
        self.pending_optimistic
            .retain(|(c, t, _)| !(c == channel && t == thread_ts));
    }

    /// Restore staged file attachments back into `(channel, thread_ts)`'s reply composer (or its
    /// saved per-thread attachments if another thread or no thread is open) after a canceled
    /// send guard during a thread file upload.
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
        if self.thread.as_ref() == Some(&key) {
            self.composer.update(cx, |composer, cx| {
                composer.restore_attachments(files, cx);
            });
            cx.notify();
        } else {
            self.draft_attachments.insert(key, files);
        }
    }

    /// Put `text` back into `(channel, thread_ts)`'s reply composer (or its saved per-thread
    /// draft if another thread or no thread is open) without touching `pending_optimistic`,
    /// `replies`, or `cache` — e.g. when canceling a scheduled thread reply's secret warning.
    pub fn restore_reply_draft(
        &mut self,
        channel: &ChannelId,
        thread_ts: &Ts,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let key = (channel.clone(), thread_ts.clone());
        if !text.trim().is_empty() {
            self.drafts.insert(key.clone(), text.to_owned());
        } else {
            self.drafts.remove(&key);
        }
        if self.thread.as_ref() == Some(&key) {
            self.composer
                .update(cx, |composer, cx| composer.load_draft(text, cx));
            cx.notify();
        }
        if let Some((ch, ts, sync_text)) = self.take_draft_sync(key, text.to_owned()) {
            self.defer_draft_sync(ch, ts, sync_text, cx);
        }
    }

    fn message_at(&self, ts: &Ts) -> Option<&Rc<Message>> {
        if self.root.as_ref().is_some_and(|root| &root.ts == ts) {
            return self.root.as_ref();
        }
        self.replies.iter().find(|message| &message.ts == ts)
    }

    fn message_at_mut(&mut self, ts: &Ts) -> Option<&mut Message> {
        if self.root.as_ref().is_some_and(|root| &root.ts == ts) {
            return self.root.as_mut().map(Rc::make_mut);
        }
        self.replies
            .iter_mut()
            .find(|message| &message.ts == ts)
            .map(Rc::make_mut)
    }

    fn run_action(
        &mut self,
        ts: &Ts,
        action: MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let me = self.fixtures.self_user.clone();
        match action {
            MessageAction::React(name) => self.add_reaction(ts, &name, cx),
            MessageAction::ToggleReaction(name) => {
                let toggled = self
                    .message_at_mut(ts)
                    .map(|message| actions::toggle_reaction(message, &me, &name));
                if let Some(add) = toggled {
                    self.sync_cache();
                    self.invalidate_item_for_ts(ts);
                    self.post(
                        MessageChange::React {
                            ts: ts.clone(),
                            name,
                            add,
                        },
                        cx,
                    );
                }
                cx.notify();
            }
            MessageAction::PickReaction(position) => {
                cx.emit(ThreadPanelEvent::PickReaction {
                    ts: ts.clone(),
                    position,
                });
            }
            MessageAction::ReplyInThread => self.prompt_reply(cx),
            MessageAction::CopyLink => {
                if let Some((channel, thread_ts)) = &self.thread {
                    let fallback = slackless_core::types::Team::default();
                    let team = self.fixtures.own_team().unwrap_or(&fallback);
                    let link = actions::thread_permalink(team, channel, thread_ts, ts);
                    actions::copy_url(&link, window, cx);
                }
            }
            MessageAction::CopyText => {
                if let Some(message) = self.message_at(ts).cloned() {
                    actions::copy_message_text(&self.fixtures, &message, window, cx);
                }
            }
            MessageAction::Forward => {
                if let Some((channel, thread_ts)) = &self.thread {
                    let fallback = slackless_core::types::Team::default();
                    let team = self.fixtures.own_team().unwrap_or(&fallback);
                    let link = actions::thread_permalink(team, channel, thread_ts, ts);
                    cx.emit(ThreadPanelEvent::Forward(link));
                }
            }
            MessageAction::SaveForLater => {
                let saved = !self.saved.contains(ts);
                let title = if saved {
                    "Saved for later"
                } else {
                    "Removed from Later"
                };
                self.save_for_later(ts, saved, None, title, window, cx);
            }
            MessageAction::RemindMe(remind) => {
                let title = format!("Reminder set: {}", remind.label().to_lowercase());
                self.save_for_later(
                    ts,
                    true,
                    Some(remind.at(crate::drafts::now_secs())),
                    &title,
                    window,
                    cx,
                );
            }
            MessageAction::RemindCustom => {
                let Some((channel, _)) = self.thread.clone() else {
                    return;
                };
                let Some(message) = self.message_at(ts).cloned() else {
                    return;
                };
                let this = cx.entity().downgrade();
                let fixtures = self.fixtures.clone();
                actions::open_custom_remind_for_message(
                    &fixtures,
                    channel,
                    &message,
                    window,
                    cx,
                    move |request, when, window, cx| {
                        let _ = this.update(cx, |panel, cx| {
                            actions::notify(
                                &format!("Reminder set: {when}"),
                                request.text.clone(),
                                window,
                                cx,
                            );
                            let ts = request.ts.clone();
                            cx.emit(ThreadPanelEvent::Later(request));
                            panel.set_saved(&ts, true, cx);
                        });
                    },
                );
            }
            MessageAction::MarkUnread => self.mark_unread(ts.clone(), cx),
            MessageAction::Edit => self.begin_edit(ts.clone(), window, cx),
            MessageAction::TogglePin => {
                let Some((channel, _)) = &self.thread else {
                    return;
                };
                let channel = channel.clone();
                let pinned = self
                    .message_at_mut(ts)
                    .map(|message| actions::toggle_pin(message, &channel));
                let Some(pinned) = pinned else {
                    return;
                };
                let preview = self
                    .root
                    .iter()
                    .chain(&self.replies)
                    .find(|message| &message.ts == ts)
                    .map(|message| self.fixtures.preview(message))
                    .unwrap_or_default();
                actions::notify_pin_toggled(pinned, preview, window, cx);
                self.sync_cache();
                self.invalidate_item_for_ts(ts);
                self.post(
                    MessageChange::Pin {
                        ts: ts.clone(),
                        pinned,
                    },
                    cx,
                );
                cx.notify();
            }
            MessageAction::Delete => {
                let Some(message) = self.message_at(ts).map(|message| Message::clone(message))
                else {
                    return;
                };
                let fixtures = self.fixtures.clone();
                let target_thread = self.thread.clone();
                let (this, ts) = (cx.entity().downgrade(), ts.clone());
                actions::confirm_delete(message, fixtures, window, cx, move |cx| {
                    // Gone if the panel was dropped or switched to another thread meanwhile.
                    let _ = this.update(cx, |panel, cx| {
                        if panel.thread == target_thread {
                            panel.delete_message(&ts, cx);
                        }
                    });
                });
            }
            MessageAction::DismissEphemeral => {
                let target = ts.clone();
                self.replies.retain(|m| m.ts != target);
                self.sync_cache();
                let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
                self.sync_list(show_deleted, false);
                cx.notify();
            }
            MessageAction::OpenProfile(user) => cx.emit(ThreadPanelEvent::OpenProfile(user)),
            MessageAction::ViewHistory => {
                if let Some((channel, _)) = &self.thread {
                    cx.emit(ThreadPanelEvent::ViewHistory {
                        channel: channel.clone(),
                        ts: ts.clone(),
                    });
                }
            }
            MessageAction::AddToList => {
                if let Some((channel, _)) = &self.thread {
                    cx.emit(ThreadPanelEvent::AddToList {
                        channel: channel.clone(),
                        ts: ts.clone(),
                    });
                }
            }
            MessageAction::SendToChannel => {
                if let Some((channel, thread_ts)) = self.thread.clone()
                    && let Some(reply) = self.replies.iter().find(|m| m.ts == *ts)
                {
                    let content = broadcast_content_of(reply, &self.fixtures);
                    cx.emit(ThreadPanelEvent::SendToChannel {
                        channel,
                        thread_ts,
                        content,
                    });
                }
            }
            MessageAction::JoinHuddle => {
                if let Some((channel, _)) = &self.thread {
                    cx.emit(ThreadPanelEvent::JoinHuddle(channel.clone()));
                }
            }
            MessageAction::OpenImage(origin) => {
                // The viewer pages through the thread's images, root first.
                let Some((channel, _)) = self.thread.clone() else {
                    return;
                };
                if let Some((images, index)) = crate::image_viewer::collect_viewer_images(
                    &self.fixtures,
                    self.root.iter().chain(&self.replies).map(Rc::as_ref),
                    ts,
                    &origin,
                ) {
                    cx.emit(ThreadPanelEvent::OpenImage {
                        channel,
                        images,
                        index,
                    });
                }
            }
            MessageAction::BlockAction { action, attachment } => {
                let live = !self.fixtures.sample;
                if let Some((channel, _)) = self.thread.clone()
                    && let Some(message) = self.message_at(ts).cloned()
                    && let Some(change) = actions::dispatch_block_action(
                        live, &message, &channel, action, attachment, window, cx,
                    )
                {
                    self.post(change, cx);
                }
            }
            MessageAction::AttachmentAction(click) => {
                let live = !self.fixtures.sample;
                if let Some((channel, _)) = self.thread.clone()
                    && let Some(message) = self.message_at(ts).cloned()
                    && let Some(change) = actions::dispatch_attachment_action(
                        live, &message, &channel, click, window, cx,
                    )
                {
                    self.post(change, cx);
                }
            }
        }
    }

    /// Edit `ts` in place: swap the row body for the shared WYSIWYG edit composer, focused
    /// with the caret at the end.
    fn begin_edit(&mut self, ts: Ts, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = self.message_at(&ts).cloned() else {
            return;
        };
        let prev_editing = self.editing.replace(ts.clone());
        self.reply_hint = false;
        self.edit_composer.update(cx, |composer, cx| {
            composer.load_message(&message, window, cx);
        });
        if let Some(prev) = prev_editing {
            self.invalidate_item_for_ts(&prev);
        }
        self.invalidate_item_for_ts(&ts);
        cx.notify();
    }

    fn save_edit(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        let Some(ts) = self.editing.take() else {
            return;
        };
        let me = self.fixtures.self_user.clone();
        let channel = self.thread.as_ref().map(|(ch, _)| ch.clone());
        if let Some(message) = self.message_at_mut(&ts) {
            let previous = message.clone();
            actions::apply_edit(message, &me, content.clone());
            self.pre_edit_backup = channel.map(|ch| (ch, ts.clone(), previous));
            self.sync_cache();
            self.post(
                MessageChange::Edit {
                    ts: ts.clone(),
                    content,
                },
                cx,
            );
        }
        self.invalidate_item_for_ts(&ts);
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

    /// Restore a message in-place in the open thread (or cached thread) after canceling an inline
    /// edit confirmation dialog.
    pub fn restore_message(
        &mut self,
        channel: &ChannelId,
        message: Message,
        cx: &mut Context<Self>,
    ) {
        let ts = message.ts.clone();
        if self.thread.as_ref().is_some_and(|(ch, _)| ch == channel) {
            if self.root.as_ref().is_some_and(|r| r.ts == ts) {
                self.root = Some(Rc::new(message));
                self.sync_cache();
                self.invalidate_item_for_ts(&ts);
                cx.notify();
                return;
            }
            if let Some(slot) = self.replies.iter_mut().find(|r| r.ts == ts) {
                *slot = Rc::new(message);
                self.sync_cache();
                self.invalidate_item_for_ts(&ts);
                cx.notify();
                return;
            }
        }
        for ((ch, _), (cached_root, cached_replies)) in &mut self.cache {
            if ch != channel {
                continue;
            }
            if cached_root.as_ref().is_some_and(|r| r.ts == ts) {
                *cached_root = Some(Rc::new(message));
                return;
            }
            if let Some(slot) = cached_replies.iter_mut().find(|r| r.ts == ts) {
                *slot = Rc::new(message);
                return;
            }
        }
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if let Some(ts) = self.editing.take() {
            self.invalidate_item_for_ts(&ts);
        }
        cx.notify();
    }

    /// The header menu's toggle: flip the root's follow state at once, as Slack does, and hand
    /// the change to the root to send.
    fn toggle_subscribed(&mut self, cx: &mut Context<Self>) {
        let Some((channel, thread_ts)) = self.thread.clone() else {
            return;
        };
        let last_read = self
            .replies
            .last()
            .map_or_else(|| thread_ts.clone(), |reply| reply.ts.clone());
        let Some(root) = self.root.as_mut().map(Rc::make_mut) else {
            return;
        };
        let subscribed = root.subscribed != Some(true);
        root.subscribed = Some(subscribed);
        self.sync_cache();
        cx.emit(ThreadPanelEvent::SetSubscribed {
            channel,
            thread_ts,
            last_read,
            subscribed,
        });
        cx.notify();
    }

    /// Summon the reply box: dismiss any inline edit and show the hint above the composer.
    fn prompt_reply(&mut self, cx: &mut Context<Self>) {
        if let Some(ts) = self.editing.take() {
            self.invalidate_item_for_ts(&ts);
        }
        self.reply_hint = true;
        cx.notify();
    }

    fn mark_unread(&mut self, ts: Ts, cx: &mut Context<Self>) {
        let cursor = self
            .root
            .iter()
            .chain(&self.replies)
            .take_while(|m| m.ts < ts)
            .last()
            .map(|m| m.ts.clone())
            .unwrap_or_else(|| crate::threads_cards::ts_just_before(&ts));
        self.unread_after = Some(ts);
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_list(show_deleted, false);
        if let Some((channel, thread_ts)) = self.thread.clone() {
            cx.emit(ThreadPanelEvent::MarkThreadRead {
                channel,
                thread_ts,
                ts: cursor,
            });
        }
        cx.notify();
    }

    fn delete_message(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        self.post(MessageChange::Delete { ts: ts.clone() }, cx);
        if self.root.as_ref().is_some_and(|root| &root.ts == ts) {
            // Deleting the root discards the whole thread, evicts it from cache, and closes the panel.
            if let Some(key) = self.thread.take() {
                self.cache.remove(&key);
                self.cache_lru.retain(|k| k != &key);
                self.drafts.remove(&key);
                self.draft_attachments.remove(&key);
                self.emit_draft_sync(key, String::new(), cx);
            }
            self.composer
                .update(cx, |composer, cx| composer.load_draft("", cx));
            self.root = None;
            self.replies.clear();
            self.bodies.borrow_mut().clear();
            self.editing = None;
            self.unread_after = None;
            self.reply_hint = false;
            let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
            self.sync_list(show_deleted, true);
            cx.emit(ThreadPanelEvent::Close);
            cx.notify();
            return;
        }
        self.replies.retain(|message| &message.ts != ts);
        self.sync_cache();
        if self.editing.as_ref() == Some(ts) {
            self.editing = None;
        }
        if self.unread_after.as_ref() == Some(ts) {
            self.unread_after = None;
        }
        self.saved.remove(ts);
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        self.sync_list(show_deleted, false);
        cx.notify();
    }

    /// Replies at or after the unread marker: the fixture-mode "N new" hint.
    #[cfg(test)]
    fn unread_new_count(&self) -> usize {
        match &self.unread_after {
            Some(mark) => self
                .replies
                .iter()
                .filter(|message| message.ts >= *mark)
                .count(),
            None => 0,
        }
    }

    fn empty_state(&self, cx: &App) -> Div {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_1()
            .px_6()
            .child(
                Icon::new(IconName::MessageSquareText)
                    .text_color(muted)
                    .size(px(24.)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("No thread selected"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Pick Reply in thread on a message to open one here."),
            )
    }

    /// One thread message: the shared card renderer (reactions stripped and re-rendered as
    /// interactive chips), the hover action bar and the right-click menu. While the row is
    /// being edited, the card is replaced by the inline edit draft.
    fn thread_message_row(
        &self,
        message: &Rc<Message>,
        is_root: bool,
        grouped: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ts = message.ts.clone();
        let key = format!("thread-row-{}", ts.as_str());
        let this = cx.entity();
        if self.editing.as_ref() == Some(&ts) {
            return div()
                .id(SharedString::from(format!(
                    "thread-item-edit-{}",
                    ts.as_str()
                )))
                .w_full()
                .min_w_0()
                .px_2()
                .py_2()
                .bg(crate::theme::editing_row(cx))
                .child(
                    h_flex()
                        .items_start()
                        .gap_3()
                        .min_w_0()
                        .child(editing_avatar(&self.fixtures, message, &key, cx))
                        .child(div().flex_1().min_w_0().child(self.edit_composer.clone())),
                )
                .into_any_element();
        }

        let prefs = crate::preferences::display_prefs(cx);
        let deleted_ghost = crate::messages::is_deleted_ghost(message);
        let deleted_expanded =
            !deleted_ghost || (prefs.show_deleted_messages ^ self.toggled_deleted.contains(&ts));
        // "Show" and "Hide" on a deleted message toggle whether it stands expanded.
        let deleted_toggle = deleted_ghost.then(|| {
            let panel = cx.entity().downgrade();
            let toggle_ts = ts.clone();
            Rc::new(move |_: &mut Window, cx: &mut App| {
                let _ = panel.update(cx, |panel, cx| panel.toggle_deleted(&toggle_ts, cx));
            })
        });

        // Minimal clickable placeholder row when a deleted message is collapsed (either because
        // "Expand deleted messages by default" is off, or because the user clicked Hide on it).
        if let Some(on_toggle) = deleted_toggle.clone().filter(|_| !deleted_expanded) {
            return crate::messages::deleted_row(
                DeletedRow {
                    key: format!("thread-deleted-collapsed-{}", ts.as_str()),
                    author: crate::messages::author_name_with(
                        message,
                        &self.fixtures,
                        prefs.display_names_only,
                    ),
                    stamp: crate::messages::format_clock_with(&ts, prefs.clock_24h),
                    gutter: crate::messages::message_avatar_size(prefs.compact),
                    on_toggle,
                },
                cx,
            )
            .w_full()
            .px_2()
            .when(!is_root, |el| el.pb_1())
            .into_any_element();
        }

        let handler: ActionHandler = {
            let (this, ts) = (this.clone(), ts.clone());
            Rc::new(move |action, window, cx| {
                this.update(cx, |panel, cx| panel.run_action(&ts, action, window, cx));
            })
        };
        // The panel's text links route out as one event; the root resolves them.
        let links: LinkHandler = {
            let panel = this.clone();
            let thread_channel = self.thread.as_ref().map(|(ch, _)| ch.clone());
            Rc::new(move |target, _window, cx| {
                let target = match target {
                    LinkTarget::EditHistory { channel, ts } if channel.as_str().is_empty() => {
                        LinkTarget::EditHistory {
                            channel: thread_channel
                                .clone()
                                .unwrap_or_else(|| ChannelId::from("")),
                            ts,
                        }
                    }
                    other => other,
                };
                panel.update(cx, |_, cx| cx.emit(ThreadPanelEvent::OpenLink(target)));
            })
        };
        let saved = self.saved.contains(&ts);
        let set = ActionSet {
            own: message.user.as_ref() == Some(&self.fixtures.self_user),
            reply: !is_root,
            saved,
            pinned: self
                .thread
                .as_ref()
                .is_some_and(|(channel, _)| message.pinned_to.contains(channel)),
            in_thread: !is_root,
        };
        let row_group = SharedString::from(format!("thread-row-group-{}", ts.as_str()));
        let hover_bg = cx.theme().secondary.opacity(0.5);
        let highlighted = self.highlighted.as_ref() == Some(&ts);
        let thread_bg = crate::theme::thread_root(cx);

        if crate::blockkit::needs_prepare_inputs(message) {
            crate::blockkit::prepare_inputs(&self.kit, message, window, cx);
        }

        let on_suggest: Option<crate::blockkit::SuggestHandler> =
            self.on_block_suggestions.as_ref().and_then(|cb| {
                let (channel, _) = self.thread.as_ref()?;
                let cb = cb.clone();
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
                Some(Rc::new(
                    move |request: crate::blockkit::SuggestRequest, cx: &mut App| {
                        cb(
                            ThreadBlockSuggestions {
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
                    },
                ) as crate::blockkit::SuggestHandler)
            });
        let channel = self.thread.as_ref().map(|(ch, _)| ch);

        // Like Slack, a reply continuing the previous author's run drops its avatar and name.
        let card = message_row_in_thread_cached(
            &self.fixtures,
            channel,
            message,
            &self.bodies,
            Some(&self.kit),
            Some(&handler),
            Some(&links),
            on_suggest,
            self.on_workflow_details.clone(),
            self.on_call_refresh.clone(),
            grouped.then(|| row_group.clone()),
            cx,
        );
        let text_inset = if prefs.compact { 36. } else { TEXT_INSET };
        let card = match &deleted_toggle {
            Some(on_toggle) => {
                let muted = cx.theme().muted_foreground;
                v_flex()
                    .min_w_0()
                    .child(div().opacity(0.65).child(card))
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
                                format!("thread-deleted-hide-{}", ts.as_str()),
                                on_toggle.clone(),
                                cx,
                            )),
                    )
            }
            None => card,
        };
        // `ThreadListItem::Root` reserves `pt_5()` (20px) above the root card so the hover bar can
        // straddle the root card's top edge at `top(-18px)` without clipping at the panel's top
        // edge or colliding with the root message's header line.
        let quick = crate::preferences::active_quick_reactions(&self.fixtures.quick_reactions, cx);
        let hover_fixtures = self.fixtures.clone();
        let menu_handler = handler.clone();
        let row_key = key.clone();
        actions::HoverOverlay::new(SharedString::from(key), move |hover, _, cx| {
            let revealed = hover.revealed(cx);
            div()
                .id(SharedString::from(row_key.clone()))
                .group(row_group)
                .relative()
                .w_full()
                .min_w_0()
                .px_2()
                .when(!grouped, |row| row.pt_1())
                .when(is_root, |row| row.pb_1())
                .when(!is_root, |row| row.pb_2())
                .when(highlighted, |row| row.bg(thread_bg))
                .when(!highlighted && revealed, |row| row.bg(hover_bg))
                .when(saved, |row| row.child(actions::saved_banner(cx)))
                .child(card)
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
                        .when(is_root, |bar| bar.top(px(-18.))),
                    )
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
        .into_any_element()
    }

    /// Render a single virtualized row for `self.list_state`.
    fn render_list_item(
        &self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let start = std::time::Instant::now();
        let element = match self.list_items.get(ix) {
            None => div().id(("thread-item-missing", ix)).into_any_element(),
            Some(item) => {
                let theme = cx.theme();
                let border = theme.border;
                let muted = theme.muted_foreground;
                let danger = theme.danger;
                match item {
                    ThreadListItem::NewDivider => div()
                        .id("thread-item-new")
                        .w_full()
                        .px_2()
                        .pb_1()
                        .child(crate::messages::new_messages_divider(cx))
                        .into_any_element(),
                    ThreadListItem::Root(ts) => match self.root.as_ref() {
                        Some(root) => div()
                            .id(SharedString::from(format!(
                                "thread-item-root-{}",
                                ts.as_str()
                            )))
                            .w_full()
                            .pt_5()
                            .pb_1()
                            .child(self.thread_message_row(root, true, false, window, cx))
                            .into_any_element(),
                        None => div()
                            .id(SharedString::from(format!(
                                "thread-item-root-empty-{}",
                                ts.as_str()
                            )))
                            .into_any_element(),
                    },
                    ThreadListItem::LoadingReplies => div()
                        .id("thread-item-loading")
                        .w_full()
                        .px_4()
                        .py_2()
                        .text_xs()
                        .text_color(muted)
                        .child("Loading replies…")
                        .into_any_element(),
                    ThreadListItem::RepliesDivider {
                        reply_count,
                        new_count,
                    } => {
                        let replies = match *reply_count {
                            1 => "1 reply".to_owned(),
                            n => format!("{n} replies"),
                        };
                        h_flex()
                            .id("thread-item-replies-div")
                            .w_full()
                            .items_center()
                            .gap_2()
                            .px_4()
                            .pt_1()
                            .pb_2()
                            .child(div().text_xs().text_color(muted).child(replies))
                            .when(*new_count > 0, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(danger)
                                        .child(format!("{new_count} new")),
                                )
                            })
                            .child(div().flex_1().h(px(1.)).bg(border))
                            .into_any_element()
                    }
                    ThreadListItem::Reply { index, ts, grouped } => {
                        match self.replies.get(*index) {
                            Some(message) => {
                                self.thread_message_row(message, false, *grouped, window, cx)
                            }
                            None => div()
                                .id(SharedString::from(format!(
                                    "thread-item-reply-empty-{}",
                                    ts.as_str()
                                )))
                                .into_any_element(),
                        }
                    }
                    ThreadListItem::EmptyState => self
                        .empty_state(cx)
                        .id("thread-item-empty")
                        .py_12()
                        .into_any_element(),
                }
            }
        };
        crate::perf::record_list_row_render(start.elapsed().as_secs_f64() * 1000.0);
        element
    }
}

impl Render for ThreadPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        if self.list_show_deleted != show_deleted {
            self.sync_list(show_deleted, false);
        }
        if let Some(reveal_ts) = self.reveal.clone()
            && let Some(ix) = self.item_index_for_ts(&reveal_ts)
        {
            self.list_state.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
            self.reveal = None;
        }
        let thread_ref = self.thread.as_ref();
        let perf_items = self.list_items.len();
        let _perf = crate::perf::RenderTimer::start("ThreadPanel", move || match thread_ref {
            Some((ch, ts)) => format!(
                "channel={} thread_ts={} items={perf_items}",
                ch.as_str(),
                ts.as_str()
            ),
            None => format!("thread=none items={perf_items}"),
        });

        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        let background = theme.background;
        // Slack's header menu ("More actions"): follow or unfollow the thread, and copy its
        // link. Its other rows (AI summary, thread huddle, split view, new window) have
        // nothing behind them here, so they are left out.
        let more = self.root.as_ref().map(|root| {
            let (panel, root_ts) = (cx.entity().downgrade(), root.ts.clone());
            let open_thread = self.thread.clone();
            let following = root.subscribed == Some(true);
            Button::new("thread-more")
                .debug_selector(|| "thread-more".to_owned())
                .ghost()
                .with_size(Size::Small)
                .icon(IconName::EllipsisVertical)
                .tooltip("More actions")
                .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                    let (toggle, copy, root_ts) = (panel.clone(), panel.clone(), root_ts.clone());
                    menu = menu
                        .item(
                            PopupMenuItem::new(if following {
                                "Turn off notifications for replies"
                            } else {
                                "Get notified about new replies"
                            })
                            .on_click(move |_, _, cx| {
                                let _ = toggle.update(cx, |panel, cx| panel.toggle_subscribed(cx));
                            }),
                        )
                        .item(
                            PopupMenuItem::new("Copy link").on_click(move |_, window, cx| {
                                let _ = copy.update(cx, |panel, cx| {
                                    panel.run_action(&root_ts, MessageAction::CopyLink, window, cx)
                                });
                            }),
                        );
                    if let Some((ch, tts)) = open_thread.clone() {
                        let (sum_panel, ch_sum, tts_sum) = (panel.clone(), ch.clone(), tts.clone());
                        let (exp_md, ch_md, tts_md) = (panel.clone(), ch.clone(), tts.clone());
                        let (exp_json, ch_json, tts_json) = (panel.clone(), ch, tts);
                        menu = menu
                            .separator()
                            .item(
                                PopupMenuItem::new("Summarize thread")
                                    .icon(IconName::Sparkles)
                                    .on_click(move |_, _, cx| {
                                        let _ = sum_panel.update(cx, |_, cx| {
                                            cx.emit(ThreadPanelEvent::Summarize {
                                                channel: ch_sum.clone(),
                                                thread_ts: tts_sum.clone(),
                                            });
                                        });
                                    }),
                            )
                            .separator()
                            .item(
                                PopupMenuItem::new("Export thread (Markdown\u{2026})")
                                    .icon(IconName::Download)
                                    .on_click(move |_, _, cx| {
                                        let _ = exp_md.update(cx, |_, cx| {
                                            cx.emit(ThreadPanelEvent::Export {
                                                channel: ch_md.clone(),
                                                thread_ts: tts_md.clone(),
                                                markdown: true,
                                            });
                                        });
                                    }),
                            )
                            .item(
                                PopupMenuItem::new("Export thread (JSON\u{2026})")
                                    .icon(IconName::FileCode)
                                    .on_click(move |_, _, cx| {
                                        let _ = exp_json.update(cx, |_, cx| {
                                            cx.emit(ThreadPanelEvent::Export {
                                                channel: ch_json.clone(),
                                                thread_ts: tts_json.clone(),
                                                markdown: false,
                                            });
                                        });
                                    }),
                            );
                    }
                    menu
                })
        });
        // Slack's normal right-pane header is just the bold title; in the Activity split (where no
        // channel column sits beside the thread) Slack shows `"Thread"` followed by `# channel`.
        let channel_context = self
            .show_channel_context
            .then(|| {
                let (ch, _) = self.thread.as_ref()?;
                let conv = self.fixtures.conversation(ch);
                let is_private = conv.is_some_and(|c| {
                    c.kind() == slackless_core::types::ConversationKind::PrivateChannel
                });
                let raw_label = conv
                    .map(|c| self.fixtures.conversation_label(c))
                    .unwrap_or_else(|| ch.to_string());
                let display_label = if is_private {
                    raw_label
                        .strip_prefix("# ")
                        .unwrap_or(&raw_label)
                        .to_owned()
                } else {
                    raw_label
                };
                let ch_click = ch.clone();
                Some(
                    h_flex()
                        .id("thread-header-channel")
                        .debug_selector(|| "thread-header-channel".to_owned())
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .cursor_pointer()
                        .text_sm()
                        .text_color(muted)
                        .hover(move |el| el.underline())
                        .when(is_private, |el| {
                            el.child(Icon::new(IconName::Lock).size(px(12.)).flex_none())
                        })
                        .child(div().min_w_0().truncate().child(display_label))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(ThreadPanelEvent::OpenLink(LinkTarget::Channel(
                                ch_click.clone(),
                            )));
                        })),
                )
            })
            .flatten();
        let header = h_flex()
            .justify_between()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .child("Thread"),
                    )
                    .children(channel_context),
            )
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .when_some(self.thread.clone(), |bar, (ch, ts)| {
                        let (ch_sum, ts_sum) = (ch.clone(), ts.clone());
                        bar.child(
                            Button::new("summarize-thread")
                                .ghost()
                                .with_size(Size::Small)
                                .icon(IconName::Sparkles)
                                .tooltip("Summarize thread")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ThreadPanelEvent::Summarize {
                                        channel: ch_sum.clone(),
                                        thread_ts: ts_sum.clone(),
                                    });
                                })),
                        )
                        .child(
                            Button::new("popout-thread")
                                .ghost()
                                .with_size(Size::Small)
                                .icon(IconName::ExternalLink)
                                .tooltip("Open thread in new window")
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ThreadPanelEvent::PopOut {
                                        channel: ch.clone(),
                                        thread_ts: ts.clone(),
                                    });
                                })),
                        )
                    })
                    .children(more)
                    .child(
                        Button::new("close-thread")
                            .debug_selector(|| "close-thread".to_owned())
                            .ghost()
                            .with_size(Size::Small)
                            .icon(IconName::X)
                            .tooltip("Close")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some((channel, thread_ts, text)) = this.save_draft(cx) {
                                    cx.emit(ThreadPanelEvent::SyncDraft {
                                        channel,
                                        thread_ts,
                                        text,
                                    });
                                }
                                cx.emit(ThreadPanelEvent::Close);
                            })),
                    ),
            );

        let body = v_flex()
            .id("thread-body")
            .flex_1()
            .min_h_0()
            .w_full()
            .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
            .child(
                list(
                    self.list_state.clone(),
                    cx.processor(|this, ix, window, cx| this.render_list_item(ix, window, cx)),
                )
                .flex_1()
                .min_h_0()
                .w_full()
                .pb_1(),
            );

        let outbox_strip = self.thread.as_ref().and_then(|(ch, root_ts)| {
            let panel_retry = cx.entity().downgrade();
            let panel_discard = cx.entity().downgrade();
            crate::outbox::inline_outbox_strip(
                &self.outbox,
                ch,
                Some(root_ts),
                crate::outbox::OutboxActions {
                    on_retry: Rc::new(move |id, _window, cx| {
                        let _ = panel_retry
                            .update(cx, |_, cx| cx.emit(ThreadPanelEvent::RetryOutbox(id)));
                    }),
                    on_discard: Rc::new(move |id, _window, cx| {
                        let _ = panel_discard
                            .update(cx, |_, cx| cx.emit(ThreadPanelEvent::DiscardOutbox(id)));
                    }),
                },
                "thread",
                cx,
            )
        });

        let composer_area = v_flex()
            .flex_none()
            .children(outbox_strip)
            .when(self.reply_hint, |column| {
                column.child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .px_4()
                        .pt_1()
                        .child(
                            Icon::new(IconName::CornerUpLeft)
                                .text_color(muted)
                                .size(px(14.)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .text_color(muted)
                                .child("Replying in thread"),
                        ),
                )
            })
            .child(crate::composer::cached_composer(
                self.composer.clone(),
                window,
                cx,
            ));

        v_flex()
            .size_full()
            .bg(background)
            .border_l_1()
            .border_color(border)
            .on_drop::<gpui_kit::gpui::ExternalPaths>(cx.listener(
                |this, paths: &gpui_kit::gpui::ExternalPaths, _, cx| {
                    if !paths.paths().is_empty() {
                        this.composer.update(cx, |composer, cx| {
                            composer.attach_paths(paths.paths().to_vec(), cx);
                        });
                    }
                },
            ))
            .drag_over::<gpui_kit::gpui::ExternalPaths>(|style, _, _, cx| {
                style.border_2().border_color(cx.theme().link)
            })
            .child(header)
            .child(body)
            .child(composer_area)
    }
}

/// Build the virtualized item sequence for the thread body.
fn build_list_items(
    root: Option<&Message>,
    replies: &[Rc<Message>],
    loading: bool,
    unread_after: Option<&Ts>,
    show_deleted: bool,
) -> Vec<ThreadListItem> {
    let Some(root) = root else {
        return vec![ThreadListItem::EmptyState];
    };
    let mut items = Vec::with_capacity(replies.len() + 3);
    if unread_after == Some(&root.ts) {
        items.push(ThreadListItem::NewDivider);
    }
    items.push(ThreadListItem::Root(root.ts.clone()));
    let new_count = match unread_after {
        Some(mark) => replies.iter().filter(|message| message.ts >= *mark).count(),
        None => 0,
    };
    if loading && replies.is_empty() {
        items.push(ThreadListItem::LoadingReplies);
    } else if !replies.is_empty() {
        items.push(ThreadListItem::RepliesDivider {
            reply_count: replies.len(),
            new_count,
        });
    }
    for (index, message, divider, grouped) in visible_replies(replies, unread_after, show_deleted) {
        if divider {
            items.push(ThreadListItem::NewDivider);
        }
        items.push(ThreadListItem::Reply {
            index,
            ts: message.ts.clone(),
            grouped,
        });
    }
    items
}

/// Compute minimal `ListState::splice` ranges transforming `old` into `new` while preserving
/// existing reply rows (and therefore the user's scroll position) across common updates such as
/// appending, deleting, or replacing a reply, or marking unread.
fn diff_thread_list_splices(
    old: &[ThreadListItem],
    new: &[ThreadListItem],
) -> Vec<(Range<usize>, usize)> {
    if old.len() == new.len() && old.iter().zip(new.iter()).all(|(a, b)| a.same_identity(b)) {
        return Vec::new();
    }
    let mut splices = Vec::new();
    let mut start = old
        .iter()
        .zip(new.iter())
        .take_while(|(a, b)| a.same_identity(b))
        .count();
    if matches!(
        (old.get(start), new.get(start)),
        (
            Some(ThreadListItem::RepliesDivider { .. }),
            Some(ThreadListItem::RepliesDivider { .. }),
        )
    ) {
        splices.push((start..start + 1, 1));
        start += 1;
        start += old[start..]
            .iter()
            .zip(new[start..].iter())
            .take_while(|(a, b)| a.same_identity(b))
            .count();
    }
    let max_suffix = (old.len() - start).min(new.len() - start);
    let suffix = old[old.len() - max_suffix..]
        .iter()
        .rev()
        .zip(new[new.len() - max_suffix..].iter().rev())
        .take_while(|(a, b)| a.same_identity(b))
        .count();
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    if start < old_end || start < new_end {
        splices.push((start..old_end, new_end - start));
    }
    splices
}

/// The replies a thread shows, in order, each with its index in `replies`, whether the "new"
/// divider sits above it, and whether it groups under the reply before it. A hidden deleted reply
/// leaves no trace: the next shown reply takes its divider and groups against the reply before the
/// deleted one.
fn visible_replies<'a, M: std::borrow::Borrow<Message>>(
    replies: &'a [M],
    unread_after: Option<&Ts>,
    show_deleted: bool,
) -> Vec<(usize, &'a Message, bool, bool)> {
    let mut shown = Vec::with_capacity(replies.len());
    let mut previous: Option<&Message> = None;
    let mut divider = false;
    for (index, raw) in replies.iter().enumerate() {
        let message = raw.borrow();
        divider |= unread_after == Some(&message.ts);
        if !show_deleted && crate::messages::is_deleted_ghost(message) {
            continue;
        }
        let grouped = !divider && previous.is_some_and(|prev| same_group(prev, message));
        shown.push((index, message, std::mem::take(&mut divider), grouped));
        previous = Some(message);
    }
    shown
}

#[cfg(test)]
mod tests {
    /// A hidden deleted reply neither splits the replies around it nor swallows the "new"
    /// divider; shown, it stands on its own like any deleted message.
    #[test]
    fn a_hidden_deleted_reply_leaves_no_trace_in_grouping_or_the_new_divider() {
        use super::{Message, Ts, UserId, visible_replies};
        let reply = |ts: &str, user: &str| Message {
            ts: Ts::from(ts),
            thread_ts: Some(Ts::from("1700000000.000100")),
            user: Some(UserId::from(user)),
            text: "hi".into(),
            ..Default::default()
        };
        let mut ghost = reply("1700000010.000100", "U0BOB");
        ghost.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        let replies = [
            reply("1700000005.000100", "U0ALICE"),
            ghost.clone(),
            reply("1700000020.000100", "U0ALICE"),
        ];
        let shape = |unread_after: Option<&Ts>, show_deleted| {
            visible_replies(&replies, unread_after, show_deleted)
                .into_iter()
                .map(|(_, message, divider, grouped)| (message.ts.as_str(), divider, grouped))
                .collect::<Vec<_>>()
        };
        let (first, last) = ("1700000005.000100", "1700000020.000100");
        assert_eq!(
            shape(None, false),
            [(first, false, false), (last, false, true)]
        );
        assert_eq!(
            shape(Some(&ghost.ts), false),
            [(first, false, false), (last, true, false)]
        );
        assert_eq!(
            shape(None, true),
            [
                (first, false, false),
                (ghost.ts.as_str(), false, false),
                (last, false, false),
            ]
        );
    }

    use super::*;
    use gpui_kit::gpui::TestAppContext;

    #[gpui::test]
    fn thread_panel_open_lru_cache_set_thread_reply_actions_subscribe_and_unread_count(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let me = fx.self_user.clone();
        let fx = Arc::new(fx);

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let subscribed_events: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let reply_broadcasts: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let slot = panel_slot.clone();
        let fx_clone = fx.clone();
        let ev_log = events.clone();
        let sub_log = subscribed_events.clone();
        let bc_log = reply_broadcasts.clone();

        struct PanelHost {
            panel: Entity<ThreadPanel>,
            _sub: Subscription,
        }
        impl Render for PanelHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.panel.clone())
            }
        }

        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx_clone, window, cx);
            *slot.borrow_mut() = Some(panel.clone());
            let host = cx.new(|cx| {
                let sub = cx.subscribe(&panel, move |_, _, ev: &ThreadPanelEvent, _| match ev {
                    ThreadPanelEvent::Reply { broadcast, .. } => {
                        ev_log.borrow_mut().push("reply");
                        bc_log.borrow_mut().push(*broadcast);
                    }
                    ThreadPanelEvent::Changed { change, .. } => match change {
                        MessageChange::React { .. } => ev_log.borrow_mut().push("react"),
                        MessageChange::Pin { .. } => ev_log.borrow_mut().push("pin"),
                        MessageChange::Edit { .. } => ev_log.borrow_mut().push("edit"),
                        MessageChange::Delete { .. } => ev_log.borrow_mut().push("delete"),
                        _ => ev_log.borrow_mut().push("changed"),
                    },
                    ThreadPanelEvent::Later(_) => ev_log.borrow_mut().push("later"),
                    ThreadPanelEvent::SetSubscribed { subscribed, .. } => {
                        ev_log.borrow_mut().push("subscribed");
                        sub_log.borrow_mut().push(*subscribed);
                    }
                    ThreadPanelEvent::Close => ev_log.borrow_mut().push("close"),
                    _ => {}
                });
                PanelHost { panel, _sub: sub }
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().unwrap();
        cx.run_until_parked();

        let ch = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1700000100.000100");
        let r1_ts = Ts::from("1700000101.000100");
        let r2_ts = Ts::from("1700000102.000100");

        let root_msg = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "root post".into(),
            ..Default::default()
        };
        let reply1 = Message {
            ts: r1_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            text: "first reply".into(),
            ..Default::default()
        };
        let reply2 = Message {
            ts: r2_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(UserId::from("U0OTHER")),
            text: "second reply".into(),
            ..Default::default()
        };

        // 1. Open uncached live thread -> loading = true; set_thread populates & caches; wrong thread ignored.
        cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root_msg.clone()), cx);
                assert!(p.loading);
                assert_eq!(p.open_thread(), Some((ch.clone(), root_ts.clone())));

                // Wrong thread ts is ignored.
                p.set_thread(
                    ch.clone(),
                    Ts::from("9999999999.000000"),
                    vec![root_msg.clone()],
                    cx,
                );
                assert!(p.loading);

                // Matching thread populates root + replies and clears loading.
                p.set_thread(
                    ch.clone(),
                    root_ts.clone(),
                    vec![root_msg.clone(), reply1.clone(), reply2.clone()],
                    cx,
                );
                assert!(!p.loading);
                assert_eq!(p.replies.len(), 2);
                assert!(p.cache.contains_key(&(ch.clone(), root_ts.clone())));

                // 2. LRU cache eviction past THREAD_CACHE_MAX (16).
                for i in 0..(THREAD_CACHE_MAX + 3) {
                    let k = (ch.clone(), Ts::from(format!("1700001{i:03}.000100")));
                    p.cache_put(k, Some(Rc::new(root_msg.clone())), Vec::new());
                }
                assert_eq!(p.cache.len(), THREAD_CACHE_MAX);
                assert_eq!(p.cache_lru.len(), THREAD_CACHE_MAX);
                assert!(
                    !p.cache.contains_key(&(ch.clone(), root_ts.clone())),
                    "oldest cached thread evicted past THREAD_CACHE_MAX"
                );

                // Re-seed our thread in cache and reopen -> instant cache hit (`loading == false`).
                p.cache_put(
                    (ch.clone(), root_ts.clone()),
                    Some(Rc::new(root_msg.clone())),
                    vec![Rc::new(reply1.clone()), Rc::new(reply2.clone())],
                );
                p.open(ch.clone(), root_ts.clone(), None, cx);
                assert!(!p.loading);
                assert_eq!(p.replies.len(), 2);

                // 3. unread_new_count counts replies >= unread_after.
                assert_eq!(p.unread_new_count(), 0);
                p.mark_unread(r2_ts.clone(), cx);
                assert_eq!(p.unread_new_count(), 1);
                p.mark_unread(r1_ts.clone(), cx);
                assert_eq!(p.unread_new_count(), 2);

                // 4. reply appends local echo and emits Reply event.
                p.reply(MessageContent::plain("third reply"), cx);
                assert_eq!(p.replies.len(), 3);

                // 5. toggle_subscribed flips root.subscribed and emits SetSubscribed.
                p.toggle_subscribed(cx);
                assert_eq!(p.root.as_ref().unwrap().subscribed, Some(true));
                p.toggle_subscribed(cx);
                assert_eq!(p.root.as_ref().unwrap().subscribed, Some(false));

                // 6. run_action: reaction, toggle reaction, pin, save for later, edit + save_edit, delete reply & root.
                p.run_action(&r1_ts, MessageAction::React("thumbsup".into()), window, cx);
                assert_eq!(p.replies[0].reactions.len(), 1);
                p.run_action(
                    &r1_ts,
                    MessageAction::ToggleReaction("thumbsup".into()),
                    window,
                    cx,
                );
                assert!(p.replies[0].reactions.is_empty());

                p.run_action(&r1_ts, MessageAction::TogglePin, window, cx);
                assert!(p.replies[0].pinned_to.contains(&ch));

                p.run_action(&r1_ts, MessageAction::SaveForLater, window, cx);
                assert!(p.saved.contains(&r1_ts));

                p.run_action(&r1_ts, MessageAction::Edit, window, cx);
                assert_eq!(p.editing.as_ref(), Some(&r1_ts));
                p.save_edit(MessageContent::plain("edited reply"), cx);
                assert_eq!(p.editing, None);
                assert_eq!(p.replies[0].text, "edited reply");

                // Deleting a reply removes only that reply; deleting root clears panel and emits Close.
                p.delete_message(&r1_ts, cx);
                assert_eq!(p.replies.len(), 2);
                assert!(!p.saved.contains(&r1_ts));

                p.delete_message(&root_ts, cx);
                assert!(p.open_thread().is_none());
                assert!(p.root.is_none());
                assert!(p.replies.is_empty());
            });
        });

        assert_eq!(*subscribed_events.borrow(), vec![true, false]);
        assert_eq!(*reply_broadcasts.borrow(), vec![false]);
        let evs = events.borrow();
        assert!(evs.contains(&"reply"));
        assert!(evs.contains(&"react"));
        assert!(evs.contains(&"pin"));
        assert!(evs.contains(&"later"));
        assert!(evs.contains(&"edit"));
        assert!(evs.contains(&"delete"));
        assert!(evs.contains(&"close"));
    }

    #[gpui::test]
    fn thread_panel_offline_rollback_cache_sync_fresh_root_and_edit_last_reply(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let mut live_fx = crate::fixtures::load();
        live_fx.sample = false;
        let fixtures = Arc::new(live_fx);
        let ch = fixtures.channels[0].id.clone();
        let me = fixtures.self_user.clone();

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        struct Host {
            panel: Entity<ThreadPanel>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.panel.clone()
            }
        }
        let slot = panel_slot.clone();
        let fx = fixtures.clone();
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| {
                let panel = ThreadPanel::new(fx, window, cx);
                *slot.borrow_mut() = Some(panel.clone());
                Host { panel }
            });
            gpui_kit::base::Root::new(view, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().unwrap();
        cx.run_until_parked();

        let root_ts = Ts::from("1700001000.000100");
        let r1_ts = Ts::from("1700001010.000100");
        let ghost_ts = Ts::from("1700001020.000100");
        let eph_ts = Ts::from("1700001030.000100");

        let root_msg = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "root v1".into(),
            ..Default::default()
        };
        let earlier_reply = Message {
            ts: r1_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            text: "same text".into(),
            ..Default::default()
        };
        let mut ghost_reply = Message {
            ts: ghost_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            text: "deleted reply".into(),
            ..Default::default()
        };
        ghost_reply.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        let eph_reply = Message {
            ts: eph_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            text: "ephemeral reply".into(),
            is_ephemeral: true,
            ..Default::default()
        };

        cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root_msg.clone()), cx);
                p.set_thread(
                    ch.clone(),
                    root_ts.clone(),
                    vec![
                        root_msg.clone(),
                        earlier_reply.clone(),
                        ghost_reply.clone(),
                        eph_reply.clone(),
                    ],
                    cx,
                );

                // 1. Offline reply does not push an optimistic echo; rolling it back must NOT
                //    delete an earlier already-sent reply that happened to share the same text.
                p.set_offline(true, cx);
                p.reply(MessageContent::plain("same text"), cx);
                assert_eq!(p.replies.len(), 3);
                p.rollback_pending_reply(&ch, &root_ts, "same text", cx);
                assert_eq!(
                    p.replies.len(),
                    3,
                    "offline rollback must not delete an already-sent reply"
                );
                assert_eq!(p.composer.read(cx).text(), "same text");

                // 2. Online reply DOES push an optimistic echo; rolling it back removes ONLY
                //    that optimistic reply and keeps the earlier reply intact.
                p.set_offline(false, cx);
                p.reply(MessageContent::plain("same text"), cx);
                assert_eq!(p.replies.len(), 4);
                p.rollback_pending_reply(&ch, &root_ts, "same text", cx);
                assert_eq!(p.replies.len(), 3);
                assert_eq!(p.replies[0].ts, r1_ts);

                // 3. edit_last_reply skips deleted ghost & ephemeral own replies.
                p.edit_last_reply(window, cx);
                assert_eq!(p.editing, Some(r1_ts.clone()));

                // 4. Reopening a cached thread with a newer seed_root prefers seed_root over stale cache.
                let mut root_v2 = root_msg.clone();
                root_v2.text = "root v2 edited".into();
                p.open(ch.clone(), root_ts.clone(), Some(root_v2), cx);
                assert_eq!(
                    p.root.as_ref().map(|m| m.text.as_str()),
                    Some("root v2 edited")
                );

                // 5. sync_cache caches mutations even on a previously uncached thread.
                let uncached_ts = Ts::from("1700002000.000100");
                let uncached_root = Message {
                    ts: uncached_ts.clone(),
                    user: Some(me.clone()),
                    text: "uncached root".into(),
                    ..Default::default()
                };
                p.open(ch.clone(), uncached_ts.clone(), Some(uncached_root), cx);
                assert!(!p.cache.contains_key(&(ch.clone(), uncached_ts.clone())));
                p.reply(MessageContent::plain("cached via sync_cache"), cx);
                assert!(p.cache.contains_key(&(ch.clone(), uncached_ts.clone())));
                p.open(ch.clone(), uncached_ts.clone(), None, cx);
                assert_eq!(p.replies.len(), 1);
                assert_eq!(p.replies[0].text, "cached via sync_cache");

                // 6. Emoji insertion, ephemeral append, rollback_pending_reply, run_action, & cancel_edit.
                p.insert_emoji(
                    &crate::emoji::EmojiChoice {
                        name: "rocket".into(),
                        glyph: Some("🚀".into()),
                    },
                    window,
                    cx,
                );
                assert!(
                    p.composer.read(cx).text().contains(":rocket:")
                        || p.composer.read(cx).text().contains('🚀'),
                    "insert_emoji must insert emoji into thread composer"
                );
                p.clear_composer(window, cx);
                assert!(p.composer.read(cx).text().is_empty());

                p.reply(MessageContent::plain("optimistic reply"), cx);
                assert!(
                    p.replies.iter().any(|m| m.text == "optimistic reply"),
                    "reply() must optimistically append the pending reply"
                );
                p.rollback_pending_reply(&ch, &uncached_ts, "optimistic reply", cx);
                assert!(
                    !p.replies.iter().any(|m| m.text == "optimistic reply"),
                    "rollback_pending_reply must remove failed reply"
                );

                let eph_notice = Message {
                    ts: Ts::from("1700002020.000100"),
                    thread_ts: Some(uncached_ts.clone()),
                    user: Some(me.clone()),
                    text: "Only visible to you".into(),
                    ..Default::default()
                };
                p.append_ephemeral(&ch, &uncached_ts, eph_notice, cx);
                assert!(
                    p.replies.iter().any(|m| m.text == "Only visible to you"),
                    "append_ephemeral must append ephemeral notice"
                );

                let target_reply = p.replies[0].clone();
                for action in [
                    MessageAction::React("thumbsup".into()),
                    MessageAction::ToggleReaction("thumbsup".into()),
                    MessageAction::SaveForLater,
                    MessageAction::CopyLink,
                    MessageAction::CopyText,
                    MessageAction::Forward,
                    MessageAction::Edit,
                ] {
                    p.run_action(&target_reply.ts, action, window, cx);
                }
                assert_eq!(p.editing, Some(target_reply.ts.clone()));
                p.cancel_edit(cx);
                assert!(p.editing.is_none());
                p.reset_deleted_overrides(cx);
            });
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn thread_panel_full_action_dispatch_editing_ephemeral_and_deleted_toggle_emit_events(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::component::WindowExt as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let me = fx.self_user.clone();
        let fx = Arc::new(fx);

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let slot = panel_slot.clone();
        let fx_in = fx.clone();
        let ev_log = events.clone();

        struct Host {
            panel: Entity<ThreadPanel>,
            _sub: Subscription,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.panel.clone())
            }
        }

        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx_in, window, cx);
            *slot.borrow_mut() = Some(panel.clone());
            let host = cx.new(|cx| {
                let sub = cx.subscribe(&panel, move |_, _, ev: &ThreadPanelEvent, _| match ev {
                    ThreadPanelEvent::PickReaction { .. } => ev_log.borrow_mut().push("pick_react"),
                    ThreadPanelEvent::Forward(_) => ev_log.borrow_mut().push("forward"),
                    ThreadPanelEvent::Later(_) => ev_log.borrow_mut().push("later"),
                    ThreadPanelEvent::MarkThreadRead { .. } => {
                        ev_log.borrow_mut().push("mark_unread")
                    }
                    ThreadPanelEvent::Changed { change, .. } => match change {
                        MessageChange::Pin { .. } => ev_log.borrow_mut().push("pin"),
                        MessageChange::BlockAction { .. } => ev_log.borrow_mut().push("block_act"),
                        MessageChange::AttachmentAction { .. } => {
                            ev_log.borrow_mut().push("attach_act")
                        }
                        _ => ev_log.borrow_mut().push("changed"),
                    },
                    ThreadPanelEvent::OpenProfile(_) => ev_log.borrow_mut().push("profile"),
                    ThreadPanelEvent::ViewHistory { .. } => ev_log.borrow_mut().push("history"),
                    ThreadPanelEvent::AddToList { .. } => ev_log.borrow_mut().push("add_list"),
                    ThreadPanelEvent::SendToChannel { .. } => ev_log.borrow_mut().push("send_ch"),
                    ThreadPanelEvent::JoinHuddle(_) => ev_log.borrow_mut().push("join_huddle"),
                    ThreadPanelEvent::OpenImage { .. } => ev_log.borrow_mut().push("open_image"),
                    _ => {}
                });
                Host { panel, _sub: sub }
            });
            gpui_kit::base::Root::new(host, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("mounted ThreadPanel");

        let ch = ChannelId::from("C0ENG");
        let root_ts = Ts::from("1700001000.000100");
        let r1_ts = Ts::from("1700001001.000100");
        let eph_ts = Ts::from("1700001002.000100");
        let del_ts = Ts::from("1700001003.000100");

        let root_msg = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "Release readiness root".into(),
            files: vec![slackless_core::types::File {
                id: slackless_core::types::FileId::from("F0IMG1"),
                name: Some("arch.png".into()),
                mimetype: Some("image/png".into()),
                url_private: Some("https://files.slack.com/arch.png".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let reply1 = Message {
            ts: r1_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            bot_id: Some(slackless_core::types::BotId::from("B01")),
            bot_profile: Some(slackless_core::types::BotProfile {
                app_id: Some("A01".into()),
                ..Default::default()
            }),
            text: "Ready to deploy".into(),
            ..Default::default()
        };
        let eph_reply = Message {
            ts: eph_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            subtype: Some("ephemeral".into()),
            text: "Slash command notice".into(),
            ..Default::default()
        };
        let deleted_reply = Message {
            ts: del_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me.clone()),
            subtype: Some("tombstone".into()),
            text: "Deleted message".into(),
            ..Default::default()
        };

        cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root_msg.clone()), cx);
                p.set_thread(
                    ch.clone(),
                    root_ts.clone(),
                    vec![
                        root_msg.clone(),
                        reply1.clone(),
                        eph_reply.clone(),
                        deleted_reply.clone(),
                    ],
                    cx,
                );
                // Toggle deleted visibility & stage a GIF into the thread composer.
                p.toggle_deleted(&del_ts, cx);
                assert!(p.toggled_deleted.contains(&del_ts));
                p.stage_gif(
                    slackless_core::api::GifItem {
                        id: "g1".into(),
                        title: "Celebrate".into(),
                        url: "https://media.giphy.com/media/1/giphy.gif".into(),
                        preview_url: "https://media.giphy.com/media/1/200.gif".into(),
                        still_url: "https://media.giphy.com/media/1/200_s.gif".into(),
                    },
                    window,
                    cx,
                );
                assert!(
                    p.composer.read(cx).pending_gif.is_some(),
                    "stage_gif must stage GIF in thread composer"
                );

                // Edit mode + insert_edit_emoji updates the inline edit buffer.
                p.run_action(&r1_ts, MessageAction::Edit, window, cx);
                p.insert_edit_emoji(
                    &crate::emoji::EmojiChoice {
                        name: "tada".into(),
                        glyph: Some("🎉".into()),
                    },
                    window,
                    cx,
                );
                assert!(
                    p.edit_composer.read(cx).text().contains("🎉")
                        || p.edit_composer.read(cx).text().contains(":tada:"),
                    "insert_edit_emoji must append emoji to inline edit composer"
                );
                p.cancel_edit(cx);

                // Table-driven dispatch of all remaining ThreadPanel actions.
                for (ts, action) in [
                    (
                        r1_ts.clone(),
                        MessageAction::PickReaction(gpui::point(gpui::px(20.), gpui::px(20.))),
                    ),
                    (r1_ts.clone(), MessageAction::ReplyInThread),
                    (
                        r1_ts.clone(),
                        MessageAction::RemindMe(crate::later::Remind::InTwentyMinutes),
                    ),
                    (r1_ts.clone(), MessageAction::MarkUnread),
                    (r1_ts.clone(), MessageAction::TogglePin),
                    (
                        r1_ts.clone(),
                        MessageAction::OpenProfile(UserId::from("U0ALICE")),
                    ),
                    (r1_ts.clone(), MessageAction::ViewHistory),
                    (r1_ts.clone(), MessageAction::AddToList),
                    (r1_ts.clone(), MessageAction::SendToChannel),
                    (r1_ts.clone(), MessageAction::JoinHuddle),
                    (
                        root_ts.clone(),
                        MessageAction::OpenImage(crate::image_viewer::ImageOrigin::File(0)),
                    ),
                    (
                        r1_ts.clone(),
                        MessageAction::BlockAction {
                            action: serde_json::json!({
                                "type": "button",
                                "block_id": "b1",
                                "action_id": "a1",
                                "value": "ok"
                            }),
                            attachment: None,
                        },
                    ),
                    (
                        r1_ts.clone(),
                        MessageAction::AttachmentAction(crate::actions::AttachmentActionClick {
                            attachment_id: "1".into(),
                            callback_id: "cb1".into(),
                            action: serde_json::json!({
                                "name": "approve",
                                "text": "Approve",
                                "type": "button",
                                "value": "yes"
                            }),
                        }),
                    ),
                ] {
                    p.run_action(&ts, action, window, cx);
                }

                // DismissEphemeral removes the ephemeral reply from the thread.
                p.run_action(&eph_ts, MessageAction::DismissEphemeral, window, cx);
                assert!(!p.replies.iter().any(|m| m.ts == eph_ts));
            });
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let log = events.borrow();
        for expected in [
            "pick_react",
            "later",
            "mark_unread",
            "pin",
            "profile",
            "history",
            "add_list",
            "send_ch",
            "join_huddle",
            "open_image",
            "block_act",
            "attach_act",
        ] {
            assert!(
                log.contains(&expected),
                "expected ThreadPanelEvent {expected}; got {:?}",
                *log
            );
        }

        for action in [MessageAction::RemindCustom, MessageAction::Delete] {
            cx.update(|window, cx| {
                panel.update(cx, |p, cx| p.run_action(&r1_ts, action, window, cx));
                let _ = window.draw(cx);
                assert!(window.has_active_dialog(cx));
                window.close_dialog(cx);
            });
        }
    }

    #[gpui::test]
    fn thread_panel_composer_and_edit_composer_events_emit_expected_outcomes(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Point, px};
        use slackless_core::domain::slash::parse as parse_slash;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let self_uid = fx.self_user.clone();
        let root_ts = Ts::from("1700010000.000100");
        let self_reply_ts = Ts::from("1700010001.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(self_uid.clone()),
            text: "thread root".into(),
            ..Default::default()
        };
        let self_reply = Message {
            ts: self_reply_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(self_uid),
            text: "initial reply".into(),
            ..Default::default()
        };

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(520.), px(720.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            cx.subscribe(&panel, move |_, _, ev: &ThreadPanelEvent, _| {
                let tag = match ev {
                    ThreadPanelEvent::Reply { .. } => "replied",
                    ThreadPanelEvent::ReplyWithFiles { .. } => "reply_files",
                    ThreadPanelEvent::PickEmoji(_) => "pick_emoji",
                    ThreadPanelEvent::PickGif(_) => "pick_gif",
                    ThreadPanelEvent::SlashCommand(_) => "slash",
                    ThreadPanelEvent::Schedule { .. } => "schedule",
                    ThreadPanelEvent::ScheduleCustom { .. } => "schedule_custom",
                    ThreadPanelEvent::Typing => "typing",
                    ThreadPanelEvent::PickEditEmoji(_) => "pick_edit_emoji",
                    ThreadPanelEvent::Changed {
                        change: MessageChange::Edit { .. },
                        ..
                    } => "edited",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let (composer, edit_composer) = vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root.clone()), cx);
                p.set_thread(ch.clone(), root_ts.clone(), vec![root, self_reply], cx);
                p.reply_hint = true;
                cx.notify();
            });
            let _ = window.draw(cx);
            let p = panel.read(cx);
            (p.composer.clone(), p.edit_composer.clone())
        });

        let pt = Point::new(px(40.), px(40.));
        vcx.update(|_, cx| {
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("with file")),
                    files: vec![PendingAttachment {
                        id: 1,
                        filename: "note.txt".into(),
                        bytes: b"hi".to_vec(),
                        preview: None,
                    }],
                });
                cx.emit(ComposerEvent::OpenEmojiPicker(pt));
                cx.emit(ComposerEvent::OpenGifPicker(pt));
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/shrug done").expect("parse /shrug"),
                ));
                cx.emit(ComposerEvent::SlashCommand(
                    parse_slash("/custom arg").expect("parse /custom"),
                ));
                cx.emit(ComposerEvent::Schedule {
                    text: "later".into(),
                    when: crate::drafts::SendLater::InOneHour,
                });
                cx.emit(ComposerEvent::ScheduleCustom("custom time".into()));
                cx.emit(ComposerEvent::Typing);
                cx.emit(ComposerEvent::EditLast);
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let p = panel.read(cx);
            assert!(
                p.replies.iter().any(|m| m.text.contains("¯\\_(ツ)_/¯")),
                "SlashKind::Shrug must append formatted shrug reply"
            );
            assert!(
                p.editing.is_some(),
                "ComposerEvent::EditLast must start editing the latest self reply"
            );
        });

        vcx.update(|_, cx| {
            edit_composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::OpenEmojiPicker(pt));
                cx.emit(ComposerEvent::Submit(MessageContent::plain("edited reply")));
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let p = panel.read(cx);
            assert!(p.editing.is_none());
            assert!(p.replies.iter().any(|m| m.text == "edited reply"));
        });

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| p.begin_edit(self_reply_ts.clone(), window, cx));
            assert_eq!(panel.read(cx).editing, Some(self_reply_ts.clone()));
        });
        vcx.update(|_, cx| {
            edit_composer.update(cx, |_, cx| cx.emit(ComposerEvent::Cancel));
        });
        vcx.run_until_parked();
        assert!(vcx.update(|_, cx| panel.read(cx).editing.is_none()));

        assert_eq!(
            events.borrow().as_slice(),
            &[
                "reply_files",
                "pick_emoji",
                "pick_gif",
                "replied",
                "slash",
                "schedule",
                "schedule_custom",
                "typing",
                "pick_edit_emoji",
                "edited",
            ]
        );
    }

    #[gpui::test]
    fn thread_panel_header_more_menu_loading_and_unread_divider_work(cx: &mut TestAppContext) {
        use gpui::{Modifiers, px};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let self_uid = fx.self_user.clone();
        let root_ts = Ts::from("1700020000.000100");
        let reply_ts = Ts::from("1700020001.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(self_uid.clone()),
            text: "root post".into(),
            subscribed: Some(false),
            ..Default::default()
        };
        let reply = Message {
            ts: reply_ts,
            thread_ts: Some(root_ts.clone()),
            user: Some(self_uid),
            text: "first reply".into(),
            ..Default::default()
        };

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(520.), px(720.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            cx.subscribe(&panel, move |_, _, ev: &ThreadPanelEvent, _| {
                let tag = match ev {
                    ThreadPanelEvent::SetSubscribed {
                        subscribed: true, ..
                    } => "sub_on",
                    ThreadPanelEvent::SetSubscribed {
                        subscribed: false, ..
                    } => "sub_off",
                    ThreadPanelEvent::Summarize { .. } => "summarize",
                    ThreadPanelEvent::Export { markdown: true, .. } => "export_md",
                    ThreadPanelEvent::Export {
                        markdown: false, ..
                    } => "export_json",
                    _ => "other",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        // Initial loading state (root present, no replies yet) renders cleanly, then populate with unread_after=root.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root.clone()), cx);
                p.loading = true;
                cx.notify();
            });
            let _ = window.draw(cx);
            assert!(panel.read(cx).loading && panel.read(cx).replies.is_empty());

            panel.update(cx, |p, cx| {
                p.set_thread(ch.clone(), root_ts.clone(), vec![root, reply], cx);
                p.unread_after = Some(root_ts.clone());
                cx.notify();
            });
            let _ = window.draw(cx);
        });

        let more_pt = vcx
            .debug_bounds("thread-more")
            .expect("thread-more button must render")
            .center();
        for (keys, expected) in [
            ("down enter", Some("sub_on")),
            ("down down down enter", Some("summarize")),
            ("down down down down enter", Some("export_md")),
            ("down down down down down enter", Some("export_json")),
            ("down down enter", None),
        ] {
            vcx.simulate_click(more_pt, Modifiers::default());
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.simulate_keystrokes(keys);
            vcx.run_until_parked();
            if let Some(tag) = expected {
                assert!(
                    events.borrow().contains(&tag),
                    "thread-more action `{keys}` must emit {tag}; got {:?}",
                    events.borrow()
                );
            } else {
                let clip = vcx.read_from_clipboard().and_then(|c| c.text());
                assert!(
                    clip.as_deref().is_some_and(|s| s.contains("/archives/")),
                    "Copy link must write Slack archive URL to clipboard, got {clip:?}"
                );
            }
        }
        assert_eq!(
            panel.read_with(&vcx, |p, _| p.root.as_ref().and_then(|r| r.subscribed)),
            Some(true),
            "toggling follow must update root.subscribed to Some(true)"
        );
    }

    #[gpui::test]
    fn switching_threads_isolates_drafts_attachments_and_gifs_and_prunes_pending_optimistic(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let me = fx.self_user.clone();
        let ts_a = Ts::from("1700030000.000100");
        let ts_b = Ts::from("1700030001.000100");
        let reply_a_ts = Ts::from("1700030000.000200");
        let root_a = Message {
            ts: ts_a.clone(),
            user: Some(me.clone()),
            text: "thread A".into(),
            ..Default::default()
        };
        let reply_a = Message {
            ts: reply_a_ts.clone(),
            thread_ts: Some(ts_a.clone()),
            user: Some(me.clone()),
            text: "reply in A".into(),
            ..Default::default()
        };
        let root_b = Message {
            ts: ts_b.clone(),
            user: Some(me),
            text: "thread B".into(),
            ..Default::default()
        };

        let forwarded: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let forwarded_cb = forwarded.clone();
        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            cx.subscribe(&panel, move |_, _, ev: &ThreadPanelEvent, _| {
                if let ThreadPanelEvent::Forward(link) = ev {
                    forwarded_cb.borrow_mut().push(link.clone());
                }
            })
            .detach();
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");

        cx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), ts_a.clone(), Some(root_a.clone()), cx);
                p.set_thread(ch.clone(), ts_a.clone(), vec![root_a.clone(), reply_a], cx);

                // Stage draft text, a file attachment, and a GIF in thread A.
                p.composer
                    .update(cx, |c, cx| c.load_draft("unsent reply for A", cx));
                p.composer.update(cx, |c, cx| {
                    c.restore_attachments(
                        vec![PendingAttachment {
                            id: 77,
                            filename: "secret.txt".into(),
                            bytes: b"payload".to_vec(),
                            preview: None,
                        }],
                        cx,
                    );
                });
                p.stage_gif(
                    slackless_core::api::GifItem {
                        id: "gA".into(),
                        title: "Wave".into(),
                        url: "https://media.giphy.com/media/a/giphy.gif".into(),
                        preview_url: "https://media.giphy.com/media/a/200.gif".into(),
                        still_url: "https://media.giphy.com/media/a/200_s.gif".into(),
                    },
                    window,
                    cx,
                );
                assert_eq!(p.composer.read(cx).text(), "unsent reply for A");
                assert_eq!(p.composer.read(cx).attachments().len(), 1);
                assert!(p.composer.read(cx).pending_gif.is_some());

                // Copy link & Forward on a thread reply must include `thread_ts=` query param.
                p.run_action(&reply_a_ts, MessageAction::CopyLink, window, cx);
                p.run_action(&reply_a_ts, MessageAction::Forward, window, cx);

                // Switching to thread B clears A's draft, attachment, and GIF from the composer.
                p.open(ch.clone(), ts_b.clone(), Some(root_b.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "");
                assert!(p.composer.read(cx).attachments().is_empty());
                assert!(p.composer.read(cx).pending_gif.is_none());

                // Drafting in B and returning to A restores A's draft while keeping B's saved.
                p.composer
                    .update(cx, |c, cx| c.load_draft("draft for B", cx));
                p.open(ch.clone(), ts_a.clone(), Some(root_a), cx);
                assert_eq!(p.composer.read(cx).text(), "unsent reply for A");
                p.open(ch.clone(), ts_b.clone(), Some(root_b.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "draft for B");

                // Optimistic replies survive unrelated reloads before echo arrives and are pruned
                // cleanly once the authoritative echoed reply appears in `set_thread`.
                p.reply(MessageContent::plain("optimistic B"), cx);
                assert!(
                    p.pending_optimistic
                        .iter()
                        .any(|(c, t, _)| *c == ch && *t == ts_b)
                );
                p.set_thread(ch.clone(), ts_b.clone(), vec![root_b.clone()], cx);
                assert!(
                    p.pending_optimistic
                        .iter()
                        .any(|(c, t, _)| *c == ch && *t == ts_b),
                    "set_thread without echo must preserve in-flight pending_optimistic entries"
                );
                assert_eq!(p.replies.len(), 1);
                let echoed_b = Message {
                    ts: Ts::from("1700030001.000500"),
                    thread_ts: Some(ts_b.clone()),
                    user: root_b.user.clone(),
                    text: "optimistic B".into(),
                    ..Default::default()
                };
                p.set_thread(ch.clone(), ts_b.clone(), vec![root_b, echoed_b], cx);
                assert!(
                    !p.pending_optimistic
                        .iter()
                        .any(|(c, t, _)| *c == ch && *t == ts_b),
                    "set_thread with echoed reply must prune pending_optimistic entries for the loaded thread"
                );
                assert_eq!(
                    p.replies.len(),
                    1,
                    "echoed reply must replace the optimistic copy without duplicating"
                );
            });
        });
        cx.run_until_parked();

        let clip = cx
            .read_from_clipboard()
            .and_then(|c| c.text())
            .expect("CopyLink must write clipboard");
        assert!(
            clip.contains(&format!("thread_ts={}", ts_a.as_str())),
            "reply CopyLink must include thread_ts, got {clip}"
        );
        assert!(
            forwarded
                .borrow()
                .first()
                .is_some_and(|l| l.contains(&format!("thread_ts={}", ts_a.as_str()))),
            "reply Forward must include thread_ts, got {:?}",
            forwarded.borrow()
        );
    }

    #[test]
    fn thread_list_items_sequence_and_diff_splices() {
        let root_ts = Ts::from("1700000000.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(UserId::from("U0ALICE")),
            text: "root".into(),
            ..Default::default()
        };
        let mk_reply = |ts: &str, user: &str| {
            Rc::new(Message {
                ts: Ts::from(ts),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from(user)),
                text: "reply".into(),
                ..Default::default()
            })
        };

        // 1. Empty state when no root is selected.
        assert_eq!(
            build_list_items(None, &[], false, None, false),
            vec![ThreadListItem::EmptyState]
        );

        // 2. Loading replies placeholder when root is present and replies are loading.
        assert_eq!(
            build_list_items(Some(&root), &[], true, None, false),
            vec![
                ThreadListItem::Root(root_ts.clone()),
                ThreadListItem::LoadingReplies,
            ]
        );

        // 3. Root + RepliesDivider + grouped/ungrouped replies + deleted ghost handling + NewDivider.
        let r0 = mk_reply("1700000005.000100", "U0ALICE");
        let r1 = mk_reply("1700000010.000100", "U0ALICE");
        let mut ghost_msg = Message {
            ts: Ts::from("1700000015.000100"),
            thread_ts: Some(root_ts.clone()),
            user: Some(UserId::from("U0BOB")),
            text: "deleted".into(),
            ..Default::default()
        };
        ghost_msg.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        let ghost = Rc::new(ghost_msg);
        let r3 = mk_reply("1700000020.000100", "U0ALICE");
        let replies = vec![r0.clone(), r1.clone(), ghost.clone(), r3.clone()];

        // Hidden deleted ghost leaves r3 grouped under r1.
        assert_eq!(
            build_list_items(Some(&root), &replies, false, None, false),
            vec![
                ThreadListItem::Root(root_ts.clone()),
                ThreadListItem::RepliesDivider {
                    reply_count: 4,
                    new_count: 0,
                },
                ThreadListItem::Reply {
                    index: 0,
                    ts: r0.ts.clone(),
                    grouped: false,
                },
                ThreadListItem::Reply {
                    index: 1,
                    ts: r1.ts.clone(),
                    grouped: true,
                },
                ThreadListItem::Reply {
                    index: 3,
                    ts: r3.ts.clone(),
                    grouped: true,
                },
            ]
        );

        // Showing deleted messages includes ghost at index 2 and breaks grouping on r3.
        assert_eq!(
            build_list_items(Some(&root), &replies, false, None, true),
            vec![
                ThreadListItem::Root(root_ts.clone()),
                ThreadListItem::RepliesDivider {
                    reply_count: 4,
                    new_count: 0,
                },
                ThreadListItem::Reply {
                    index: 0,
                    ts: r0.ts.clone(),
                    grouped: false,
                },
                ThreadListItem::Reply {
                    index: 1,
                    ts: r1.ts.clone(),
                    grouped: true,
                },
                ThreadListItem::Reply {
                    index: 2,
                    ts: ghost.ts.clone(),
                    grouped: false,
                },
                ThreadListItem::Reply {
                    index: 3,
                    ts: r3.ts.clone(),
                    grouped: false,
                },
            ]
        );

        // NewDivider before root and before a reply (breaking grouping on that reply).
        assert_eq!(
            build_list_items(Some(&root), &replies[..2], false, Some(&root_ts), false),
            vec![
                ThreadListItem::NewDivider,
                ThreadListItem::Root(root_ts.clone()),
                ThreadListItem::RepliesDivider {
                    reply_count: 2,
                    new_count: 2,
                },
                ThreadListItem::Reply {
                    index: 0,
                    ts: r0.ts.clone(),
                    grouped: false,
                },
                ThreadListItem::Reply {
                    index: 1,
                    ts: r1.ts.clone(),
                    grouped: true,
                },
            ]
        );
        assert_eq!(
            build_list_items(Some(&root), &replies[..2], false, Some(&r1.ts), false),
            vec![
                ThreadListItem::Root(root_ts.clone()),
                ThreadListItem::RepliesDivider {
                    reply_count: 2,
                    new_count: 1,
                },
                ThreadListItem::Reply {
                    index: 0,
                    ts: r0.ts.clone(),
                    grouped: false,
                },
                ThreadListItem::NewDivider,
                ThreadListItem::Reply {
                    index: 1,
                    ts: r1.ts.clone(),
                    grouped: false,
                },
            ]
        );

        // 4. diff_thread_list_splices preserves existing replies across tail appends.
        let before = build_list_items(Some(&root), &replies[..2], false, None, false);
        let r2_live = mk_reply("1700000012.000100", "U0BOB");
        let after = build_list_items(
            Some(&root),
            &[r0.clone(), r1.clone(), r2_live],
            false,
            None,
            false,
        );
        assert_eq!(diff_thread_list_splices(&before, &before), vec![]);
        assert_eq!(
            diff_thread_list_splices(&before, &after),
            vec![(1..2, 1), (4..4, 1)]
        );

        // Loading -> loaded replaces only LoadingReplies while preserving Root.
        let loading_items = build_list_items(Some(&root), &[], true, None, false);
        assert_eq!(
            diff_thread_list_splices(&loading_items, &before),
            vec![(1..2, 3)]
        );

        // 5. Deleting a middle reply splices ONLY that reply's exact slot (preserving tail rows).
        let m0 = mk_reply("1700000100.000100", "U0ALICE");
        let m1 = mk_reply("1700000200.000100", "U0BOB");
        let m2 = mk_reply("1700000300.000100", "U0CAROL");
        let m3 = mk_reply("1700000400.000100", "U0DAVE");
        let four = build_list_items(
            Some(&root),
            &[m0.clone(), m1.clone(), m2.clone(), m3.clone()],
            false,
            None,
            false,
        );
        let without_m1 = build_list_items(
            Some(&root),
            &[m0.clone(), m2.clone(), m3.clone()],
            false,
            None,
            false,
        );
        assert_eq!(
            diff_thread_list_splices(&four, &without_m1),
            vec![(1..2, 1), (3..4, 0)],
            "deleting r1 must remove slot 3..4 directly and keep r2..r3 intact"
        );

        // 6. Replacing a reply at the same index with a different Ts splices that exact slot.
        let m1_replacement = mk_reply("1700000205.000100", "U0BOB");
        let replaced_m1 = build_list_items(
            Some(&root),
            &[m0, m1_replacement, m2, m3],
            false,
            None,
            false,
        );
        assert_eq!(
            diff_thread_list_splices(&four, &replaced_m1),
            vec![(3..4, 1)],
            "replacing a reply at the same index with a new Ts must invalidate slot 3..4"
        );
    }

    #[gpui::test]
    fn thread_panel_virtualized_reveal_append_preserves_scroll_and_rc_make_mut_invalidates(
        cx: &mut TestAppContext,
    ) {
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

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(480.), px(420.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let root_ts = Ts::from("1700050000.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "virtualized thread root".into(),
            ..Default::default()
        };
        let mut msgs = vec![root.clone()];
        for i in 1..=25_u32 {
            msgs.push(Message {
                ts: Ts::from(format!("1700050{i:03}.000100")),
                thread_ts: Some(root_ts.clone()),
                user: Some(if i % 2 == 1 {
                    me.clone()
                } else {
                    UserId::from("U0OTHER")
                }),
                text: format!("reply number {i}"),
                ..Default::default()
            });
        }
        let r0_ts = msgs[1].ts.clone();
        let r24_ts = msgs[25].ts.clone();

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                // Initially empty state -> 1 item.
                assert_eq!(p.list_items, vec![ThreadListItem::EmptyState]);
                assert_eq!(p.list_state.item_count(), 1);

                p.open(ch.clone(), root_ts.clone(), Some(root.clone()), cx);
                assert_eq!(
                    p.list_items,
                    vec![
                        ThreadListItem::Root(root_ts.clone()),
                        ThreadListItem::LoadingReplies,
                    ]
                );
                assert_eq!(p.list_state.item_count(), 2);

                // Reveal for an unloaded ts stays pending until set_thread supplies it.
                p.reveal(r24_ts.clone(), cx);
            });
            let _ = window.draw(cx);
            assert_eq!(panel.read(cx).reveal, Some(r24_ts.clone()));

            // Load 25 replies: list_items has Root + RepliesDivider + 25 replies = 27 items.
            panel.update(cx, |p, cx| {
                p.set_thread(ch.clone(), root_ts.clone(), msgs.clone(), cx);
                assert_eq!(p.list_items.len(), 27);
                assert_eq!(p.list_state.item_count(), 27);
                assert_eq!(p.item_index_for_ts(&root_ts), Some(0));
                assert_eq!(p.item_index_for_ts(&r0_ts), Some(2));
                assert_eq!(p.item_index_for_ts(&r24_ts), Some(26));
                assert_eq!(p.item_index_for_ts(&Ts::from("9999999999.000000")), None);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            // Reveal resolved r24_ts, cleared self.reveal, and scrolled down past index 0.
            assert_eq!(panel.read(cx).reveal, None);
            assert!(
                panel.read(cx).list_state.logical_scroll_top().item_ix > 0,
                "reveal must scroll the virtualized list down to the target reply"
            );

            // Pin scroll at item 8, then receive an incoming reply via set_thread: count grows
            // without resetting the reader's scroll anchor.
            panel.update(cx, |p, _| {
                p.list_state.scroll_to(ListOffset {
                    item_ix: 8,
                    offset_in_item: px(0.),
                });
            });
            let _ = window.draw(cx);
            assert_eq!(panel.read(cx).list_state.logical_scroll_top().item_ix, 8);

            let mut with_incoming = msgs.clone();
            with_incoming.push(Message {
                ts: Ts::from("1700050026.000100"),
                thread_ts: Some(root_ts.clone()),
                user: Some(UserId::from("U0OTHER")),
                text: "incoming reply while scrolled up".into(),
                ..Default::default()
            });
            panel.update(cx, |p, cx| {
                p.set_thread(ch.clone(), root_ts.clone(), with_incoming, cx);
                assert_eq!(p.list_items.len(), 28);
                assert_eq!(p.list_state.item_count(), 28);
            });
            let _ = window.draw(cx);
            assert_eq!(
                panel.read(cx).list_state.logical_scroll_top().item_ix,
                8,
                "incoming reply via set_thread must preserve the current scroll anchor"
            );

            // Sending our own reply scrolls to reveal the newly appended reply at the bottom.
            panel.update(cx, |p, cx| {
                p.reply(MessageContent::plain("appended reply"), cx);
                assert_eq!(p.list_items.len(), 29);
                assert_eq!(p.list_state.item_count(), 29);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            assert!(
                panel.read(cx).list_state.logical_scroll_top().item_ix > 8,
                "sending a reply must scroll down to reveal the newly appended reply"
            );

            // Rc::make_mut on reaction/edit updates the Rc allocation (for BodyCache invalidation)
            // while read-only CopyText keeps the existing Rc pointer intact.
            panel.update(cx, |p, cx| {
                let ptr_before = Rc::as_ptr(&p.replies[0]);
                p.run_action(&r0_ts, MessageAction::CopyText, window, cx);
                assert_eq!(
                    Rc::as_ptr(&p.replies[0]),
                    ptr_before,
                    "read-only action must not clone Rc<Message>"
                );

                p.add_reaction(&r0_ts, "fire", cx);
                let ptr_after_react = Rc::as_ptr(&p.replies[0]);
                assert_ne!(
                    ptr_after_react, ptr_before,
                    "add_reaction must detach Rc via Rc::make_mut so BodyCache invalidates"
                );
                assert!(p.replies[0].reactions.iter().any(|r| r.name == "fire"));
                let cached_r0 = &p.cache.get(&(ch.clone(), root_ts.clone())).unwrap().1[0];
                assert!(Rc::ptr_eq(&p.replies[0], cached_r0));

                p.run_action(&r0_ts, MessageAction::Edit, window, cx);
                p.save_edit(MessageContent::plain("edited via rc make_mut"), cx);
                let ptr_after_edit = Rc::as_ptr(&p.replies[0]);
                assert_ne!(
                    ptr_after_edit, ptr_after_react,
                    "save_edit must detach Rc via Rc::make_mut so BodyCache invalidates"
                );
                assert_eq!(p.replies[0].text, "edited via rc make_mut");
                let cached_r0 = &p.cache.get(&(ch.clone(), root_ts.clone())).unwrap().1[0];
                assert!(Rc::ptr_eq(&p.replies[0], cached_r0));
            });
        });
    }

    #[gpui::test]
    fn set_thread_preserves_ephemerals_and_inflight_optimistic_replies_until_echo(
        cx: &mut TestAppContext,
    ) {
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

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");

        let root_a_ts = Ts::from("1700060000.000100");
        let root_b_ts = Ts::from("1700061000.000100");
        let root_a = Message {
            ts: root_a_ts.clone(),
            channel: Some(ch.clone()),
            user: Some(me.clone()),
            text: "thread A root".into(),
            ..Default::default()
        };
        let root_b = Message {
            ts: root_b_ts.clone(),
            channel: Some(ch.clone()),
            user: Some(me.clone()),
            text: "thread B root".into(),
            ..Default::default()
        };
        let older_same_text = Message {
            ts: Ts::from("1700060001.000100"),
            thread_ts: Some(root_a_ts.clone()),
            user: Some(me.clone()),
            text: "ok".into(),
            ..Default::default()
        };
        let other_reply = Message {
            ts: Ts::from("1700060005.000100"),
            thread_ts: Some(root_a_ts.clone()),
            user: Some(UserId::from("U0OTHER")),
            text: "unrelated update".into(),
            ..Default::default()
        };
        let eph_ts = Ts::from("1700060003.000100");
        let eph_notice = Message {
            ts: eph_ts.clone(),
            thread_ts: Some(root_a_ts.clone()),
            text: "Only visible to you".into(),
            is_ephemeral: true,
            ..Default::default()
        };

        cx.update(|_window, cx| {
            panel.update(cx, |p, cx| {
                // Load thread A with an existing "ok" reply from self.
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                p.set_thread(
                    ch.clone(),
                    root_a_ts.clone(),
                    vec![root_a.clone(), older_same_text.clone()],
                    cx,
                );

                // (a) Append an ephemeral notice and trigger a same-thread store reload.
                assert!(p.append_ephemeral(&ch, &root_a_ts, eph_notice, cx));
                p.set_thread(
                    ch.clone(),
                    root_a_ts.clone(),
                    vec![root_a.clone(), older_same_text.clone(), other_reply.clone()],
                    cx,
                );
                let ts_order: Vec<&str> = p.replies.iter().map(|m| m.ts.as_str()).collect();
                assert_eq!(
                    ts_order,
                    vec![
                        older_same_text.ts.as_str(),
                        eph_ts.as_str(),
                        other_reply.ts.as_str(),
                    ],
                    "ephemeral reply must survive same-thread set_thread in timestamp order"
                );

                // Repeated reload must not duplicate the preserved ephemeral reply.
                p.set_thread(
                    ch.clone(),
                    root_a_ts.clone(),
                    vec![root_a.clone(), older_same_text.clone(), other_reply.clone()],
                    cx,
                );
                assert_eq!(
                    p.replies.iter().filter(|m| m.ts == eph_ts).count(),
                    1,
                    "preserved ephemeral reply must not duplicate across reloads"
                );

                // (b) Send an optimistic reply with repeated text "ok". An unrelated set_thread
                // reload before echo arrives must preserve BOTH the ephemeral and the optimistic
                // reply (without falsely matching `older_same_text`).
                p.reply(MessageContent::plain("ok"), cx);
                assert_eq!(p.replies.len(), 4);
                assert_eq!(p.pending_optimistic.len(), 1);
                let opt_ts = p.pending_optimistic[0].2.clone();

                p.set_thread(
                    ch.clone(),
                    root_a_ts.clone(),
                    vec![root_a.clone(), older_same_text.clone(), other_reply.clone()],
                    cx,
                );
                assert!(
                    p.replies.iter().any(|m| m.ts == opt_ts),
                    "in-flight optimistic reply must survive unrelated set_thread before echo"
                );
                assert_eq!(
                    p.pending_optimistic.len(),
                    1,
                    "unconfirmed optimistic entry must remain in pending_optimistic"
                );
                assert!(p.replies.iter().any(|m| m.ts == eph_ts));

                // Once the echoed reply arrives in loaded_replies, deduplicate cleanly and clear
                // the confirmed entry from `pending_optimistic`.
                let echoed_ts = Ts::from("1700060010.000100");
                let echoed = Message {
                    ts: echoed_ts.clone(),
                    thread_ts: Some(root_a_ts.clone()),
                    user: Some(me.clone()),
                    text: "ok".into(),
                    ..Default::default()
                };
                p.set_thread(
                    ch.clone(),
                    root_a_ts.clone(),
                    vec![
                        root_a.clone(),
                        older_same_text.clone(),
                        other_reply.clone(),
                        echoed,
                    ],
                    cx,
                );
                assert!(
                    p.pending_optimistic.is_empty(),
                    "confirmed optimistic reply must be pruned from pending_optimistic"
                );
                assert!(
                    !p.replies.iter().any(|m| m.ts == opt_ts),
                    "synthetic optimistic ts must be replaced by echoed reply"
                );
                assert!(p.replies.iter().any(|m| m.ts == echoed_ts));
                assert_eq!(
                    p.replies.iter().filter(|m| m.text == "ok").count(),
                    2,
                    "older 'ok' + echoed 'ok' must leave exactly 2 replies with no duplicate"
                );
                assert!(
                    p.replies.iter().any(|m| m.ts == eph_ts),
                    "ephemeral reply must still survive when optimistic echo arrives"
                );

                // Opening a DIFFERENT thread must NOT carry over thread A's ephemeral reply.
                p.open(ch.clone(), root_b_ts.clone(), Some(root_b.clone()), cx);
                p.set_thread(ch.clone(), root_b_ts.clone(), vec![root_b], cx);
                assert!(
                    !p.replies.iter().any(|m| m.is_ephemeral),
                    "switching to a different thread must clear the previous thread's ephemerals"
                );
            });
        });
    }

    #[gpui::test]
    fn reply_scrolls_to_reveal_last_item_in_tall_thread(cx: &mut TestAppContext) {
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

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(440.), px(360.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let root_ts = Ts::from("1700070000.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "tall thread root".into(),
            ..Default::default()
        };
        let mut msgs = vec![root.clone()];
        for i in 1..=30_u32 {
            msgs.push(Message {
                ts: Ts::from(format!("1700070{i:03}.000100")),
                thread_ts: Some(root_ts.clone()),
                user: Some(if i % 2 == 0 {
                    me.clone()
                } else {
                    UserId::from("U0OTHER")
                }),
                text: format!("tall thread reply #{i}"),
                ..Default::default()
            });
        }

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root), cx);
                p.set_thread(ch.clone(), root_ts.clone(), msgs, cx);
                p.list_state.scroll_to(ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
            });
            let _ = window.draw(cx);
            assert_eq!(panel.read(cx).list_state.logical_scroll_top().item_ix, 0);

            panel.update(cx, |p, cx| {
                p.reply(MessageContent::plain("fresh bottom reply"), cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);

            let top_after = panel.read(cx).list_state.logical_scroll_top().item_ix;
            assert!(
                top_after > 0,
                "sending a reply in a tall thread scrolled to top must scroll to reveal the last item (top={top_after})"
            );
            let last_ix = panel.read(cx).list_items.len() - 1;
            assert!(
                panel.read(cx).list_state.bounds_for_item(last_ix).is_some(),
                "newly sent last reply (ix={last_ix}) must be painted inside the visible viewport"
            );
        });
    }

    #[gpui::test]
    fn sync_list_remeasures_deleted_ghost_when_show_deleted_toggles_with_same_identities(
        cx: &mut TestAppContext,
    ) {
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

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(440.), px(420.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let root_ts = Ts::from("1700080000.000100");
        let mut deleted_root = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "line 1 of deleted root\nline 2 of deleted root\nline 3 of deleted root\nline 4 of deleted root\nline 5 of deleted root".into(),
            reply_count: Some(1),
            ..Default::default()
        };
        deleted_root.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        let normal_reply = Message {
            ts: Ts::from("1700080001.000100"),
            thread_ts: Some(root_ts.clone()),
            user: Some(me),
            text: "still visible reply".into(),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            crate::preferences::set_display_prefs(
                &crate::preferences::Settings {
                    show_deleted_messages: false,
                    ..Default::default()
                },
                cx,
            );
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(deleted_root.clone()), cx);
                p.set_thread(
                    ch.clone(),
                    root_ts.clone(),
                    vec![deleted_root, normal_reply],
                    cx,
                );
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);

            let items_before = panel.read(cx).list_items.clone();
            let collapsed_h = panel
                .read(cx)
                .list_state
                .bounds_for_item(0)
                .expect("deleted root bounds when collapsed")
                .size
                .height;

            // Toggle `show_deleted_messages` ON: item identities stay identical (Root + Divider + Reply),
            // but `sync_list` must remeasure item 0 so its expanded multi-line height takes effect.
            crate::preferences::set_display_prefs(
                &crate::preferences::Settings {
                    show_deleted_messages: true,
                    ..Default::default()
                },
                cx,
            );
            let _ = window.draw(cx);
            let _ = window.draw(cx);

            let items_after = panel.read(cx).list_items.clone();
            assert_eq!(
                items_before, items_after,
                "list item identities must stay identical when only the deleted root expands"
            );
            assert!(panel.read(cx).list_show_deleted);
            let expanded_h = panel
                .read(cx)
                .list_state
                .bounds_for_item(0)
                .expect("deleted root bounds when expanded")
                .size
                .height;
            assert!(
                expanded_h > collapsed_h,
                "sync_list must refresh measured height on prefs toggle with same identities (collapsed={collapsed_h:?}, expanded={expanded_h:?})"
            );
        });
    }

    #[gpui::test]
    fn thread_panel_prepares_blockkit_inputs_and_wires_callbacks(cx: &mut TestAppContext) {
        use gpui::Modifiers;
        use serde_json::json;
        use slackless_core::types::Block;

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

        let suggestions_seen: Rc<RefCell<Vec<(ChannelId, Ts, String)>>> =
            Rc::new(RefCell::new(Vec::new()));
        let wf_seen: Rc<RefCell<Vec<crate::blockkit::WorkflowDetailsRequest>>> =
            Rc::new(RefCell::new(Vec::new()));
        let sugg_cb = suggestions_seen.clone();
        let wf_cb = wf_seen.clone();

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(520.), px(640.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            panel.update(cx, |p, _| {
                p.set_block_suggestions_handler(Rc::new(move |ev, _| {
                    sugg_cb
                        .borrow_mut()
                        .push((ev.channel, ev.message_ts, ev.request.action_id));
                }));
                p.set_workflow_details_handler(Rc::new(move |req, _, _| {
                    wf_cb.borrow_mut().push(req);
                }));
            });
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let root_ts = Ts::from("1700090000.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "interactive thread root".into(),
            blocks: vec![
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
                                "id": "Ft09THREAD",
                                "url": "https://slack.com/shortcuts/Ft09THREAD/xyz"
                            }
                        }]
                    }),
                },
            ],
            ..Default::default()
        };

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root.clone()), cx);
                p.set_thread(ch.clone(), root_ts.clone(), vec![root], cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let ext_btn = vcx
            .debug_bounds("bk-ext-load-1700090000.000100/b_ext/a_ext")
            .expect("external_select search button must render in ThreadPanel")
            .center();
        vcx.simulate_click(ext_btn, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            suggestions_seen.borrow().len(),
            1,
            "clicking external_select search in ThreadPanel must invoke on_block_suggestions"
        );
        assert_eq!(suggestions_seen.borrow()[0].0, ch);
        assert_eq!(suggestions_seen.borrow()[0].1, root_ts);
        assert_eq!(suggestions_seen.borrow()[0].2, "a_ext");

        let wf_btn = vcx
            .debug_bounds("bk-wf-info-1700090000.000100-19")
            .expect("workflow details button must render in ThreadPanel")
            .center();
        vcx.simulate_click(wf_btn, Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            wf_seen.borrow().len(),
            1,
            "clicking workflow details in ThreadPanel must invoke on_workflow_details"
        );
        assert_eq!(
            wf_seen.borrow()[0].trigger_id.as_deref(),
            Some("Ft09THREAD")
        );
        assert_eq!(
            wf_seen.borrow()[0].url.as_deref(),
            Some("https://slack.com/shortcuts/Ft09THREAD/xyz")
        );
    }

    #[gpui::test]
    fn set_thread_deduplicates_normalized_optimistic_reply_with_clock_skew(
        cx: &mut TestAppContext,
    ) {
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

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(440.), px(420.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let root_ts = Ts::from("1700095000.000100");
        let root = Message {
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "clock skew root".into(),
            ..Default::default()
        };

        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                // Open thread (p.loading == true) and send optimistic reply before initial load completes.
                p.open(ch.clone(), root_ts.clone(), Some(root.clone()), cx);
                assert!(p.loading, "thread must be loading before first set_thread");

                p.reply(MessageContent::plain("Check https://example.com & more"), cx);
                assert_eq!(p.pending_optimistic.len(), 1);
                let opt_ts = p.pending_optimistic[0].2.clone();
                let opt_secs = opt_ts.secs().expect("optimistic ts must parse as seconds");

                // An older reply (120s earlier) with identical normalized text must NOT match.
                let old_reply = Message {
                    ts: Ts::from(format!("{}.000100", opt_secs - 120)),
                    thread_ts: Some(root_ts.clone()),
                    user: Some(me.clone()),
                    text: "Check <https://example.com> &amp; more".into(),
                    ..Default::default()
                };
                // Slack's normalized echo arrives with a timestamp 2 seconds earlier than our local clock.
                let echoed_ts = Ts::from(format!("{}.000100", opt_secs - 2));
                let echoed = Message {
                    ts: echoed_ts.clone(),
                    thread_ts: Some(root_ts.clone()),
                    user: Some(me.clone()),
                    text: "Check <https://example.com> &amp; more".into(),
                    ..Default::default()
                };

                p.set_thread(
                    ch.clone(),
                    root_ts.clone(),
                    vec![root, old_reply.clone(), echoed],
                    cx,
                );
                assert!(
                    p.pending_optimistic.is_empty(),
                    "normalized echo within clock-skew slack must reconcile optimistic reply"
                );
                assert!(
                    !p.replies.iter().any(|m| m.ts == opt_ts),
                    "synthetic optimistic ts must be replaced by Slack's normalized echo"
                );
                assert_eq!(
                    p.replies.len(),
                    2,
                    "must keep older reply + single echoed reply without duplicating optimistic copy"
                );
                assert!(p.replies.iter().any(|m| m.ts == old_reply.ts));
                assert!(p.replies.iter().any(|m| m.ts == echoed_ts));
            });
        });
    }

    #[gpui::test]
    fn restore_reply_draft_preserves_pending_optimistic_and_saves_when_switched_or_closed(
        cx: &mut TestAppContext,
    ) {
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

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let win = cx.open_window(gpui::size(px(440.), px(420.)), move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let root_a_ts = Ts::from("1700096000.000100");
        let root_a = Message {
            ts: root_a_ts.clone(),
            user: Some(me.clone()),
            text: "thread A root".into(),
            ..Default::default()
        };
        let root_b_ts = Ts::from("1700096100.000100");
        let root_b = Message {
            ts: root_b_ts.clone(),
            user: Some(me),
            text: "thread B root".into(),
            ..Default::default()
        };

        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                // (a) Normal reply leaves an entry in `pending_optimistic`; canceling a scheduled
                //     reply restores the draft into the composer WITHOUT deleting that prior reply.
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                p.set_thread(ch.clone(), root_a_ts.clone(), vec![root_a.clone()], cx);
                p.reply(MessageContent::plain("already sent reply"), cx);
                assert_eq!(p.replies.len(), 1);
                assert_eq!(p.pending_optimistic.len(), 1);
                let sent_ts = p.replies[0].ts.clone();

                p.restore_reply_draft(&ch, &root_a_ts, "scheduled reply draft", cx);
                assert_eq!(
                    p.composer.read(cx).text(),
                    "scheduled reply draft",
                    "restore_reply_draft must load the canceled schedule into the active thread composer"
                );
                assert_eq!(
                    p.replies.len(),
                    1,
                    "restore_reply_draft must NOT delete an earlier normal reply"
                );
                assert_eq!(p.replies[0].ts, sent_ts);
                assert_eq!(
                    p.pending_optimistic.len(),
                    1,
                    "restore_reply_draft must NOT pop pending_optimistic"
                );

                // (b) Switching away to thread B before canceling preserves the draft in `drafts`
                //     without clobbering thread B's composer, and reopening thread A restores it.
                p.composer.update(cx, |c, cx| c.load_draft("", cx));
                p.open(ch.clone(), root_b_ts.clone(), Some(root_b.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "");

                p.restore_reply_draft(&ch, &root_a_ts, "preserved across switch", cx);
                assert_eq!(
                    p.composer.read(cx).text(),
                    "",
                    "restoring draft for thread A must not overwrite thread B's composer"
                );
                assert_eq!(
                    p.drafts
                        .get(&(ch.clone(), root_a_ts.clone()))
                        .map(String::as_str),
                    Some("preserved across switch"),
                    "draft must be stored in panel.drafts when thread A is not open"
                );

                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                assert_eq!(
                    p.composer.read(cx).text(),
                    "preserved across switch",
                    "reopening thread A must restore its saved draft"
                );

                // (c) When no thread is open (e.g. closed/cleared), draft is still preserved in
                //     `drafts` and restored when the thread reopens.
                p.thread = None;
                p.composer.update(cx, |c, cx| c.load_draft("", cx));
                p.restore_reply_draft(&ch, &root_b_ts, "preserved while closed", cx);
                assert_eq!(
                    p.drafts
                        .get(&(ch.clone(), root_b_ts.clone()))
                        .map(String::as_str),
                    Some("preserved while closed")
                );
                p.open(ch.clone(), root_b_ts.clone(), Some(root_b), cx);
                assert_eq!(p.composer.read(cx).text(), "preserved while closed");
            });
        });
    }

    #[gpui::test]
    fn merge_cloud_draft_populates_empty_thread_without_clobbering_local_draft(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let ch = fx.channels[0].id.clone();
        let me = fx.self_user.clone();
        let root_a_ts = Ts::from("1700099000.000100");
        let root_b_ts = Ts::from("1700099001.000100");
        let root_c_ts = Ts::from("1700099002.000100");
        let root_a = Message {
            ts: root_a_ts.clone(),
            user: Some(me.clone()),
            text: "thread A".into(),
            ..Default::default()
        };
        let root_b = Message {
            ts: root_b_ts.clone(),
            user: Some(me.clone()),
            text: "thread B".into(),
            ..Default::default()
        };
        let root_c = Message {
            ts: root_c_ts.clone(),
            user: Some(me),
            text: "thread C".into(),
            ..Default::default()
        };

        let synced: Rc<RefCell<Vec<(ChannelId, Ts, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_cb = synced.clone();
        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let panel_in = panel_slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx, window, cx);
            cx.subscribe(&panel, move |_, _, ev: &ThreadPanelEvent, _| {
                if let ThreadPanelEvent::SyncDraft {
                    channel,
                    thread_ts,
                    text,
                } = ev
                {
                    synced_cb
                        .borrow_mut()
                        .push((channel.clone(), thread_ts.clone(), text.clone()));
                }
            })
            .detach();
            *panel_in.borrow_mut() = Some(panel.clone());
            gpui_kit::base::Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("ThreadPanel");

        cx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                // 1. Cloud draft for closed thread A populates drafts and loads on open.
                assert!(p.merge_cloud_draft(
                    ch.clone(),
                    root_a_ts.clone(),
                    "from phone".into(),
                    cx,
                ));
                assert_eq!(
                    p.drafts
                        .get(&(ch.clone(), root_a_ts.clone()))
                        .map(String::as_str),
                    Some("from phone")
                );
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "from phone");

                // 2. Switching away from untouched cloud draft A to thread B must NOT emit SyncDraft.
                p.open(ch.clone(), root_b_ts.clone(), Some(root_b), cx);
                assert_eq!(p.composer.read(cx).text(), "");

                // 3. Cloud draft for currently open thread B with empty composer loads immediately.
                assert!(p.merge_cloud_draft(
                    ch.clone(),
                    root_b_ts.clone(),
                    "cloud draft for open thread".into(),
                    cx,
                ));
                assert_eq!(p.composer.read(cx).text(), "cloud draft for open thread");

                // 4. Seed a non-empty local draft for closed thread C, then verify merge_cloud_draft
                //    does NOT clobber it while still recording the remote draft in synced_drafts.
                p.drafts
                    .insert((ch.clone(), root_c_ts.clone()), "local wip".into());
                assert!(!p.merge_cloud_draft(
                    ch.clone(),
                    root_c_ts.clone(),
                    "remote draft".into(),
                    cx,
                ));
                assert_eq!(
                    p.drafts
                        .get(&(ch.clone(), root_c_ts.clone()))
                        .map(String::as_str),
                    Some("local wip")
                );
            });
        });
        cx.run_until_parked();
        assert!(
            synced.borrow().is_empty(),
            "untouched merged cloud drafts must not echo SyncDraft back to Slack: {:?}",
            synced.borrow()
        );

        // 5. Editing open thread B and switching away emits SyncDraft with the edited text.
        cx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.composer
                    .update(cx, |c, cx| c.load_draft("edited on desktop", cx));
                p.open(ch.clone(), root_c_ts.clone(), Some(root_c), cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            synced.borrow().as_slice(),
            &[(
                ch.clone(),
                root_b_ts.clone(),
                "edited on desktop".to_owned()
            )]
        );
        synced.borrow_mut().clear();

        // 6. Clearing local text on thread C after closed-thread local-vs-cloud conflict emits
        //    SyncDraft { text: "" } so Slack deletes the remote cloud draft.
        cx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                assert_eq!(p.composer.read(cx).text(), "local wip");
                p.composer.update(cx, |c, cx| c.load_draft("", cx));
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a), cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            synced.borrow().as_slice(),
            &[(ch.clone(), root_c_ts, String::new())],
            "clearing local draft after closed-thread conflict must emit empty SyncDraft"
        );
        synced.borrow_mut().clear();

        // 7. Cloud draft for currently open thread A must NOT clobber non-empty text, and
        //    subsequently clearing local text emits SyncDraft { text: "" }.
        cx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                assert_eq!(p.composer.read(cx).text(), "from phone");
                assert!(!p.merge_cloud_draft(
                    ch.clone(),
                    root_a_ts.clone(),
                    "stale remote overwrite".into(),
                    cx,
                ));
                assert_eq!(p.composer.read(cx).text(), "from phone");
                p.composer.update(cx, |c, cx| c.load_draft("", cx));
                p.open(ch.clone(), root_b_ts.clone(), None, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            synced.borrow().as_slice(),
            &[(ch.clone(), root_a_ts.clone(), String::new())],
            "clearing local draft after open-thread conflict must emit empty SyncDraft"
        );
        synced.borrow_mut().clear();

        // 8. A stale deferred sync scheduled on switch must NOT overtake a newer synchronous save_draft.
        cx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.composer.update(cx, |c, cx| c.load_draft("v1", cx));
                p.open(ch.clone(), root_a_ts.clone(), None, cx);
                p.open(ch.clone(), root_b_ts.clone(), None, cx);
                p.composer.update(cx, |c, cx| c.load_draft("v2", cx));
                assert_eq!(
                    p.save_draft(cx),
                    Some((ch.clone(), root_b_ts.clone(), "v2".to_owned()))
                );
            });
        });
        cx.run_until_parked();
        assert!(
            synced.borrow().is_empty(),
            "stale deferred SyncDraft('v1') must be suppressed after newer synchronous save_draft('v2'): {:?}",
            synced.borrow()
        );
    }

    /// Regression (Wave 23-2): `rollback_pending_reply` preserves the canceled reply draft in
    /// `self.drafts` and emits a deferred `SyncDraft` even when the user switched to another
    /// thread or closed the panel while the guard dialog was open; reopening restores it.
    #[gpui::test]
    fn rollback_pending_reply_preserves_draft_after_switching_or_closing(cx: &mut TestAppContext) {
        use gpui_kit::base::Root;
        use gpui_kit::gpui::BorrowAppContext as _;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.update_default_global::<crate::preferences::DisplayPrefs, _>(|_, _| {});
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let ch = ChannelId::from("C0ROLLBACK");
        let root_a_ts = Ts::from("1700010000.000100");
        let root_b_ts = Ts::from("1700010001.000100");
        let me = fixtures.self_user.clone();
        let root_a = Message {
            channel: Some(ch.clone()),
            ts: root_a_ts.clone(),
            user: Some(me.clone()),
            text: "root A".into(),
            ..Default::default()
        };
        let root_b = Message {
            channel: Some(ch.clone()),
            ts: root_b_ts.clone(),
            user: Some(me.clone()),
            text: "root B".into(),
            ..Default::default()
        };

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let slot_in = panel_slot.clone();
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("mounted ThreadPanel");

        let synced: Rc<RefCell<Vec<(ChannelId, Ts, String)>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_in = synced.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event, _| {
                if let ThreadPanelEvent::SyncDraft {
                    channel,
                    thread_ts,
                    text,
                } = event
                {
                    synced_in
                        .borrow_mut()
                        .push((channel.clone(), thread_ts.clone(), text.clone()));
                }
            })
        });

        // 1. Send reply on thread A, switch to thread B before canceling guard -> rollback must
        //    remove cached optimistic reply, save draft in `drafts`, and emit deferred `SyncDraft`.
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                p.set_thread(ch.clone(), root_a_ts.clone(), vec![root_a.clone()], cx);
                p.reply(MessageContent::plain("ghp_switched_secret"), cx);
                p.open(ch.clone(), root_b_ts.clone(), Some(root_b.clone()), cx);
                p.set_thread(ch.clone(), root_b_ts.clone(), vec![root_b.clone()], cx);
            });
        });
        vcx.run_until_parked();
        synced.borrow_mut().clear();

        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.rollback_pending_reply(&ch, &root_a_ts, "ghp_switched_secret", cx);
                assert_eq!(
                    p.drafts
                        .get(&(ch.clone(), root_a_ts.clone()))
                        .map(String::as_str),
                    Some("ghp_switched_secret"),
                    "rollback_pending_reply must preserve draft in self.drafts after switching threads"
                );
                assert_eq!(
                    p.composer.read(cx).text(),
                    "",
                    "rolling back thread A must not overwrite thread B's active composer"
                );
                // Reopening thread A restores the draft and has no phantom optimistic reply.
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "ghp_switched_secret");
                assert!(
                    p.replies.is_empty(),
                    "cached optimistic reply must have been removed on rollback"
                );
            });
        });
        vcx.run_until_parked();
        assert!(
            synced.borrow().iter().any(|(c, ts, text)| {
                c == &ch && ts == &root_a_ts && text == "ghp_switched_secret"
            }),
            "rollback_pending_reply after thread switch must emit deferred SyncDraft: {:?}",
            synced.borrow()
        );
        synced.borrow_mut().clear();

        // 2. Close the thread panel (`thread = None`) before rolling back -> draft still saved and
        //    synced, and restored when reopening.
        vcx.update(|_, cx| {
            panel.update(cx, |p, cx| {
                p.reply(MessageContent::plain("ghp_closed_secret"), cx);
                p.thread = None;
                p.composer.update(cx, |c, cx| c.load_draft("", cx));
                p.rollback_pending_reply(&ch, &root_a_ts, "ghp_closed_secret", cx);
                assert_eq!(
                    p.drafts
                        .get(&(ch.clone(), root_a_ts.clone()))
                        .map(String::as_str),
                    Some("ghp_closed_secret"),
                    "rollback_pending_reply must preserve draft when thread panel is closed"
                );
                p.open(ch.clone(), root_a_ts.clone(), Some(root_a.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "ghp_closed_secret");
            });
        });
        vcx.run_until_parked();
        assert!(
            synced.borrow().iter().any(|(c, ts, text)| {
                c == &ch && ts == &root_a_ts && text == "ghp_closed_secret"
            }),
            "rollback_pending_reply while closed must emit deferred SyncDraft: {:?}",
            synced.borrow()
        );
    }

    /// Regression (Wave 23-2): `ReplyWithFiles` forwards `also_send` (`broadcast: true`), resets
    /// the checkbox after submit, and `SendToChannel` preserves rich-text `blocks` and
    /// `attachments` instead of discarding them.
    #[gpui::test]
    fn reply_with_files_broadcast_and_send_to_channel_preserves_rich_content(
        cx: &mut TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use gpui_kit::gpui::{BorrowAppContext as _, Modifiers};
        use slackless_core::types::{Attachment, Block};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.update_default_global::<crate::preferences::DisplayPrefs, _>(|_, _| {});
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let ch = fixtures.channels[0].id.clone();
        let root_ts = Ts::from("1700020000.000100");
        let reply_ts = Ts::from("1700020000.000200");
        let me = fixtures.self_user.clone();
        let rich_content = crate::composer::content_of("<u>underlined</u> *bold*", &fixtures);
        let gif_attachment = Attachment {
            fallback: Some("party.gif".into()),
            image_url: Some("https://example.com/party.gif".into()),
            ..Default::default()
        };
        let root = Message {
            channel: Some(ch.clone()),
            ts: root_ts.clone(),
            user: Some(me.clone()),
            text: "root".into(),
            ..Default::default()
        };
        let rich_reply = Message {
            channel: Some(ch.clone()),
            ts: reply_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(me),
            text: rich_content.text.clone(),
            blocks: rich_content.blocks.clone(),
            attachments: vec![gif_attachment.clone()],
            ..Default::default()
        };

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let slot_in = panel_slot.clone();
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("mounted ThreadPanel");

        let broadcasts: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let sent_to_ch: Rc<RefCell<Vec<MessageContent>>> = Rc::new(RefCell::new(Vec::new()));
        let bc_in = broadcasts.clone();
        let stc_in = sent_to_ch.clone();
        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&panel, move |_, event, _| match event {
                ThreadPanelEvent::ReplyWithFiles { broadcast, .. } => {
                    bc_in.borrow_mut().push(*broadcast);
                }
                ThreadPanelEvent::SendToChannel { content, .. } => {
                    stc_in.borrow_mut().push(content.clone());
                }
                _ => {}
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), root_ts.clone(), Some(root.clone()), cx);
                p.set_thread(
                    ch.clone(),
                    root_ts.clone(),
                    vec![root.clone(), rich_reply.clone()],
                    cx,
                );
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        // 1. Tick "Also send to" checkbox, then submit files -> emits broadcast=true and resets box.
        let also_pt = vcx
            .debug_bounds("also-send")
            .expect("also-send checkbox rendered in ThreadPanel")
            .center();
        vcx.simulate_click(also_pt, Modifiers::default());
        vcx.run_until_parked();

        let att = PendingAttachment {
            id: 77,
            filename: "report.pdf".into(),
            bytes: b"pdf".to_vec(),
            preview: None,
        };
        vcx.update(|_, cx| {
            let composer = panel.read(cx).composer.clone();
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("file caption")),
                    files: vec![att.clone()],
                });
            });
            // Checkbox must be unticked now; a second upload submits with broadcast=false.
            composer.update(cx, |_, cx| {
                cx.emit(ComposerEvent::SubmitWithFiles {
                    content: Some(MessageContent::plain("second file")),
                    files: vec![att.clone()],
                });
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            broadcasts.borrow().as_slice(),
            &[true, false],
            "first ReplyWithFiles must forward broadcast=true and reset checkbox for the next"
        );

        // 2. SendToChannel preserves reply.blocks (including underline) and reply.attachments.
        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.run_action(&reply_ts, MessageAction::SendToChannel, window, cx);
            });
        });
        vcx.run_until_parked();
        let emitted = sent_to_ch.borrow();
        assert_eq!(emitted.len(), 1);
        assert_eq!(
            emitted[0].blocks, rich_content.blocks,
            "SendToChannel must preserve original rich_text blocks (including underline)"
        );
        assert!(
            matches!(emitted[0].blocks.first(), Some(Block::RichText(_))),
            "SendToChannel blocks must retain RichText"
        );
        assert_eq!(
            emitted[0].attachments,
            vec![gif_attachment],
            "SendToChannel must preserve original reply attachments"
        );
    }

    /// Regression (Wave 23R-3): switching threads persists staged attachments per thread
    /// (including after `restore_reply_attachments`) and drops them once cleared.
    #[gpui::test]
    fn switching_threads_persists_staged_attachments(cx: &mut TestAppContext) {
        use gpui_kit::base::Root;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let ch = fixtures.channels[0].id.clone();
        let me = fixtures.self_user.clone();
        let ts_a = Ts::from("1700030000.000100");
        let ts_b = Ts::from("1700030000.000200");
        let root_a = Message {
            channel: Some(ch.clone()),
            ts: ts_a.clone(),
            user: Some(me.clone()),
            text: "thread A".into(),
            ..Default::default()
        };
        let root_b = Message {
            channel: Some(ch.clone()),
            ts: ts_b.clone(),
            user: Some(me),
            text: "thread B".into(),
            ..Default::default()
        };

        let panel_slot: Rc<RefCell<Option<Entity<ThreadPanel>>>> = Rc::new(RefCell::new(None));
        let slot_in = panel_slot.clone();
        let fx_in = fixtures.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let panel = ThreadPanel::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = panel_slot.borrow_mut().take().expect("mounted ThreadPanel");

        let att = PendingAttachment {
            id: 42,
            filename: "diagram.png".into(),
            bytes: b"png".to_vec(),
            preview: None,
        };

        vcx.update(|window, cx| {
            panel.update(cx, |p, cx| {
                p.open(ch.clone(), ts_a.clone(), Some(root_a.clone()), cx);
                p.composer.update(cx, |c, cx| c.load_draft("draft A", cx));
                p.restore_reply_attachments(&ch, &ts_a, vec![att.clone()], cx);
                assert_eq!(p.composer.read(cx).attachments().len(), 1);

                // Switch to thread B -> B starts clean, A's staged file is saved.
                p.open(ch.clone(), ts_b.clone(), Some(root_b.clone()), cx);
                assert!(p.composer.read(cx).attachments().is_empty());
                assert_eq!(p.composer.read(cx).text(), "");

                // Switch back to thread A -> staged file and draft text both return.
                p.open(ch.clone(), ts_a.clone(), Some(root_a.clone()), cx);
                assert_eq!(p.composer.read(cx).text(), "draft A");
                let restored = p.composer.read(cx).attachments();
                assert_eq!(
                    restored.len(),
                    1,
                    "returning to thread A must restore its staged file attachment"
                );
                assert_eq!(restored[0].filename, "diagram.png");

                // Clearing the composer removes A's staged attachment across further switches.
                p.clear_composer(window, cx);
                p.open(ch.clone(), ts_b.clone(), Some(root_b), cx);
                p.open(ch.clone(), ts_a.clone(), Some(root_a), cx);
                assert!(
                    p.composer.read(cx).attachments().is_empty(),
                    "cleared staged attachments must stay empty after switching back"
                );
            });
        });
    }
}
