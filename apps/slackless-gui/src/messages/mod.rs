//! Message column: a bottom-anchored virtualized transcript (gpui-kit-guide section 4) with
//! date dividers, a new-messages divider, author grouping, reaction chips, and rich text
//! rendered to styled `TextRun`s with clickable link ranges and inline @mention chips (section 10).
//! App-authored Block Kit blocks and legacy attachments render through [`crate::blockkit`];
//! mrkdwn (fallback text, Block Kit text objects) through [`mrkdwn`].
//!
//! Message text participates in the window text selection (gpui-base: the root mounts the
//! selection layer): each paragraph is one [`SelectableParagraph`], registered in
//! `ts`-derived document order so drags span paragraphs and messages and Cmd+C copies the
//! selection as plain text. Links route through [`LinkTarget`] — @mentions open profiles,
//! #channels open the channel, permalinks open in-app — see the column's link handler.
//!
//! Hovering a row reveals the shared action bar and the right-click menu from
//! [`crate::actions`]: quick reactions, add reaction (emoji picker via the root), reply in
//! thread, forward, save for later, copy link, mark unread, and in-place edit / delete of the
//! signed-in user's messages, all applied to this view's fixture store.
//!
//! Design tokens: colors and fonts come from the active gpui-kit theme via `cx.theme()`; the
//! avatar identity chips resolve through [`crate::theme::avatar_color`], Slack's fixed
//! per-user hue table (theme-owned, not view-local). Spacing rides the 4px utility scale
//! (`gap_1`, `px_2`, `py_2`, ...); the row rhythm is each row's 2px bottom gap plus dividers'
//! own padding. Typography: body at `text_sm`, meta text (timestamps, labels, counts) at
//! `text_xs`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, DispatchPhase, Div, Element, ElementId,
    Entity, EventEmitter, FontWeight, GlobalElementId, InspectorElementId, InteractiveElement as _,
    IntoElement, LayoutId, ParentElement as _, Pixels, Point, Render, ScrollEvent, SharedString,
    Stateful, StatefulInteractiveElement as _, StyleRefinement, Styled as _, Subscription,
    WeakEntity, Window, div, px, size,
};
use slackless_core::api::MessageContent;
use slackless_core::types::{ChannelId, Message, MessageSubtype, Ts, UserId};

use crate::actions::{self, ActionHandler, ActionSet, MessageAction, MessageChange};
use crate::blockkit::{self, BlockKitState, KitCx};
use crate::composer::{Composer, ComposerEvent};
use crate::emoji::EmojiChoice;
use crate::fixtures::Fixtures;
use crate::hover_card::{self, Trigger};
use crate::image_viewer::{self, ImageClick, ImageOrigin};
use crate::later::SaveRequest;

mod code_block;
mod render;
mod rows;
mod selectable;
mod shell;
mod time;
pub(crate) use render::{BodyCache, is_deleted_ghost};
use render::{CivilTime, card_stamp, date_label, day_index, message_body, message_body_cached};
pub(crate) use render::{
    Preview, activity_stamp, clock, day_label, file_day, format_clock_with, hex_color, iso_date,
    list_stamp, local_offset_now, memoized_preview, mrkdwn, mrkdwn_with_verbatim, now_secs,
    plain_text, render_block, render_preview, selectable_code, selectable_text, short_date,
};
use rows::transcript_row;
#[cfg(test)]
pub(crate) use rows::{AuthorBadge, app_badge_label, classify_author_badge};
pub use rows::{
    BlockKitHooks, MessageBlockSuggestions, MessageSuggestHandler, message_row,
    message_row_in_thread, message_row_in_thread_cached, message_row_in_thread_with_kit,
    message_row_linked_cached_with_kit, message_row_linked_with_kit,
};
pub(crate) use rows::{
    author_name_with, editing_avatar, message_suggest_handler, reply_bar, same_group,
};
pub(crate) use selectable::{SelectionPaneId, with_selection_pane};
pub use shell::Jump;
pub(crate) use shell::{
    DeletedRow, date_divider, deleted_hide, deleted_row, detached_jump_recent_bar,
    loading_history_row, new_messages_divider,
};
pub use time::set_timezone_override;
pub(crate) use time::{
    day_and_time_with, default_custom_datetime, local_utc_offset, parse_local_schedule,
    timezone_generation,
};
#[cfg(test)]
mod tests;

/// Avatar chip size in px (Clean density).
const AVATAR_SIZE: f32 = 36.;
/// Avatar chip size in px (Compact density).
const COMPACT_AVATAR_SIZE: f32 = 28.;

pub(super) fn message_avatar_size(compact: bool) -> f32 {
    if compact {
        COMPACT_AVATAR_SIZE
    } else {
        AVATAR_SIZE
    }
}
/// How far Slack sets a message's avatar below the top of its header line (px): the avatar's
/// top sits a few px above the name's capitals, 8px into the row (measured, channel and
/// thread alike).
const AVATAR_TOP: f32 = 5.;
/// Horizontal gutter around the transcript (px); overrides the scroller's 12px default.
const GUTTER: f32 = 16.;
/// Space under each transcript row that shows something (px; none in compact density);
/// dividers add their own padding.
const ROW_GAP: f32 = 2.;
/// Seconds after which consecutive messages by one author render as separate cards.
const GROUP_WINDOW_SECS: i64 = 300;
/// Inline custom-emoji image size in a text line (px).
pub(super) const INLINE_EMOJI: f32 = 18.;
/// The room an app chip's text leaves for its icon: five no-break spaces, about the icon and
/// Slack's gap after it at body size (an em space measured narrower in Lato).
pub(super) const APP_ICON_SLOT: &str = "\u{a0}\u{a0}\u{a0}\u{a0}\u{a0}";
/// An app chip's icon size (px).
pub(super) const APP_ICON: f32 = 13.;
/// Rows from the top within which scrolling asks for the next older page: close enough that
/// the page lands before the reader reaches the edge.
const NEAR_TOP_ROWS: usize = 2;
/// Rows from the bottom of a detached far-back window within which scrolling asks for the next
/// newer page until the detached window meets the loaded live tail.
const NEAR_BOTTOM_ROWS: usize = 20;
/// Maximum number of messages retained in a detached far-back window before trimming from the far
/// end to keep memory bounded while scrolling across long spans.
pub(crate) const DETACHED_WINDOW_CAP: usize = 600;
/// Initial backoff (seconds) after a failed older/newer page fetch in a detached window.
const DETACHED_ERROR_BACKOFF_BASE_SECS: u64 = 5;
/// Maximum backoff (seconds) after repeated failed older/newer page fetches in a detached window.
const DETACHED_ERROR_BACKOFF_MAX_SECS: u64 = 30;

/// Where a detached far-back transcript pages newer/older messages from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachedSource {
    /// Local SQLite holds every message between the detached window and the live tail.
    Local,
    /// The detached window came from a remote jump past unfetched pages; paging newer and older
    /// asks core (`oldest=` / `latest=`) rather than reading across a gap in SQLite.
    Remote,
}

/// How a pending jump finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JumpFinish {
    /// The target timestamp was reached: scroll to it and highlight if a message was targeted.
    Reached,
    /// History ended before the target (beginning of channel or plan limit): scroll to row 0
    /// without highlighting.
    Start,
    /// Loading failed: clear the pending jump and loading row without highlighting or snapping.
    Failed,
}

struct DetachedTail {
    /// Previously loaded live tail, oldest first; re-attached once newer paging meets it.
    tail: Vec<Rc<Message>>,
    source: DetachedSource,
    /// Monotonic generation identifying this detached window; stale page answers are dropped.
    generation: u64,
    /// Oldest contiguous ts known to be in SQLite (`None` for a purely `Local` window where
    /// everything is in SQLite, or for a `Remote` window that has not yet connected to SQLite).
    store_oldest: Option<Ts>,
    /// Number of non-hidden messages added to `tail` while viewing this detached window.
    tail_new_count: usize,
    /// True once paging older reached the start of channel history.
    hit_start: bool,
    /// Backoff deadline after a failed older-page request on `(anchor_ts, retry_after)`.
    older_retry_after: Option<(Ts, std::time::Instant)>,
    /// Backoff deadline after a failed newer-page request on `(anchor_ts, retry_after)`.
    newer_retry_after: Option<(Ts, std::time::Instant)>,
    older_error_count: u32,
    newer_error_count: u32,
    /// Toast-once guards per detached window so transient errors never storm notifications.
    toasted_older_error: bool,
    toasted_newer_error: bool,
}

pub(super) const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// ---------------------------------------------------------------------------
// Links in message text (Slack's in-app navigation): message bodies route every link
// through their column's [`LinkHandler`]; the root resolves profiles, channels, threads
// and Slack permalinks in the app and opens the rest in the browser.
// ---------------------------------------------------------------------------

/// Where a link inside message text leads.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    /// A URL: opened in the browser, or in-app when it is a Slack permalink.
    Url(SharedString),
    /// An @user mention: that user's profile.
    Profile(UserId),
    /// A #channel mention: the channel.
    Channel(ChannelId),
    /// A thread reference (the "replied to a thread" line of a broadcast).
    Thread { channel: ChannelId, thread_ts: Ts },
    /// A message's `(edited)` marker: opens its local edit-history diff viewer.
    EditHistory { channel: ChannelId, ts: Ts },
}

/// Routes one link activation out of a message body.
pub type LinkHandler = Rc<dyn Fn(LinkTarget, &mut Window, &mut App)>;

/// What a link does without a column handler to route it (previews, static cards):
/// URLs open in the browser, in-app targets do nothing.
pub(super) fn open_link_default(target: LinkTarget, cx: &mut App) {
    if let LinkTarget::Url(url) = target {
        cx.open_url(url.as_ref());
    }
}

/// Activate `target` through `handler`, or the default when there is none.
pub(crate) fn route_link(
    handler: Option<&LinkHandler>,
    target: LinkTarget,
    window: &mut Window,
    cx: &mut App,
) {
    match handler {
        Some(handler) => handler(target, window, cx),
        None => open_link_default(target, cx),
    }
}

/// Paragraph slots each text theme of one message gets inside the message's selection
/// document order (see [`message_order`]).
pub(crate) const THEME_ORDER_STRIDE: u64 = 4096;

/// Selection document order of one message: its `ts` in milliseconds, shifted up to leave
/// room for the paragraphs inside the message. The transcript reads top-down in
/// chronological order, so `ts` order is reading order; the shift keeps paragraphs of
/// adjacent messages from interleaving. See [`SelectableParagraph`].
use crate::threads_cards::ts_just_before;

pub(crate) fn message_order(ts: &Ts) -> u64 {
    /// `ts` (`secs.micros`) as milliseconds.
    fn millis(ts: &Ts) -> Option<u64> {
        let (secs, fraction) = ts.as_str().split_once('.')?;
        let millis: u64 = fraction.get(..3)?.parse().ok()?;
        secs.parse::<u64>()
            .ok()?
            .checked_mul(1000)?
            .checked_add(millis)
    }
    millis(ts).unwrap_or(0) << 20
}

pub enum MessageListEvent {
    OpenThread {
        channel: ChannelId,
        thread_ts: Ts,
    },
    /// An add-reaction control asked for the emoji picker at `position` (window coordinates);
    /// the root routes the pick back through [`MessageList::add_reaction`].
    PickReaction {
        channel: ChannelId,
        ts: Ts,
        position: Point<Pixels>,
    },
    /// The inline edit composer's emoji button asked for the picker; picks come back through
    /// [`MessageList::insert_edit_emoji`].
    PickEditEmoji(Point<Pixels>),
    /// Save for later / Remind me / unsave; the root keeps the Later list.
    Later(SaveRequest),
    /// The user reacted to, edited or deleted a message in `channel` (already shown here);
    /// the root posts the change to Slack.
    Changed {
        channel: ChannelId,
        change: MessageChange,
    },
    /// The transcript scrolled to (near) the top of `channel`; the root reads the next older
    /// page from the store (or core when detached remote), strictly older than `before` (the
    /// oldest message shown). Emitted at most once per oldest message until the window refreshes.
    NeedOlder {
        channel: ChannelId,
        before: Ts,
        /// `Some(gen)` when emitted from a detached window (must still match when the page lands).
        detached_gen: Option<u64>,
    },
    /// While viewing a detached far-back window, the transcript scrolled near its bottom; the
    /// root pages the next newer batch strictly after `after` until it meets the loaded live tail.
    NeedNewer {
        channel: ChannelId,
        after: Ts,
        source: DetachedSource,
        generation: u64,
    },
    /// A pending jump was superseded or cancelled (e.g. `Jump::Recent`); stop any in-flight
    /// remote history fetch for `channel`.
    CancelJump {
        channel: ChannelId,
    },
    /// A message's avatar or name was clicked: show that user's profile.
    OpenProfile(UserId),
    /// A link in message text was clicked: profile, channel, thread or URL (permalinks
    /// resolved in-app by the root).
    OpenLink(LinkTarget),
    /// A message image (a file upload, a Block Kit image, an attachment image) was
    /// clicked: the root opens the image viewer over `images`, at `index`.
    OpenImage {
        channel: ChannelId,
        images: Rc<Vec<image_viewer::ViewerImage>>,
        index: usize,
    },
    /// Forward this message (its permalink): the root opens New message with it drafted.
    Forward(String),
    /// Join the live huddle from an inline `huddle_thread` card (`F-COLLAB-003`).
    JoinHuddle(ChannelId),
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
    /// "Jump to…" needs history older than the loaded window: the root pages it in until it
    /// reaches `since` (unix seconds), then calls [`MessageList::finish_jump`] with `jump`.
    NeedHistorySince {
        channel: ChannelId,
        since: i64,
        jump: u64,
    },
    /// An `external_select` / `multi_external_select` element requested live options via
    /// `blocks.suggestions` (`F-COLLAB-786`).
    BlockSuggestions {
        channel: ChannelId,
        message_ts: Ts,
        bot: slackless_core::types::BotId,
        app_id: String,
        team: Option<slackless_core::types::TeamId>,
        is_ephemeral: bool,
        request: crate::blockkit::SuggestRequest,
    },
    /// A workflow button or mention requested the Workflow Details dialog (`workflows.triggers.info`).
    WorkflowDetails(crate::blockkit::WorkflowDetailsRequest),
    /// A third-party `call` block requested live status hydration (`calls.info`).
    RefreshCallInfo {
        call_id: String,
    },
}

/// Snapshot the `'static` virtual-list row renderer reads: the current conversation's history
/// plus its read cursor and the row-level UI state. [`MessageList`] writes it; the row
/// renderer reads it during paint.
struct MessageData {
    fixtures: Arc<Fixtures>,
    channel: ChannelId,
    /// Oldest first, hidden events filtered out. Each message is shared with the history cache
    /// in [`MessageList`], not copied.
    messages: Vec<Rc<Message>>,
    /// The conversation's read cursor; the first message past it gets the new-messages divider.
    last_read: Option<Ts>,
    /// Precomputed index of the first unread message from someone else (O(1) lookup per row).
    first_unread_ix: Option<usize>,
    /// Interactive Block Kit control state (selections, checks, input drafts).
    kit: Entity<BlockKitState>,
    /// Messages saved for later (fixture mode: in memory).
    saved: HashSet<Ts>,
    /// Per-message expand/collapse overrides for locally preserved deleted messages (XORed with
    /// `DisplayPrefs::show_deleted_messages`).
    toggled_deleted: HashSet<Ts>,
    /// The hovered message (Slack's one-key target while no field holds focus).
    active: Option<Ts>,
    /// Root of the thread open beside the list, tinted while it shows.
    open_thread: Option<Ts>,
    /// Message briefly highlighted after jumping to it (from search, Later, pins, or links).
    highlighted: Option<Ts>,
    /// Loading label while a jump or reveal is fetching messages; draws a loading row at the top.
    loading_jump: Option<&'static str>,
    /// The message being edited in place; its WYSIWYG draft is `edit_composer`.
    editing: Option<Ts>,
    edit_composer: Entity<Composer>,
    /// Body models of the messages rendered so far, keyed by message allocation (see
    /// [`BodyCache`]): a frame builds elements without parsing the message again.
    bodies: RefCell<BodyCache>,
}

impl MessageData {
    fn recompute_first_unread(&mut self) {
        self.first_unread_ix = self.last_read.as_ref().and_then(|read| {
            self.messages.iter().position(|m| {
                &m.ts > read
                    && m.user.as_ref() != Some(&self.fixtures.self_user)
                    && !is_deleted_ghost(m)
            })
        });
    }
}

/// Maximum number of recently visited or speculatively prefetched channels kept warm in
/// [`MessageList`] so switching to a recent or hovered channel renders on frame 0 without
/// blocking the UI thread on SQLite or flashing an empty transcript.
const HISTORY_CACHE_CHANNELS: usize = 16;

pub struct MessageList {
    fixtures: Arc<Fixtures>,
    channel: ChannelId,
    /// Per-conversation history, oldest first (fixture history or bounded recent-channel LRU).
    /// The open conversation's visible messages are the same allocations the row snapshot
    /// shows.
    messages: HashMap<ChannelId, Vec<Rc<Message>>>,
    /// Most-recently-used order for live cached channels (newest at the back).
    history_lru: Vec<ChannelId>,
    /// Projection of the current conversation that the row renderer reads.
    data: Entity<MessageData>,
    scroller: Entity<MessageScrollerState>,
    /// Oldest message a [`MessageListEvent::NeedOlder`] covered (in flight or landed); a
    /// window refresh forgets it so the top of the list re-asks.
    requested_older: Option<Ts>,
    /// Newest message a [`MessageListEvent::NeedNewer`] covered while detached.
    requested_newer: Option<Ts>,
    /// Per-channel saved live tail while showing a detached far-back window around a jump target.
    detached: HashMap<ChannelId, DetachedTail>,
    /// Monotonic counter assigning a unique generation to each detached window.
    next_detached_generation: u64,
    /// The latest jump or reveal: a history load for an earlier one finishes nothing.
    jump_id: u64,
    /// A "Jump to…" target (unix seconds) waiting for older history to land.
    pending_jump: Option<i64>,
    /// Target message to highlight once a pending jump finishes loading.
    pending_highlight: Option<Ts>,
    /// Whether the pending highlight stays outlined until explicitly cleared (Activity split).
    pending_highlight_persistent: bool,
    /// Whether the current conversation still owes its one-time initial scroll to the first
    /// unread message (`mark_read == 0`). Cleared once scrolled or as soon as the user scrolls,
    /// so background backfill pages (`Event::StoreChanged`) never yank the reader back.
    pending_initial_unread_jump: bool,
    /// Timer that clears the jump-to highlight after a short flash.
    highlight_clear: gpui_kit::gpui::Task<()>,
    /// Inclusive `(min_ix, max_ix)` row indices rendered in the current frame (reset at the start
    /// of each `Render::render` so a stale max never triggers `NeedNewer` after scrolling up, and
    /// used both for tall-viewport `NeedNewer` and to scope `refresh_detached_window` to visible
    /// rows).
    rendered_range: Rc<std::cell::Cell<Option<(usize, usize)>>>,
    /// Prevents queuing multiple deferred `request_older_near_top` checks within one frame.
    older_check_queued: Rc<std::cell::Cell<bool>>,
    /// Prevents queuing multiple deferred `request_newer_near_bottom` checks within one frame.
    newer_check_queued: Rc<std::cell::Cell<bool>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<MessageListEvent> for MessageList {}

impl MessageList {
    pub fn new(
        fixtures: Arc<Fixtures>,
        channel: ChannelId,
        window: &mut Window,
        cx: &mut gpui_kit::gpui::App,
    ) -> Entity<MessageList> {
        cx.new(|cx| {
            let messages: HashMap<ChannelId, Vec<Rc<Message>>> = fixtures
                .messages
                .iter()
                .map(|(channel, history)| {
                    (
                        channel.clone(),
                        history.iter().cloned().map(Rc::new).collect(),
                    )
                })
                .collect();
            let history = history_of(&messages, &channel);
            let count = history.len();
            let kit = cx.new(|_| BlockKitState::default());
            let edit_composer = Composer::new_edit(fixtures.clone(), window, cx);
            // Constructor enables FollowMode::Tail: the transcript starts at the bottom and
            // follows new content.
            let scroller = cx.new(|cx| MessageScrollerState::new(count, cx));
            // Control state and the edit composer live in their own entities: repaint the rows
            // that show them when either changes; the scroller is watched to page older
            // history in when the reader reaches the top.
            let mut subscriptions = vec![
                cx.observe(&kit, |_, _, cx| cx.notify()),
                cx.subscribe(
                    &edit_composer,
                    |list: &mut MessageList, _, event: &ComposerEvent, cx| match event {
                        ComposerEvent::Submit(content) => list.save_edit(content.clone(), cx),
                        ComposerEvent::Cancel => list.cancel_edit(cx),
                        ComposerEvent::OpenEmojiPicker(position) => {
                            cx.emit(MessageListEvent::PickEditEmoji(*position));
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
                cx.observe(&scroller, |list: &mut MessageList, scroller, cx| {
                    if !scroller.read(cx).is_following_tail() {
                        list.pending_initial_unread_jump = false;
                    }
                    list.request_older_near_top(&scroller, cx);
                    list.request_newer_near_bottom(&scroller, cx);
                }),
            ];
            let data = cx.new(|_| {
                let mut data = MessageData {
                    fixtures: fixtures.clone(),
                    channel: channel.clone(),
                    messages: history,
                    last_read: fixtures.last_read(&channel).cloned(),
                    first_unread_ix: None,
                    kit,
                    saved: HashSet::new(),
                    toggled_deleted: HashSet::new(),
                    active: None,
                    open_thread: None,
                    highlighted: None,
                    loading_jump: None,
                    editing: None,
                    edit_composer,
                    bodies: RefCell::default(),
                };
                data.recompute_first_unread();
                data
            });
            // The root caches the transcript: whatever changes the projection the rows read
            // repaints it.
            subscriptions.push(cx.observe(&data, |_, _, cx| cx.notify()));
            MessageList {
                fixtures,
                channel,
                messages,
                history_lru: Vec::new(),
                data,
                scroller,
                requested_older: None,
                requested_newer: None,
                detached: HashMap::new(),
                next_detached_generation: 0,
                jump_id: 0,
                pending_jump: None,
                pending_highlight: None,
                pending_highlight_persistent: false,
                pending_initial_unread_jump: false,
                highlight_clear: gpui_kit::gpui::Task::ready(()),
                rendered_range: Rc::new(std::cell::Cell::new(None)),
                older_check_queued: Rc::new(std::cell::Cell::new(false)),
                newer_check_queued: Rc::new(std::cell::Cell::new(false)),
                _subscriptions: subscriptions,
            }
        })
    }

    /// Live refresh: draw names, emoji and conversations from `fixtures`; the loaded history,
    /// scroll position and new-messages divider stay.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let edit_composer = self.data.read(cx).edit_composer.clone();
        edit_composer.update(cx, |composer, cx| {
            composer.set_fixtures(fixtures.clone(), cx)
        });
        self.data.update(cx, |data, cx| {
            data.fixtures = fixtures.clone();
            cx.notify();
        });
        self.fixtures = fixtures;
        cx.notify();
    }

    /// Store dynamically fetched `blocks.suggestions` options for an `external_select` control.
    pub fn set_block_suggestions(
        &mut self,
        key: String,
        options: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let kit = self.data.read(cx).kit.clone();
        kit.update(cx, |kit, cx| {
            kit.set_suggestions(key, options);
            cx.notify();
        });
        cx.notify();
    }

    /// Cache a hydrated `calls.info` response for live third-party `call` blocks (`F-COLLAB-087`).
    pub fn set_call_info(
        &mut self,
        call_id: String,
        info: slackless_core::api::CallInfo,
        cx: &mut Context<Self>,
    ) {
        let kit = self.data.read(cx).kit.clone();
        kit.update(cx, |kit, cx| {
            kit.set_call_info(call_id, info);
            cx.notify();
        });
        cx.notify();
    }

    /// Forward the Enter-to-send preference to the inline edit composer.
    pub fn set_enter_sends(&mut self, enter_sends: bool, cx: &mut Context<Self>) {
        let edit_composer = self.data.read(cx).edit_composer.clone();
        edit_composer.update(cx, |composer, cx| composer.set_enter_sends(enter_sends, cx));
    }

    /// Insert a picked emoji into the inline edit composer.
    pub fn insert_edit_emoji(
        &mut self,
        choice: &EmojiChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let edit_composer = self.data.read(cx).edit_composer.clone();
        edit_composer.update(cx, |composer, cx| composer.insert_emoji(choice, window, cx));
    }

    fn touch_cache(&mut self, channel: &ChannelId) {
        if self.fixtures.sample {
            return;
        }
        self.history_lru.retain(|c| c != channel);
        self.history_lru.push(channel.clone());
        while self.history_lru.len() > HISTORY_CACHE_CHANNELS {
            let oldest = self.history_lru.remove(0);
            if oldest != self.channel {
                self.messages.remove(&oldest);
            }
        }
    }

    /// Whether `channel` is already warm in the in-memory recent-channel LRU cache.
    pub fn has_cached(&self, channel: &ChannelId) -> bool {
        !self.fixtures.sample && self.messages.contains_key(channel)
    }

    /// Speculatively insert a background-prefetched `history` page for an inactive `channel`
    /// into the LRU cache without touching the currently visible transcript or repainting.
    pub fn warm_history(&mut self, channel: ChannelId, history: Vec<Message>) {
        if self.fixtures.sample
            || channel == self.channel
            || history.is_empty()
            || self.messages.contains_key(&channel)
        {
            return;
        }
        self.messages
            .insert(channel.clone(), history.into_iter().map(Rc::new).collect());
        self.touch_cache(&channel);
    }

    /// Return the newest `huddle_thread` message ts in the current conversation (falling back
    /// to the newest message in sample mode) so the huddle bar can open its thread (`F-COLLAB-014`).
    pub fn latest_huddle_thread_ts(&self, sample_fallback: bool, cx: &App) -> Option<Ts> {
        let messages = &self.data.read(cx).messages;
        messages
            .iter()
            .rev()
            .find(|m| m.subtype == Some(slackless_core::types::MessageSubtype::HuddleThread))
            .or_else(|| sample_fallback.then(|| messages.last()).flatten())
            .map(|m| m.ts.clone())
    }

    /// Look up an already-loaded message by timestamp (used to seed `ThreadPanel` on frame 0).
    pub fn message_by_ts(&self, channel: &ChannelId, ts: &Ts, cx: &App) -> Option<Message> {
        if *channel == self.channel
            && let Some(m) = self.data.read(cx).messages.iter().find(|m| &m.ts == ts)
        {
            return Some(Message::clone(m));
        }
        self.messages
            .get(channel)
            .and_then(|history| history.iter().find(|m| &m.ts == ts))
            .map(|m| Message::clone(m))
    }

    pub fn set_conversation(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        if self.channel != channel {
            let leaving = self.channel.clone();
            // Restore the live tail of any detached far-back view before leaving so returning
            // opens at the live tail instead of a stale detached window.
            if let Some(saved) = self.detached.remove(&leaving) {
                self.messages.insert(leaving.clone(), saved.tail);
            }
            if self.pending_jump.take().is_some() {
                self.jump_id += 1;
                cx.emit(MessageListEvent::CancelJump { channel: leaving });
            }
            self.pending_highlight = None;
            self.pending_highlight_persistent = false;
            self.highlight_clear = gpui_kit::gpui::Task::ready(());
            self.requested_newer = None;
            self.data.update(cx, |data, _| {
                data.toggled_deleted.clear();
                data.highlighted = None;
                data.loading_jump = None;
            });
        }
        self.channel = channel.clone();
        self.touch_cache(&channel);
        self.pending_initial_unread_jump = true;
        self.sync(cx);
    }

    /// Toggle whether a single locally preserved deleted message is expanded or collapsed.
    pub fn toggle_deleted(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        self.data.update(cx, |data, _| {
            if !data.toggled_deleted.remove(ts) {
                data.toggled_deleted.insert(ts.clone());
            }
        });
        self.refresh(cx);
    }

    /// Clear per-message deleted overrides when the global preference changes so every deleted
    /// message follows the newly chosen default immediately.
    pub fn reset_deleted_overrides(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |data, _| data.toggled_deleted.clear());
        self.refresh(cx);
    }

    /// Move the visible transcript's `"New"` divider cursor (e.g. pressing Esc clears it).
    pub fn set_last_read(&mut self, last_read: Option<Ts>, cx: &mut Context<Self>) {
        let changed = self.data.update(cx, |data, _| {
            if data.last_read != last_read {
                data.last_read = last_read;
                data.recompute_first_unread();
                true
            } else {
                false
            }
        });
        if changed {
            self.refresh(cx);
        }
    }

    /// Append a message to `channel`'s history (live event or optimistic local send). Appends
    /// to the visible conversation also advance the virtual list by one row, tail-anchored.
    /// While `channel` is viewing a detached far-back window, live appends go to the saved live
    /// tail so they never create a hole at the bottom of the detached transcript.
    pub fn append(&mut self, channel: ChannelId, message: Message, cx: &mut Context<Self>) {
        let message = Rc::new(message);
        if let Some(detached) = self.detached.get_mut(&channel) {
            let count_as_new = !message.hidden;
            detached.tail.push(message);
            if count_as_new {
                detached.tail_new_count = detached.tail_new_count.saturating_add(1);
                if channel == self.channel {
                    cx.notify();
                }
            }
            return;
        }
        let visible = channel == self.channel && !message.hidden;
        if visible {
            // A live message while the initial unread jump is still pending means the unread
            // page never landed: stay at the live tail instead of jumping later.
            self.pending_initial_unread_jump = false;
            self.data.update(cx, |data, _| {
                data.messages.push(message.clone());
                data.recompute_first_unread();
            });
        }
        self.messages.entry(channel).or_default().push(message);
        if visible {
            self.scroller.update(cx, |scroller, cx| {
                scroller.append(1, cx);
            });
        }
        cx.notify();
    }

    /// Bring the newest message into view, as Slack does after you send one. If the channel is
    /// viewing a detached far-back window, re-attaches the saved live tail first.
    pub fn show_latest(&mut self, cx: &mut Context<Self>) {
        self.reattach_tail(cx);
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
    }

    /// Re-attach the saved live tail for the open conversation if it is detached.
    pub fn reattach_tail(&mut self, cx: &mut Context<Self>) {
        if let Some(saved) = self.detached.remove(&self.channel) {
            self.messages.insert(self.channel.clone(), saved.tail);
            self.requested_older = None;
            self.requested_newer = None;
            self.sync(cx);
        }
    }

    /// Whether `channel` is currently showing a detached far-back window.
    pub fn detached_source(&self, channel: &ChannelId) -> Option<DetachedSource> {
        self.detached.get(channel).map(|d| d.source)
    }

    /// Generation number of `channel`'s active detached window, if detached.
    pub fn detached_generation(&self, channel: &ChannelId) -> Option<u64> {
        self.detached.get(channel).map(|d| d.generation)
    }

    /// Record SQLite's contiguous floor `floor` on an active `Local` detached window so scrolling
    /// up to or below `floor` asks Slack (`FetchHistoryBefore`) instead of stopping at SQLite.
    pub fn set_detached_store_oldest(&mut self, channel: &ChannelId, generation: u64, floor: Ts) {
        if let Some(detached) = self.detached.get_mut(channel)
            && detached.generation == generation
        {
            detached.store_oldest = Some(match detached.store_oldest.take() {
                Some(cur) => cur.min(floor),
                None => floor,
            });
        }
    }

    /// Whether paging strictly older than `before` in `channel`'s detached window must go to core
    /// (`FetchHistoryBefore`) rather than local SQLite.
    pub fn detached_older_is_remote(&self, channel: &ChannelId, before: &Ts) -> bool {
        let Some(detached) = self.detached.get(channel) else {
            return false;
        };
        match detached.source {
            DetachedSource::Remote => true,
            DetachedSource::Local => detached
                .store_oldest
                .as_ref()
                .is_some_and(|floor| before <= floor),
        }
    }

    /// Oldest message `ts` of the saved live tail when `channel` is detached, or of the loaded
    /// transcript otherwise (used to measure SQLite gap distance against the live tail).
    pub fn live_tail_oldest(&self, channel: &ChannelId, cx: &App) -> Option<Ts> {
        if let Some(detached) = self.detached.get(channel) {
            detached.tail.first().map(|m| m.ts.clone())
        } else if *channel == self.channel {
            self.oldest_loaded(cx)
        } else {
            self.messages
                .get(channel)
                .and_then(|v| v.first())
                .map(|m| m.ts.clone())
        }
    }

    /// Active detached window `(generation, visible ts list)` for refreshing visible rows from
    /// SQLite on `Event::StoreChanged`. Limited to the currently rendered (or scroll-top fallback)
    /// slice so busy channels never decode up to 600 rows per event.
    pub fn detached_window_tss(&self, channel: &ChannelId, cx: &App) -> Option<(u64, Vec<Ts>)> {
        let detached = self.detached.get(channel)?;
        if *channel != self.channel {
            return Some((detached.generation, Vec::new()));
        }
        let msgs = &self.data.read(cx).messages;
        if msgs.is_empty() {
            return Some((detached.generation, Vec::new()));
        }
        let (start, end) = match self.rendered_range.get() {
            Some((lo, hi)) => {
                const OVERSCAN: usize = 10;
                let start = lo.saturating_sub(OVERSCAN).min(msgs.len());
                let end = hi.saturating_add(1 + OVERSCAN).min(msgs.len());
                (start, end.max(start))
            }
            None => {
                const FALLBACK_VISIBLE_ROWS: usize = 40;
                let start = self
                    .scroller
                    .read(cx)
                    .logical_scroll_top()
                    .item_ix
                    .min(msgs.len());
                let end = start.saturating_add(FALLBACK_VISIBLE_ROWS).min(msgs.len());
                (start, end)
            }
        };
        let tss = msgs[start..end].iter().map(|m| m.ts.clone()).collect();
        Some((detached.generation, tss))
    }

    /// Refresh rows of an active detached window in place by `ts` (e.g. edits, deletes,
    /// reactions, reply counts arriving via `StoreChanged`), preserving unchanged allocations
    /// and scroll position.
    pub fn refresh_detached_rows(
        &mut self,
        channel: &ChannelId,
        generation: u64,
        updated: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .detached
            .get(channel)
            .is_some_and(|d| d.generation == generation)
        {
            return;
        }
        if updated.is_empty() {
            return;
        }
        let mut by_ts: HashMap<Ts, Message> =
            updated.into_iter().map(|m| (m.ts.clone(), m)).collect();
        let mut changed = false;
        if let Some(history) = self.messages.get_mut(channel) {
            for slot in history.iter_mut() {
                if let Some(fresh) = by_ts.remove(&slot.ts)
                    && **slot != fresh
                {
                    *slot = Rc::new(fresh);
                    changed = true;
                }
            }
        }
        if changed && *channel == self.channel {
            self.refresh(cx);
        }
    }

    /// Number of new live messages received in `channel`'s saved tail while detached.
    #[cfg(test)]
    pub fn detached_tail_new_count(&self, channel: &ChannelId) -> usize {
        self.detached.get(channel).map_or(0, |d| d.tail_new_count)
    }

    /// Length of `channel`'s saved live tail while detached.
    #[cfg(test)]
    pub fn detached_tail_len(&self, channel: &ChannelId) -> Option<usize> {
        self.detached.get(channel).map(|d| d.tail.len())
    }

    /// Whether a far-back jump is currently showing the top loading row.
    #[cfg(test)]
    pub fn is_loading_jump(&self, cx: &App) -> bool {
        self.data.read(cx).loading_jump.is_some()
    }

    /// The exact label of the top loading row while a jump is pending.
    #[cfg(test)]
    pub fn loading_jump_label_for_test(&self, cx: &App) -> Option<&'static str> {
        self.data.read(cx).loading_jump
    }

    fn set_loading_jump(&mut self, loading: Option<&'static str>, cx: &mut Context<Self>) {
        let changed = self.data.update(cx, |data, cx| {
            if data.loading_jump != loading {
                data.loading_jump = loading;
                cx.notify();
                true
            } else {
                false
            }
        });
        if changed {
            if !self.data.read(cx).messages.is_empty() {
                self.scroller
                    .update(cx, |scroller, cx| scroller.remeasure_items(0..1, cx));
            }
            cx.notify();
        }
    }

    /// Whether the open transcript is attached to the live tail and at the bottom (not scrolled
    /// up into older history or viewing a detached far-back jump window).
    pub fn is_at_live_bottom(&self, cx: &App) -> bool {
        !self.detached.contains_key(&self.channel) && !self.scroller.read(cx).is_scrolled_up()
    }

    /// Whether the newest message is in view (new ones keep it so).
    #[cfg(test)]
    pub fn shows_latest(&self, cx: &App) -> bool {
        self.scroller.read(cx).is_following_tail()
    }

    /// Replace `channel`'s history (live mode: re-read from the store after it changed). An
    /// unchanged history is a no-op; one that only grew keeps the scroll position. Pages
    /// older than the refreshed window (loaded by [`MessageList::prepend_history`]) survive
    /// the refresh, so scrolling back does not reload what the reader already paged in.
    /// Refreshed messages that did not change keep the allocation the transcript shows, so
    /// the transcript is diffed by pointer instead of being copied and compared whole.
    pub fn set_history(
        &mut self,
        channel: ChannelId,
        history: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        self.set_history_with_floor(channel, history, None, cx);
    }

    /// Like [`Self::set_history`], optionally enforcing a contiguous floor `floor`: any cached
    /// rows with `ts < floor` are dropped so a raised floor (e.g. after an offline gap) never
    /// leaves pre-gap rows stitched directly above the post-gap page.
    pub fn set_history_with_floor(
        &mut self,
        channel: ChannelId,
        history: Vec<Message>,
        floor: Option<&Ts>,
        cx: &mut Context<Self>,
    ) {
        if let Some(detached) = self.detached.get_mut(&channel) {
            if !history.is_empty() {
                let prev_newest = detached.tail.last().map(|m| m.ts.clone());
                if let Some(floor) = floor {
                    let drop_n = detached
                        .tail
                        .iter()
                        .take_while(|message| message.ts < *floor)
                        .count();
                    if drop_n > 0 {
                        detached.tail.drain(..drop_n);
                    }
                }
                let oldest = &history[0].ts;
                let pages = detached
                    .tail
                    .iter()
                    .take_while(|message| message.ts < *oldest)
                    .count();
                let refreshed = detached.tail.split_off(pages);
                detached.tail.extend(reuse_unchanged(refreshed, history));
                if let Some(prev) = prev_newest {
                    let newly_added = detached
                        .tail
                        .iter()
                        .rev()
                        .take_while(|m| m.ts > prev)
                        .filter(|m| !m.hidden)
                        .count();
                    if newly_added > 0 {
                        detached.tail_new_count =
                            detached.tail_new_count.saturating_add(newly_added);
                        if channel == self.channel {
                            cx.notify();
                        }
                    }
                }
            }
            return;
        }
        let merged = match self.messages.remove(&channel) {
            Some(mut stored) if !history.is_empty() => {
                if let Some(floor) = floor {
                    let drop_n = stored
                        .iter()
                        .take_while(|message| message.ts < *floor)
                        .count();
                    if drop_n > 0 {
                        stored.drain(..drop_n);
                    }
                }
                let oldest = &history[0].ts;
                let pages = stored
                    .iter()
                    .take_while(|message| message.ts < *oldest)
                    .count();
                let refreshed = stored.split_off(pages);
                stored.extend(reuse_unchanged(refreshed, history));
                stored
            }
            _ => history.into_iter().map(Rc::new).collect(),
        };
        let visible = channel == self.channel;
        self.messages.insert(channel.clone(), merged);
        self.touch_cache(&channel);
        if !visible {
            return;
        }
        let next_shown = history_of(&self.messages, &self.channel);
        let prev_shown = self.data.read(cx).messages.clone();
        if same_messages(&prev_shown, &next_shown) {
            return;
        }
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        let mut diff = diff_sorted_history(&prev_shown, &next_shown, show_deleted);
        if diff.shared == 0
            || prev_shown.is_empty()
            || next_shown.is_empty()
            || self.scroller.read(cx).item_count() != prev_shown.len()
        {
            return self.sync(cx);
        }
        // Keep an in-flight older-page request across tail/in-place updates (S5): only forget it
        // when the front of the window itself moved.
        if prev_shown.first().map(|m| &m.ts) != next_shown.first().map(|m| &m.ts) {
            self.requested_older = None;
        }
        let next_len = next_shown.len();
        let (prev_unread_ts, next_unread_ix) = self.data.update(cx, |data, _| {
            let prev_unread_ts = data
                .first_unread_ix
                .and_then(|ix| data.messages.get(ix))
                .map(|m| m.ts.clone());
            data.messages = next_shown;
            data.recompute_first_unread();
            // Keep active inline edits on surviving messages; drop editing only if the edited
            // message itself was removed.
            if let Some(edit_ts) = data.editing.as_ref()
                && data
                    .messages
                    .binary_search_by(|m| m.ts.cmp(edit_ts))
                    .is_err()
            {
                data.editing = None;
            }
            if let Some(active_ts) = data.active.as_ref()
                && data
                    .messages
                    .binary_search_by(|m| m.ts.cmp(active_ts))
                    .is_err()
            {
                data.active = None;
            }
            (prev_unread_ts, data.first_unread_ix)
        });
        let next_unread_ts =
            next_unread_ix.and_then(|ix| self.data.read(cx).messages.get(ix).map(|m| m.ts.clone()));
        if prev_unread_ts != next_unread_ts {
            if let Some(old_ts) = prev_unread_ts
                && let Ok(old_ix) = self
                    .data
                    .read(cx)
                    .messages
                    .binary_search_by(|m| m.ts.cmp(&old_ts))
            {
                diff.remeasure.push(old_ix);
            }
            if let Some(new_ix) = next_unread_ix {
                diff.remeasure.push(new_ix);
            }
        }
        let ranges = remeasure_ranges(&mut diff.remeasure, next_len);
        self.scroller.update(cx, |scroller, cx| {
            for splice in diff.splices {
                match splice {
                    HistorySplice::Insert { at, count } => {
                        scroller.splice(at..at, count, cx);
                    }
                    HistorySplice::Remove { at, count } => {
                        scroller.splice(at..at + count, 0, cx);
                    }
                }
            }
            for range in ranges {
                scroller.remeasure_items(range, cx);
            }
        });
        cx.notify();
    }

    /// Prepend or interleave a page of `older` history into `channel` (a
    /// [`MessageListEvent::NeedOlder`] read, oldest first), keeping the reader's place: each
    /// inserted run is spliced at its exact index so any top row newer than the insertion point
    /// keeps the exact same message and pixel offset without a full remeasure. Existing rows
    /// whose verified copy differs (edits or deletions) are replaced and individually remeasured.
    pub fn prepend_history(
        &mut self,
        channel: ChannelId,
        older: Vec<Message>,
        cx: &mut Context<Self>,
    ) {
        let history = self.messages.entry(channel.clone()).or_default();
        merge_older(history, older);
        if channel != self.channel {
            return;
        }
        let prev_shown = self.data.read(cx).messages.clone();
        let next_shown = history_of(&self.messages, &self.channel);
        if same_messages(&prev_shown, &next_shown) {
            return;
        }
        let next_len = next_shown.len();
        let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
        let mut diff = diff_sorted_history(&prev_shown, &next_shown, show_deleted);
        let ranges = remeasure_ranges(&mut diff.remeasure, next_len);
        self.data.update(cx, |data, _| {
            data.messages = next_shown;
            data.recompute_first_unread();
        });
        self.scroller.update(cx, |scroller, cx| {
            if prev_shown.is_empty() {
                scroller.reset(next_len, cx);
            } else {
                for splice in diff.splices {
                    match splice {
                        HistorySplice::Insert { at, count } => {
                            scroller.splice(at..at, count, cx);
                        }
                        HistorySplice::Remove { at, count } => {
                            scroller.splice(at..at + count, 0, cx);
                        }
                    }
                }
                for range in ranges {
                    scroller.remeasure_items(range, cx);
                }
            }
        });
        cx.notify();
    }

    /// Prepend a page of `older` history into an active detached far-back window, verified by
    /// `generation` and `before == oldest_loaded`. Caps the far (newest) end of the window to
    /// [`DETACHED_WINDOW_CAP`] so scrolling back stays bounded in memory.
    pub fn prepend_detached_older(
        &mut self,
        channel: ChannelId,
        generation: u64,
        before: &Ts,
        mut older: Vec<Message>,
        hit_start: bool,
        cx: &mut Context<Self>,
    ) {
        if channel != self.channel || self.oldest_loaded(cx).as_ref() != Some(before) {
            return;
        }
        let Some(detached) = self.detached.get_mut(&channel) else {
            return;
        };
        if detached.generation != generation {
            return;
        }
        detached.older_retry_after = None;
        detached.older_error_count = 0;
        older.retain(|m| m.ts < *before);
        if hit_start || older.is_empty() {
            detached.hit_start = true;
        }
        if older.is_empty() {
            return;
        }
        let history = self.messages.entry(channel.clone()).or_default();
        merge_older(history, older);
        if history.len() > DETACHED_WINDOW_CAP {
            history.truncate(DETACHED_WINDOW_CAP);
            if let Some(detached) = self.detached.get_mut(&channel)
                && let Some(floor) = detached.store_oldest.as_ref()
                && history.last().is_some_and(|newest| newest.ts < *floor)
            {
                detached.source = DetachedSource::Remote;
            }
        }
        let (prev_visible, prev_first) = {
            let shown = &self.data.read(cx).messages;
            (shown.len(), shown.first().map(|m| m.ts.clone()))
        };
        let visible = history_of(&self.messages, &self.channel);
        let added_front = prev_first.as_ref().map_or(visible.len(), |first| {
            visible.iter().take_while(|m| m.ts < *first).count()
        });
        let visible_len = visible.len();
        let dropped_back = prev_visible
            .saturating_add(added_front)
            .saturating_sub(visible_len);
        if added_front == 0 && dropped_back == 0 {
            return;
        }
        if added_front > 0 && self.requested_older.as_ref() == Some(before) {
            self.requested_older = None;
        }
        self.data.update(cx, |data, _| {
            data.messages = visible;
            data.recompute_first_unread();
        });
        if let Some((lo, hi)) = self.rendered_range.get() {
            let last = visible_len.saturating_sub(1);
            self.rendered_range.set(Some((
                lo.saturating_add(added_front).min(last),
                hi.saturating_add(added_front).min(last),
            )));
        }
        self.scroller.update(cx, |scroller, cx| {
            if prev_visible == 0 {
                scroller.reset(visible_len, cx);
            } else {
                if added_front > 0 {
                    scroller.prepend(added_front, cx);
                }
                if dropped_back > 0 {
                    scroller.splice(visible_len..visible_len + dropped_back, 0, cx);
                }
            }
        });
        cx.notify();
    }

    /// Display a non-contiguous far-back `window` around a jump target as a detached transcript
    /// instead of prepending it directly under the live tail (which would leave a silent hole).
    /// The previously loaded live tail is saved and automatically re-attached once newer paging
    /// ([`Self::append_newer_history`]) meets or overlaps it.
    pub fn set_detached_history(
        &mut self,
        channel: ChannelId,
        mut window: Vec<Message>,
        source: DetachedSource,
        cx: &mut Context<Self>,
    ) {
        window.sort_by(|a, b| a.ts.cmp(&b.ts));
        window.dedup_by(|later, earlier| later.ts == earlier.ts);
        if window.is_empty() {
            return;
        }
        let (saved_tail, tail_new_count) = self
            .detached
            .remove(&channel)
            .map(|d| (d.tail, d.tail_new_count))
            .or_else(|| self.messages.remove(&channel).map(|tail| (tail, 0)))
            .unwrap_or_default();
        // If the window already touches or overlaps the saved live tail, merge contiguously and
        // stay attached (no hole exists).
        let overlaps_tail = saved_tail
            .first()
            .zip(window.last())
            .is_some_and(|(tail_first, win_last)| win_last.ts >= tail_first.ts);
        if overlaps_tail {
            let mut merged = saved_tail;
            merge_older(&mut merged, window);
            self.messages.insert(channel.clone(), merged);
            self.touch_cache(&channel);
            self.requested_older = None;
            self.requested_newer = None;
            if channel == self.channel {
                self.sync(cx);
            }
            return;
        }
        self.next_detached_generation = self.next_detached_generation.wrapping_add(1).max(1);
        let generation = self.next_detached_generation;
        self.detached.insert(
            channel.clone(),
            DetachedTail {
                tail: saved_tail,
                source,
                generation,
                store_oldest: None,
                tail_new_count,
                hit_start: false,
                older_retry_after: None,
                newer_retry_after: None,
                older_error_count: 0,
                newer_error_count: 0,
                toasted_older_error: false,
                toasted_newer_error: false,
            },
        );
        self.messages
            .insert(channel.clone(), window.into_iter().map(Rc::new).collect());
        self.touch_cache(&channel);
        self.requested_older = None;
        self.requested_newer = None;
        if channel == self.channel {
            self.sync(cx);
        }
    }

    /// Append a page of `newer` history to a detached far-back transcript (oldest first), verified
    /// by `generation` and `after == newest_loaded`. When `connected_to_store` is set, switches
    /// subsequent newer paging to `DetachedSource::Local` (SQLite). Caps the far (oldest) end of
    /// the window to [`DETACHED_WINDOW_CAP`] to bound memory. Once the window meets or overlaps
    /// the saved live tail (or `reached_tail` is true), stitches the saved tail back on and ends
    /// detached mode.
    #[allow(clippy::too_many_arguments)]
    pub fn append_newer_history(
        &mut self,
        channel: ChannelId,
        generation: u64,
        after: &Ts,
        mut newer: Vec<Message>,
        reached_tail: bool,
        connected_to_store: Option<Ts>,
        cx: &mut Context<Self>,
    ) {
        if channel != self.channel || self.newest_loaded(cx).as_ref() != Some(after) {
            return;
        }
        let Some(detached) = self.detached.get_mut(&channel) else {
            return;
        };
        if detached.generation != generation {
            return;
        }
        detached.newer_retry_after = None;
        detached.newer_error_count = 0;
        if let Some(floor) = connected_to_store {
            detached.source = DetachedSource::Local;
            detached.store_oldest = Some(match detached.store_oldest.take() {
                Some(cur) => cur.min(floor),
                None => floor,
            });
        }
        newer.sort_by(|a, b| a.ts.cmp(&b.ts));
        newer.dedup_by(|later, earlier| later.ts == earlier.ts);
        let history = self.messages.entry(channel.clone()).or_default();
        let last_existing = history.last().map(|m| m.ts.clone());
        newer.retain(|m| last_existing.as_ref().is_none_or(|last| m.ts > *last));
        history.extend(newer.into_iter().map(Rc::new));
        let newest_win = history.last().map(|m| m.ts.clone());
        let meets_tail = reached_tail
            || self
                .detached
                .get(&channel)
                .and_then(|d| d.tail.first())
                .zip(newest_win.as_ref())
                .is_some_and(|(tail_first, win_last)| *win_last >= tail_first.ts);
        if meets_tail && let Some(saved) = self.detached.remove(&channel) {
            let cut = history.last().map(|m| m.ts.clone());
            history.extend(
                saved
                    .tail
                    .into_iter()
                    .filter(|m| cut.as_ref().is_none_or(|last| m.ts > *last)),
            );
            if history.len() > DETACHED_WINDOW_CAP {
                let excess = history.len() - DETACHED_WINDOW_CAP;
                history.drain(..excess);
                self.requested_older = None;
            }
            self.requested_newer = None;
        } else if history.len() > DETACHED_WINDOW_CAP {
            let excess = history.len() - DETACHED_WINDOW_CAP;
            history.drain(..excess);
            if let Some(detached) = self.detached.get_mut(&channel) {
                detached.hit_start = false;
            }
        }
        let prev_visible = self.data.read(cx).messages.len();
        let visible = history_of(&self.messages, &self.channel);
        let dropped_front = visible.first().map_or(prev_visible, |new_first| {
            self.data
                .read(cx)
                .messages
                .iter()
                .take_while(|m| m.ts < new_first.ts)
                .count()
        });
        let surviving = prev_visible.saturating_sub(dropped_front);
        let visible_len = visible.len();
        let added_back = visible_len.saturating_sub(surviving);
        if dropped_front == 0 && added_back == 0 {
            return;
        }
        if added_back > 0 && self.requested_newer.as_ref() == Some(after) {
            self.requested_newer = None;
        }
        self.data.update(cx, |data, _| {
            data.messages = visible;
            data.recompute_first_unread();
        });
        if let Some((lo, hi)) = self.rendered_range.get() {
            self.rendered_range.set(Some((
                lo.saturating_sub(dropped_front),
                hi.saturating_sub(dropped_front),
            )));
        }
        self.scroller.update(cx, |scroller, cx| {
            if prev_visible == 0 {
                scroller.reset(visible_len, cx);
            } else {
                let was_tail = scroller.is_following_tail();
                if dropped_front > 0 {
                    scroller.splice(0..dropped_front, 0, cx);
                }
                if added_back > 0 {
                    // Keep the reader anchored at the bottom of the previous page if they had
                    // scrolled to the bottom of the detached window, rather than leaping past the
                    // newly loaded newer messages.
                    scroller.append(added_back, cx);
                    if was_tail && surviving > 0 {
                        scroller.scroll_to_item(surviving - 1, cx);
                    }
                }
            }
        });
        cx.notify();
    }

    /// Whether `channel`'s in-memory message history currently contains `ts`.
    pub fn has_message(&self, channel: &ChannelId, ts: &Ts) -> bool {
        self.messages
            .get(channel)
            .is_some_and(|history| history.iter().any(|message| message.ts == *ts))
    }

    /// Add the signed-in user's `name` reaction to `ts` in `channel` (emoji picker pick).
    pub fn add_reaction(
        &mut self,
        channel: &ChannelId,
        ts: &Ts,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let me = self.fixtures.self_user.clone();
        let message = self
            .messages
            .get_mut(channel)
            .and_then(|history| history.iter_mut().find(|message| &message.ts == ts));
        if message.is_some_and(|message| actions::add_reaction(Rc::make_mut(message), &me, name)) {
            cx.emit(MessageListEvent::Changed {
                channel: channel.clone(),
                change: MessageChange::React {
                    ts: ts.clone(),
                    name: name.to_owned(),
                    add: true,
                },
            });
        }
        if *channel == self.channel {
            self.refresh(cx);
        }
    }

    /// Rebuild the render snapshot for the current conversation and reset the list onto it.
    fn sync(&mut self, cx: &mut Context<Self>) {
        self.requested_older = None;
        self.rendered_range.set(None);
        self.older_check_queued.set(false);
        self.newer_check_queued.set(false);
        let history = history_of(&self.messages, &self.channel);
        let last_read = self.fixtures.last_read(&self.channel).cloned();
        let count = history.len();
        self.data.update(cx, |data, _| {
            let switching = data.channel != self.channel;
            data.channel = self.channel.clone();
            data.messages = history;
            if switching || data.last_read.is_none() {
                data.last_read = last_read;
            }
            data.recompute_first_unread();
            data.editing = None;
            data.active = None;
        });
        self.scroller
            .update(cx, |scroller, cx| scroller.reset(count, cx));
        cx.notify();
    }

    /// Re-project the current conversation after an in-place change: rows keep their place,
    /// heights are remeasured.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let history = history_of(&self.messages, &self.channel);
        self.data.update(cx, |data, _| {
            data.messages = history;
            data.recompute_first_unread();
        });
        self.scroller
            .update(cx, |scroller, cx| scroller.remeasure(cx));
        cx.notify();
    }

    /// Away from the live tail and near the top, ask the root for the next older page, once per
    /// oldest message. Triggered on scroller state changes, non-zero scroll events, and near-top
    /// row renders (never synchronously inside `Render::render`). A list still following its tail
    /// (freshly reset, or shorter than the viewport) never asks.
    fn request_older_near_top(
        &mut self,
        scroller: &Entity<MessageScrollerState>,
        cx: &mut Context<Self>,
    ) {
        let near_top = {
            let state = scroller.read(cx);
            !state.is_following_tail() && state.logical_scroll_top().item_ix <= NEAR_TOP_ROWS
        };
        if !near_top {
            return;
        }
        let before = {
            let Some(oldest) = self.data.read(cx).messages.first() else {
                return;
            };
            if self.requested_older.as_ref() == Some(&oldest.ts) {
                return;
            }
            oldest.ts.clone()
        };
        let detached_gen = if let Some(detached) = self.detached.get(&self.channel) {
            if detached.hit_start {
                return;
            }
            if detached
                .older_retry_after
                .as_ref()
                .is_some_and(|(ts, until)| ts == &before && std::time::Instant::now() < *until)
            {
                return;
            }
            Some(detached.generation)
        } else {
            None
        };
        self.requested_older = Some(before.clone());
        cx.emit(MessageListEvent::NeedOlder {
            channel: self.channel.clone(),
            before,
            detached_gen,
        });
    }

    /// While viewing a detached far-back window, ask the root for the next newer page when the
    /// reader scrolls near its bottom (or the window is shorter than the look-ahead), until it
    /// meets the saved live tail.
    fn request_newer_near_bottom(
        &mut self,
        scroller: &Entity<MessageScrollerState>,
        cx: &mut Context<Self>,
    ) {
        let Some(detached) = self.detached.get(&self.channel) else {
            return;
        };
        let source = detached.source;
        let generation = detached.generation;
        let (count, newest) = {
            let messages = &self.data.read(cx).messages;
            (messages.len(), messages.last().map(|m| m.ts.clone()))
        };
        let Some(after) = newest else {
            return;
        };
        if detached
            .newer_retry_after
            .as_ref()
            .is_some_and(|(ts, until)| ts == &after && std::time::Instant::now() < *until)
        {
            return;
        }
        let near_bottom = {
            let state = scroller.read(cx);
            let top = state.logical_scroll_top().item_ix;
            !state.is_scrolled_up()
                || count <= NEAR_BOTTOM_ROWS
                || top.saturating_add(NEAR_BOTTOM_ROWS) >= count
                || self.rendered_range.get().is_some_and(|(min_ix, max_ix)| {
                    top >= min_ix
                        && top <= max_ix
                        && max_ix.saturating_add(NEAR_BOTTOM_ROWS) >= count
                })
        };
        if !near_bottom || self.requested_newer.as_ref() == Some(&after) {
            return;
        }
        self.requested_newer = Some(after.clone());
        cx.emit(MessageListEvent::NeedNewer {
            channel: self.channel.clone(),
            after,
            source,
            generation,
        });
    }

    /// Record a failed newer-history fetch for a detached window: arms exponential backoff so
    /// subsequent renders do not storm retries, and returns `true` only on the first error in
    /// this detached window (toast once per window).
    pub fn record_newer_error(
        &mut self,
        channel: &ChannelId,
        generation: u64,
        after: &Ts,
        cx: &App,
    ) -> bool {
        if *channel != self.channel || self.newest_loaded(cx).as_ref() != Some(after) {
            return false;
        }
        let Some(detached) = self.detached.get_mut(channel) else {
            return false;
        };
        if detached.generation != generation {
            return false;
        }
        detached.newer_error_count = detached.newer_error_count.saturating_add(1);
        let secs = (DETACHED_ERROR_BACKOFF_BASE_SECS
            << detached.newer_error_count.saturating_sub(1).min(3))
        .min(DETACHED_ERROR_BACKOFF_MAX_SECS);
        detached.newer_retry_after = Some((
            after.clone(),
            std::time::Instant::now() + std::time::Duration::from_secs(secs),
        ));
        self.requested_newer = None;
        !std::mem::replace(&mut detached.toasted_newer_error, true)
    }

    /// Record a failed older-history fetch for a detached window: arms exponential backoff so
    /// subsequent renders do not storm retries, and returns `true` only on the first error in
    /// this detached window (toast once per window).
    pub fn record_older_error(
        &mut self,
        channel: &ChannelId,
        generation: u64,
        before: &Ts,
        cx: &App,
    ) -> bool {
        if *channel != self.channel || self.oldest_loaded(cx).as_ref() != Some(before) {
            return false;
        }
        let Some(detached) = self.detached.get_mut(channel) else {
            return false;
        };
        if detached.generation != generation {
            return false;
        }
        detached.older_error_count = detached.older_error_count.saturating_add(1);
        let secs = (DETACHED_ERROR_BACKOFF_BASE_SECS
            << detached.older_error_count.saturating_sub(1).min(3))
        .min(DETACHED_ERROR_BACKOFF_MAX_SECS);
        detached.older_retry_after = Some((
            before.clone(),
            std::time::Instant::now() + std::time::Duration::from_secs(secs),
        ));
        self.requested_older = None;
        !std::mem::replace(&mut detached.toasted_older_error, true)
    }

    /// Clear detached paging retry backoffs on reconnect so a stalled detached window retries
    /// immediately on the next frame.
    pub fn clear_detached_retry_backoffs(&mut self, cx: &mut Context<Self>) {
        let mut cleared = false;
        for detached in self.detached.values_mut() {
            if detached.older_retry_after.take().is_some()
                || detached.newer_retry_after.take().is_some()
            {
                cleared = true;
            }
            detached.older_error_count = 0;
            detached.newer_error_count = 0;
        }
        if cleared {
            let scroller = self.scroller.clone();
            self.request_older_near_top(&scroller, cx);
            self.request_newer_near_bottom(&scroller, cx);
            cx.notify();
        }
    }

    /// A history-since request covers every page older than the oldest loaded message, so the
    /// top of the list does not ask for that page again while it is on its way.
    fn mark_older_requested(&mut self, cx: &App) {
        self.requested_older = self.oldest_loaded(cx);
    }

    /// A reload overtook the older-history read in flight: the top of the list asks again.
    pub fn forget_older_request(&mut self) {
        self.requested_older = None;
    }

    /// A jump or reveal replaces any still waiting for its history, and disarms the initial
    /// unread scroll so an async history load cannot yank the reader away from the target.
    fn start_jump(&mut self, cx: &mut Context<Self>) {
        self.jump_id += 1;
        self.pending_initial_unread_jump = false;
        // The history load a waiting jump asked for stops, so the top of the list asks again.
        if self.pending_jump.take().is_some() {
            self.requested_older = None;
            self.set_loading_jump(None, cx);
            cx.emit(MessageListEvent::CancelJump {
                channel: self.channel.clone(),
            });
        }
        self.pending_highlight = None;
        self.pending_highlight_persistent = false;
    }

    /// Whether a history load for `jump` still serves the latest jump.
    pub fn is_current_jump(&self, jump: u64) -> bool {
        jump == self.jump_id
    }

    /// The open conversation's message `ts`.
    fn current(&self, ts: &Ts) -> Option<&Message> {
        self.messages
            .get(&self.channel)?
            .iter()
            .find(|message| &message.ts == ts)
            .map(Rc::as_ref)
    }

    /// The open conversation's message `ts`, to change in place: the transcript keeps showing
    /// its shared copy until the next refresh.
    fn current_mut(&mut self, ts: &Ts) -> Option<&mut Message> {
        self.messages
            .get_mut(&self.channel)?
            .iter_mut()
            .find(|message| &message.ts == ts)
            .map(Rc::make_mut)
    }

    /// Slack permalink for `ts` in `channel`: emits `?thread_ts=...&cid=...` when the message is a
    /// thread reply (e.g. `thread_broadcast`) whose `thread_ts` differs from `ts`.
    fn message_permalink(&self, channel: &ChannelId, ts: &Ts, cx: &App) -> String {
        let thread_ts = self
            .current(ts)
            .and_then(|message| message.thread_ts.as_ref())
            .cloned()
            .or_else(|| {
                self.data
                    .read(cx)
                    .messages
                    .iter()
                    .find(|message| &message.ts == ts)
                    .and_then(|message| message.thread_ts.clone())
            })
            .filter(|thread_ts| thread_ts != ts);
        if let Some(thread_ts) = thread_ts {
            let fallback = slackless_core::types::Team::default();
            let team = self.fixtures.own_team().unwrap_or(&fallback);
            actions::thread_permalink(team, channel, &thread_ts, ts)
        } else {
            actions::permalink(&self.fixtures, channel, ts)
        }
    }

    pub fn run_action(
        &mut self,
        ts: &Ts,
        action: MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let me = self.fixtures.self_user.clone();
        let channel = self.channel.clone();
        match action {
            MessageAction::React(name) => self.add_reaction(&channel, ts, &name, cx),
            MessageAction::ToggleReaction(name) => {
                if let Some(message) = self.current_mut(ts) {
                    let add = actions::toggle_reaction(message, &me, &name);
                    cx.emit(MessageListEvent::Changed {
                        channel,
                        change: MessageChange::React {
                            ts: ts.clone(),
                            name,
                            add,
                        },
                    });
                }
                self.refresh(cx);
            }
            MessageAction::PickReaction(position) => {
                cx.emit(MessageListEvent::PickReaction {
                    channel,
                    ts: ts.clone(),
                    position,
                });
            }
            MessageAction::ReplyInThread => {
                let thread_ts = self
                    .current(ts)
                    .and_then(|message| message.thread_ts.clone())
                    .unwrap_or_else(|| ts.clone());
                cx.emit(MessageListEvent::OpenThread { channel, thread_ts });
            }
            MessageAction::CopyLink => {
                let link = self.message_permalink(&channel, ts, cx);
                actions::copy_url(&link, window, cx);
            }
            MessageAction::CopyText => {
                let message = self
                    .data
                    .read(cx)
                    .messages
                    .iter()
                    .find(|m| &m.ts == ts)
                    .cloned();
                if let Some(message) = message {
                    actions::copy_message_text(&self.fixtures, &message, window, cx);
                }
            }
            MessageAction::Forward => {
                let link = self.message_permalink(&channel, ts, cx);
                cx.emit(MessageListEvent::Forward(link));
            }
            MessageAction::SaveForLater => {
                let saved = !self.data.read(cx).saved.contains(ts);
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
                let Some(message) = self
                    .data
                    .read(cx)
                    .messages
                    .iter()
                    .find(|m| &m.ts == ts)
                    .cloned()
                else {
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
                        let _ = this.update(cx, |list, cx| {
                            actions::notify(
                                &format!("Reminder set: {when}"),
                                request.text.clone(),
                                window,
                                cx,
                            );
                            let ts = request.ts.clone();
                            cx.emit(MessageListEvent::Later(request));
                            list.set_saved(&ts, true, cx);
                        });
                    },
                );
            }
            MessageAction::MarkUnread => self.mark_unread(ts, cx),
            MessageAction::Edit => self.begin_edit(ts, window, cx),
            MessageAction::Delete => {
                let data = self.data.read(cx);
                let Some(message) = data
                    .messages
                    .iter()
                    .find(|m| &m.ts == ts)
                    .map(|m| Message::clone(m))
                else {
                    return;
                };
                let fixtures = data.fixtures.clone();
                let target_channel = self.channel.clone();
                let (this, ts) = (cx.entity().downgrade(), ts.clone());
                actions::confirm_delete(message, fixtures, window, cx, move |cx| {
                    // Gone if the list was dropped or navigated to another channel meanwhile.
                    let _ = this.update(cx, |list, cx| {
                        if list.channel == target_channel {
                            list.delete(&ts, cx);
                        }
                    });
                });
            }
            MessageAction::TogglePin => {
                let pinned = self
                    .current_mut(ts)
                    .map(|message| actions::toggle_pin(message, &channel));
                let Some(pinned) = pinned else {
                    return;
                };
                let preview = {
                    let data = self.data.read(cx);
                    data.messages
                        .iter()
                        .find(|m| &m.ts == ts)
                        .map(|m| self.fixtures.preview(m))
                        .unwrap_or_default()
                };
                actions::notify_pin_toggled(pinned, preview, window, cx);
                cx.emit(MessageListEvent::Changed {
                    channel,
                    change: MessageChange::Pin {
                        ts: ts.clone(),
                        pinned,
                    },
                });
                self.refresh(cx);
            }
            MessageAction::DismissEphemeral => {
                let row = self
                    .data
                    .read(cx)
                    .messages
                    .iter()
                    .position(|message| &message.ts == ts);
                if let Some(history) = self.messages.get_mut(&self.channel) {
                    history.retain(|m| &m.ts != ts);
                }
                let new_len = self.data.update(cx, |data, cx| {
                    data.messages.retain(|m| &m.ts != ts);
                    data.recompute_first_unread();
                    cx.notify();
                    data.messages.len()
                });
                if let Some(row) = row {
                    self.scroller.update(cx, |scroller, cx| {
                        scroller.splice(row..row + 1, 0, cx);
                        if row < new_len {
                            scroller.remeasure_items(row..row + 1, cx);
                        }
                    });
                }
                cx.notify();
            }
            MessageAction::OpenProfile(user) => cx.emit(MessageListEvent::OpenProfile(user)),
            MessageAction::OpenImage(origin) => self.open_image(ts, &origin, cx),
            MessageAction::ViewHistory => cx.emit(MessageListEvent::ViewHistory {
                channel,
                ts: ts.clone(),
            }),
            MessageAction::AddToList => cx.emit(MessageListEvent::AddToList {
                channel,
                ts: ts.clone(),
            }),
            MessageAction::SendToChannel => {}
            MessageAction::JoinHuddle => cx.emit(MessageListEvent::JoinHuddle(channel)),
            MessageAction::BlockAction { action, attachment } => {
                let live = !self.fixtures.sample;
                if let Some(message) = self.current(ts).cloned()
                    && let Some(change) = actions::dispatch_block_action(
                        live, &message, &channel, action, attachment, window, cx,
                    )
                {
                    cx.emit(MessageListEvent::Changed { channel, change });
                }
            }
            MessageAction::AttachmentAction(click) => {
                let live = !self.fixtures.sample;
                if let Some(message) = self.current(ts).cloned()
                    && let Some(change) = actions::dispatch_attachment_action(
                        live, &message, &channel, click, window, cx,
                    )
                {
                    cx.emit(MessageListEvent::Changed { channel, change });
                }
            }
        }
    }

    /// The newest message authored by the signed-in user in the open conversation (for
    /// quick unsend, `F-CORE-093`).
    pub fn latest_own_ts(&self, cx: &App) -> Option<Ts> {
        let me = &self.fixtures.self_user;
        self.data
            .read(cx)
            .messages
            .iter()
            .rev()
            .find(|m| !m.is_ephemeral && !is_deleted_ghost(m) && m.user.as_ref() == Some(me))
            .map(|m| m.ts.clone())
    }

    /// A message image was clicked: walk the conversation's messages into the viewer's
    /// image list and emit it with the clicked one's index; the root opens the viewer.
    fn open_image(&mut self, ts: &Ts, origin: &ImageOrigin, cx: &mut Context<Self>) {
        let found = {
            let data = self.data.read(cx);
            image_viewer::collect_viewer_images(
                &data.fixtures,
                data.messages.iter().map(Rc::as_ref),
                ts,
                origin,
            )
        };
        if let Some((images, index)) = found {
            cx.emit(MessageListEvent::OpenImage {
                channel: self.channel.clone(),
                images,
                index,
            });
        }
    }

    /// Slack's Up arrow in an empty composer: edit the signed-in user's newest message here.
    /// The open conversation's newest message (Esc marks the conversation read up to it).
    pub fn newest_ts(&self) -> Option<Ts> {
        let messages = self.messages.get(&self.channel)?;
        messages.last().map(|message| message.ts.clone())
    }

    pub fn edit_last_own(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let me = self.fixtures.self_user.clone();
        let newest = self
            .data
            .read(cx)
            .messages
            .iter()
            .rev()
            .find(|message| {
                message.user.as_ref() == Some(&me)
                    && !message.is_ephemeral
                    && !is_deleted_ghost(message)
            })
            .map(|message| message.ts.clone());
        if let Some(ts) = newest {
            self.begin_edit(&ts, window, cx);
        }
    }

    /// Track the message currently under the pointer for Slack's one-key shortcuts, without
    /// re-rendering the transcript (row hover styling is handled natively in paint).
    fn set_focused(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        if self.data.read(cx).active.as_ref() != Some(ts) {
            self.data
                .update(cx, |data, _| data.active = Some(ts.clone()));
        }
    }

    fn clear_focused(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        if self.data.read(cx).active.as_ref() == Some(ts) {
            self.data.update(cx, |data, _| data.active = None);
        }
    }

    /// The focused message, if the mouse has hovered or keyboard focus stepped into the transcript.
    pub fn focused(&self, cx: &App) -> Option<Ts> {
        self.data.read(cx).active.clone()
    }

    /// Move keyboard focus up (`forward == false`) or down (`forward == true`) one message row
    /// in the transcript (`F-SHELL-273`), scrolling the newly focused message into view.
    pub fn step_focus(&mut self, forward: bool, cx: &mut Context<Self>) {
        let next = {
            let data = self.data.read(cx);
            let len = data.messages.len();
            if len == 0 {
                return;
            }
            let current = data
                .active
                .as_ref()
                .and_then(|ts| data.messages.iter().position(|m| &m.ts == ts));
            let ix = match current {
                Some(ix) if forward => (ix + 1).min(len - 1),
                Some(ix) => ix.saturating_sub(1),
                None => len - 1,
            };
            (ix, data.messages[ix].ts.clone())
        };
        let (ix, ts) = next;
        self.data.update(cx, |data, _| {
            data.active = Some(ts);
        });
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_focused_for_test(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        self.set_focused(ts, cx);
    }

    #[cfg(test)]
    pub(crate) fn is_editing_for_test(&self, cx: &App) -> bool {
        self.data.read(cx).editing.is_some()
    }

    #[cfg(test)]
    pub(crate) fn edit_text_for_test(&self, cx: &App) -> String {
        self.data.read(cx).edit_composer.read(cx).text()
    }

    #[cfg(test)]
    pub(crate) fn own_message_ts_for_test(&self) -> Option<Ts> {
        let self_user = &self.fixtures.self_user;
        self.messages
            .get(&self.channel)?
            .iter()
            .find(|m| m.user.as_ref() == Some(self_user))
            .map(|m| m.ts.clone())
    }

    #[cfg(test)]
    pub(crate) fn message_count_for_test(&self, cx: &App) -> usize {
        self.data.read(cx).messages.len()
    }

    #[cfg(test)]
    pub(crate) fn messages_snapshot_for_test(&self, cx: &App) -> Vec<(Ts, String)> {
        self.data
            .read(cx)
            .messages
            .iter()
            .map(|m| (m.ts.clone(), m.text.clone()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn scroll_to_item_for_test(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.scroller
            .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
    }

    #[cfg(test)]
    pub(crate) fn scroll_top_ix_for_test(&self, cx: &App) -> usize {
        self.scroller.read(cx).logical_scroll_top().item_ix
    }

    #[cfg(test)]
    pub(crate) fn last_message_text_for_test(&self, cx: &App) -> Option<String> {
        self.data.read(cx).messages.last().map(|m| m.text.clone())
    }

    #[cfg(test)]
    pub(crate) fn highlighted_for_test(&self, cx: &App) -> Option<Ts> {
        self.data.read(cx).highlighted.clone()
    }

    #[cfg(test)]
    pub(crate) fn requested_older_for_test(&self) -> Option<Ts> {
        self.requested_older.clone()
    }

    #[cfg(test)]
    pub(crate) fn requested_newer_for_test(&self) -> Option<Ts> {
        self.requested_newer.clone()
    }

    #[cfg(test)]
    pub(crate) fn detached_hit_start_for_test(&self, channel: &ChannelId) -> bool {
        self.detached.get(channel).is_some_and(|d| d.hit_start)
    }

    /// A one-key shortcut on the focused message, routed through the row's own
    /// [`MessageAction`] handler — the same one the hover bar and menu run. No-op while no
    /// message is focused (the mouse has not hovered the transcript yet) or the action does
    /// not apply: Edit and Delete are the signed-in user's only.
    pub fn focus_action(
        &mut self,
        action: MessageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (ts, set) = {
            let data = self.data.read(cx);
            let Some(ts) = data.active.clone() else {
                return;
            };
            let set = match data.messages.iter().find(|message| message.ts == ts) {
                Some(message) => ActionSet {
                    own: message.user.as_ref() == Some(&self.fixtures.self_user),
                    reply: true,
                    saved: data.saved.contains(&message.ts),
                    pinned: message.pinned_to.contains(&self.channel),
                    in_thread: false,
                },
                None => return,
            };
            (ts, set)
        };
        if !actions::eligible(set, &action) {
            return;
        }
        self.run_action(&ts, action, window, cx);
    }

    /// The date divider's "Jump to…": scroll to the newest message, or to the first message
    /// at or after a point in time, asking the root to page history in first when the loaded
    /// window does not cover it. While detached, re-attaches immediately when `since` falls inside
    /// the saved live tail, or fetches a fresh window when `since` falls in the gap or earlier.
    pub fn jump(&mut self, jump: Jump, cx: &mut Context<Self>) {
        const DAY: i64 = 86_400;
        self.start_jump(cx);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
            });
        let since = match jump {
            Jump::Recent => {
                self.show_latest(cx);
                return;
            }
            Jump::Yesterday => now - DAY,
            Jump::LastWeek => now - 7 * DAY,
            Jump::LastMonth => now - 30 * DAY,
            Jump::Beginning => 0,
        };
        if let Some(detached) = self.detached.get(&self.channel) {
            if since > 0
                && detached
                    .tail
                    .first()
                    .and_then(|m| m.ts.secs())
                    .is_some_and(|tail_first| since >= tail_first)
            {
                self.reattach_tail(cx);
                self.scroll_to_time(since, cx);
                return;
            }
            let oldest_secs = self.oldest_loaded(cx).and_then(|ts| ts.secs());
            let newest_secs = self.newest_loaded(cx).and_then(|ts| ts.secs());
            if since > 0
                && oldest_secs.is_some_and(|oldest| oldest <= since)
                && newest_secs.is_some_and(|newest| newest >= since)
            {
                self.scroll_to_time(since, cx);
                return;
            }
            let label = if newest_secs.is_some_and(|newest| since > newest) {
                "Loading newer messages…"
            } else if oldest_secs.is_none() {
                "Loading messages…"
            } else {
                "Loading older messages…"
            };
            self.pending_jump = Some(since);
            self.set_loading_jump(Some(label), cx);
            self.mark_older_requested(cx);
            cx.emit(MessageListEvent::NeedHistorySince {
                channel: self.channel.clone(),
                since,
                jump: self.jump_id,
            });
            return;
        }
        let oldest = self.oldest_loaded(cx);
        let starts_after = oldest
            .as_ref()
            .and_then(Ts::secs)
            .is_none_or(|oldest| oldest > since);
        if starts_after {
            let label = if oldest.is_none() {
                "Loading messages…"
            } else {
                "Loading older messages…"
            };
            self.pending_jump = Some(since);
            self.set_loading_jump(Some(label), cx);
            self.mark_older_requested(cx);
            cx.emit(MessageListEvent::NeedHistorySince {
                channel: self.channel.clone(),
                since,
                jump: self.jump_id,
            });
        }
        self.scroll_to_time(since, cx);
    }

    /// Jump to the first unread message in the open conversation (`Cmd+J`); nothing moves when
    /// nothing is unread.
    pub fn jump_to_unread(&mut self, cx: &mut Context<Self>) {
        self.pending_initial_unread_jump = false;
        // Nothing unread: leave a "Jump to date" that is still loading where it is.
        if self.data.read(cx).first_unread_ix.is_none() {
            return;
        }
        self.start_jump(cx);
        self.scroll_to_first_unread(true, cx);
    }

    /// One-time unread scroll when opening a conversation (`mark_read == 0`): scrolls cleanly
    /// to the first unread message without flashing or remeasuring, and disarms itself once
    /// `first_unread_ix` is present (or the channel has no unread) or if the reader has already
    /// scrolled away, so a one-row first paint that precedes the unread page does not consume the
    /// jump while subsequent background backfill refreshes never pull the reader back.
    pub fn scroll_to_unread_once(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.pending_initial_unread_jump {
            return false;
        }
        if !self.scroller.read(cx).is_following_tail() {
            self.pending_initial_unread_jump = false;
            return false;
        }
        let (is_empty, has_first_unread, last_read) = {
            let data = self.data.read(cx);
            (
                data.messages.is_empty(),
                data.first_unread_ix.is_some(),
                data.last_read.clone(),
            )
        };
        if is_empty {
            return false;
        }
        if has_first_unread {
            self.pending_initial_unread_jump = false;
            return self.scroll_to_first_unread(false, cx);
        }
        if !self.channel_has_unread(last_read.as_ref()) {
            self.pending_initial_unread_jump = false;
        }
        false
    }

    fn channel_has_unread(&self, last_read: Option<&Ts>) -> bool {
        if let Some(counts) = self.fixtures.counts.get(&self.channel) {
            if counts.is_unread() {
                return true;
            }
            if let (Some(latest), Some(read)) = (counts.latest.as_ref(), last_read)
                && latest > read
            {
                return true;
            }
        }
        self.fixtures
            .conversation(&self.channel)
            .is_some_and(|conv| {
                conv.unread_count_display
                    .or(conv.unread_count)
                    .is_some_and(|n| n > 0)
                    || conv
                        .latest
                        .as_ref()
                        .zip(last_read)
                        .is_some_and(|(latest, read)| latest.ts() > read)
            })
    }

    fn scroll_to_first_unread(&mut self, highlight: bool, cx: &mut Context<Self>) -> bool {
        // The row the "New" divider sits on: never your own message or a hidden deleted one.
        let target = {
            let data = self.data.read(cx);
            (data.first_unread_ix).map(|ix| (ix, data.messages[ix].ts.clone()))
        };
        if let Some((ix, ts)) = target {
            self.scroller
                .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
            if highlight {
                self.flash_highlight(ts, cx);
            }
            true
        } else {
            false
        }
    }

    /// Jump `jump`'s history landed (or ran out / failed): clear the loading row, scroll
    /// according to `finish`, and highlight the targeted message ONLY on [`JumpFinish::Reached`],
    /// unless a later jump replaced it. Returns `true` when a message reveal ended in
    /// [`JumpFinish::Start`] (target message unavailable in history) so the caller can toast.
    pub fn finish_jump(&mut self, jump: u64, finish: JumpFinish, cx: &mut Context<Self>) -> bool {
        if !self.is_current_jump(jump) {
            return false;
        }
        self.set_loading_jump(None, cx);
        let pending_highlight = self.pending_highlight.take();
        let pending_persistent = std::mem::take(&mut self.pending_highlight_persistent);
        let pending_jump = self.pending_jump.take();
        match finish {
            JumpFinish::Failed => false,
            JumpFinish::Start => {
                if !self.data.read(cx).messages.is_empty() {
                    self.scroller
                        .update(cx, |scroller, cx| scroller.scroll_to_item(0, cx));
                }
                pending_highlight.is_some()
            }
            JumpFinish::Reached => {
                if let Some(ts) = pending_highlight {
                    let landed = {
                        let messages = &self.data.read(cx).messages;
                        let covered = messages.first().is_some_and(|first| first.ts <= ts);
                        messages
                            .iter()
                            .position(|message| message.ts >= ts)
                            .map(|ix| {
                                (
                                    ix,
                                    messages[ix].ts.clone(),
                                    covered || messages[ix].ts == ts,
                                )
                            })
                    };
                    if let Some((ix, landed_ts, highlight)) = landed {
                        self.scroller
                            .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
                        if highlight {
                            self.apply_highlight(landed_ts, pending_persistent, cx);
                        }
                        return false;
                    }
                }
                if let Some(since) = pending_jump {
                    self.scroll_to_time(since, cx);
                }
                false
            }
        }
    }

    /// A permalink, search hit, or saved item landed on `ts`: scroll the transcript onto it
    /// and briefly highlight the row, asking the root for history first when the loaded window
    /// does not cover it.
    pub fn reveal(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        self.reveal_inner(ts, false, cx);
    }

    /// Like [`Self::reveal`], but keeps the landed target message highlighted until another reveal,
    /// conversation change, or [`Self::clear_highlight`] dismisses it (used by the Activity split
    /// panel so the target message remains visibly marked beside the feed).
    pub fn reveal_persistent(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        self.reveal_inner(ts, true, cx);
    }

    /// Clear any active or pending target-message highlight and cancel a pending jump.
    pub fn clear_highlight(&mut self, cx: &mut Context<Self>) {
        if self.pending_jump.take().is_some() {
            self.jump_id += 1;
            cx.emit(MessageListEvent::CancelJump {
                channel: self.channel.clone(),
            });
        }
        self.pending_highlight = None;
        self.pending_highlight_persistent = false;
        self.highlight_clear = gpui_kit::gpui::Task::ready(());
        if self.data.read(cx).highlighted.is_some() {
            self.data.update(cx, |data, cx| {
                data.highlighted = None;
                cx.notify();
            });
            cx.notify();
        }
    }

    fn reveal_inner(&mut self, ts: &Ts, persistent: bool, cx: &mut Context<Self>) {
        self.start_jump(cx);
        // If we are viewing a detached far-back window and `ts` lives inside the saved live tail,
        // re-attach the tail immediately so `ts` lands without a round trip.
        if self
            .detached
            .get(&self.channel)
            .and_then(|d| d.tail.first())
            .is_some_and(|tail_first| *ts >= tail_first.ts)
        {
            self.reattach_tail(cx);
        }
        let since = ts.secs().unwrap_or(0);
        let detached = self.detached.contains_key(&self.channel);
        let (target, newest) = {
            let messages = &self.data.read(cx).messages;
            let target = messages
                .iter()
                .position(|message| &message.ts >= ts)
                .map(|ix| (ix, messages[ix].ts.clone()));
            let newest = messages
                .last()
                .map(|message| (messages.len() - 1, message.ts.clone()));
            (target, newest)
        };
        match target {
            Some((ix, landed))
                if &landed == ts || self.oldest_loaded(cx).as_ref().is_none_or(|o| o <= ts) =>
            {
                self.scroller
                    .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
                self.apply_highlight(landed, persistent, cx);
            }
            None if newest.is_some() && !detached => {
                // `ts` is newer than every loaded message at the live tail; stay at the newest row
                // rather than requesting older history and snapping to row 0.
                if let Some((ix, newest_ts)) = newest {
                    self.scroller
                        .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
                    self.apply_highlight(newest_ts, persistent, cx);
                }
            }
            _ => {
                let label =
                    if detached && newest.as_ref().is_some_and(|(_, newest_ts)| ts > newest_ts) {
                        "Loading newer messages…"
                    } else if newest.is_none() {
                        "Loading messages…"
                    } else {
                        "Loading older messages…"
                    };
                self.pending_jump = Some(since);
                self.pending_highlight = Some(ts.clone());
                self.pending_highlight_persistent = persistent;
                self.set_loading_jump(Some(label), cx);
                self.mark_older_requested(cx);
                cx.emit(MessageListEvent::NeedHistorySince {
                    channel: self.channel.clone(),
                    since,
                    jump: self.jump_id,
                });
                if !detached {
                    self.scroll_to_time(since, cx);
                }
            }
        }
    }

    fn flash_highlight(&mut self, ts: Ts, cx: &mut Context<Self>) {
        self.apply_highlight(ts, false, cx);
    }

    fn apply_highlight(&mut self, ts: Ts, persistent: bool, cx: &mut Context<Self>) {
        // The highlight is a row background, so toggling it never shifts row heights and needs
        // only a repaint (no `scroller.remeasure`).
        self.data.update(cx, |data, cx| {
            data.highlighted = Some(ts.clone());
            cx.notify();
        });
        cx.notify();
        if persistent {
            self.highlight_clear = gpui_kit::gpui::Task::ready(());
            return;
        }
        self.highlight_clear = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(2500))
                .await;
            let _ = this.update(cx, |list, cx| {
                if list.data.read(cx).highlighted.as_ref() == Some(&ts) {
                    list.data.update(cx, |data, cx| {
                        data.highlighted = None;
                        cx.notify();
                    });
                    cx.notify();
                }
            });
        });
    }

    /// The oldest message of the open conversation's loaded window.
    pub fn oldest_loaded(&self, cx: &App) -> Option<Ts> {
        self.data
            .read(cx)
            .messages
            .first()
            .map(|message| message.ts.clone())
    }

    /// The newest message of the open conversation's loaded window.
    pub fn newest_loaded(&self, cx: &App) -> Option<Ts> {
        self.data
            .read(cx)
            .messages
            .last()
            .map(|message| message.ts.clone())
    }

    fn scroll_to_time(&mut self, since: i64, cx: &mut Context<Self>) {
        let ix = self
            .data
            .read(cx)
            .messages
            .iter()
            .position(|message| message.ts.secs().is_some_and(|secs| secs >= since))
            .unwrap_or(0);
        self.scroller.update(cx, |scroller, cx| {
            scroller.scroll_to_item(ix, cx);
        });
    }

    /// Mark or unmark `ts` saved (the Later list changed elsewhere).
    pub fn set_saved(&mut self, ts: &Ts, saved: bool, cx: &mut Context<Self>) {
        self.data.update(cx, |data, _| {
            if saved {
                data.saved.insert(ts.clone());
            } else {
                data.saved.remove(ts);
            }
        });
        self.refresh(cx);
    }

    pub fn replace_saved(&mut self, saved: HashSet<Ts>, cx: &mut Context<Self>) {
        self.data.update(cx, |data, _| {
            data.saved = saved;
        });
        self.refresh(cx);
    }

    /// Tint the root of the thread open beside the list (`None`: no thread is open).
    pub fn set_open_thread(&mut self, root: Option<Ts>, cx: &mut Context<Self>) {
        if self.data.read(cx).open_thread != root {
            self.data.update(cx, |data, _| data.open_thread = root);
            self.refresh(cx);
        }
    }

    /// Save (or unsave) `ts` in the open conversation, optionally with a reminder, and hand
    /// the request to the root's Later list.
    fn save_for_later(
        &mut self,
        ts: &Ts,
        saved: bool,
        due: Option<u64>,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(message) = self
            .messages
            .get(&self.channel)
            .and_then(|history| history.iter().find(|message| &message.ts == ts))
        else {
            return;
        };
        let request = SaveRequest {
            channel: self.channel.clone(),
            ts: ts.clone(),
            author: message
                .user
                .as_ref()
                .map(|user| self.fixtures.user_name(user).to_owned())
                .unwrap_or_default(),
            text: self.fixtures.preview(message),
            saved,
            due,
        };
        actions::notify(title, request.text.clone(), window, cx);
        cx.emit(MessageListEvent::Later(request));
        self.set_saved(ts, saved, cx);
    }

    /// Move the read cursor to just before `ts` so `ts` (and everything newer) is marked
    /// unread both locally (New divider above `ts`) and on Slack (`conversations.mark`).
    fn mark_unread(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        let cursor = self.data.update(cx, |data, _| {
            let before = data
                .messages
                .iter()
                .take_while(|message| &message.ts < ts)
                .last()
                .map(|message| message.ts.clone());
            let cursor = before.unwrap_or_else(|| ts_just_before(ts));
            data.last_read = Some(cursor.clone());
            data.recompute_first_unread();
            cursor
        });
        cx.emit(MessageListEvent::Changed {
            channel: self.channel.clone(),
            change: MessageChange::MarkUnread { ts: cursor },
        });
        self.refresh(cx);
    }

    /// Edit `ts` in place: the row body becomes the shared WYSIWYG edit composer, focused at
    /// the end and scrolled into view.
    fn begin_edit(&mut self, ts: &Ts, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = self.current(ts).cloned() else {
            return;
        };
        let composer = self.data.read(cx).edit_composer.clone();
        composer.update(cx, |composer, cx| {
            composer.load_message(&message, window, cx);
        });
        let row = self.data.read(cx).messages.iter().position(|m| &m.ts == ts);
        self.data
            .update(cx, |data, _| data.editing = Some(ts.clone()));
        self.refresh(cx);
        if let Some(ix) = row {
            self.scroller
                .update(cx, |scroller, cx| scroller.scroll_to_item(ix, cx));
        }
    }

    fn save_edit(&mut self, content: MessageContent, cx: &mut Context<Self>) {
        let Some(ts) = self.data.read(cx).editing.clone() else {
            return;
        };
        let me = self.fixtures.self_user.clone();
        if let Some(message) = self.current_mut(&ts) {
            actions::apply_edit(message, &me, content.clone());
            cx.emit(MessageListEvent::Changed {
                channel: self.channel.clone(),
                change: MessageChange::Edit {
                    ts: ts.clone(),
                    content,
                },
            });
        }
        self.data.update(cx, |data, _| data.editing = None);
        self.refresh(cx);
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.data.update(cx, |data, _| data.editing = None);
        self.refresh(cx);
    }

    /// Delete `ts` from the fixture store and drop its row from the virtual list.
    pub fn delete(&mut self, ts: &Ts, cx: &mut Context<Self>) {
        if let Some(history) = self.messages.get_mut(&self.channel) {
            history.retain(|message| &message.ts != ts);
        }
        cx.emit(MessageListEvent::Changed {
            channel: self.channel.clone(),
            change: MessageChange::Delete { ts: ts.clone() },
        });
        let row = self
            .data
            .read(cx)
            .messages
            .iter()
            .position(|message| &message.ts == ts);
        let history = history_of(&self.messages, &self.channel);
        let new_len = self.data.update(cx, |data, _| {
            data.messages = history;
            data.recompute_first_unread();
            data.saved.remove(ts);
            if data.editing.as_ref() == Some(ts) {
                data.editing = None;
            }
            data.messages.len()
        });
        if let Some(row) = row {
            self.scroller.update(cx, |scroller, cx| {
                scroller.splice(row..row + 1, 0, cx);
                if row < new_len {
                    scroller.remeasure_items(row..row + 1, cx);
                }
            });
        }
        cx.notify();
    }
}

/// History snapshot for a conversation: oldest first, metadata-only events dropped. The
/// snapshot shares its messages with the history cache rather than copying them.
fn history_of(
    messages: &HashMap<ChannelId, Vec<Rc<Message>>>,
    channel: &ChannelId,
) -> Vec<Rc<Message>> {
    messages
        .get(channel)
        .map(|history| {
            history
                .iter()
                .filter(|message| !message.hidden)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Whether two snapshots show the same messages; shared (pointer-equal) messages are not
/// compared field by field.
fn same_messages(shown: &[Rc<Message>], history: &[Rc<Message>]) -> bool {
    shown.len() == history.len()
        && shown
            .iter()
            .zip(history)
            .all(|(a, b)| Rc::ptr_eq(a, b) || a == b)
}

/// `fresh`, a re-read window of history (oldest first), as shared messages: a message equal to
/// its counterpart in `previous` (the same window as stored before) keeps that allocation, so
/// the transcript already showing it sees it unchanged.
fn reuse_unchanged(
    previous: Vec<Rc<Message>>,
    fresh: Vec<Message>,
) -> impl Iterator<Item = Rc<Message>> {
    let mut previous = previous.into_iter().peekable();
    fresh.into_iter().map(move |message| {
        while previous.next_if(|old| old.ts < message.ts).is_some() {}
        previous
            .next_if(|old| old.ts == message.ts && **old == message)
            .unwrap_or_else(|| Rc::new(message))
    })
}

/// One sequential virtual-list splice computed by [`diff_sorted_history`].
enum HistorySplice {
    Insert { at: usize, count: usize },
    Remove { at: usize, count: usize },
}

/// Result of diffing two timestamp-sorted visible message snapshots.
struct HistoryDiff {
    splices: Vec<HistorySplice>,
    /// Final indices in `next` whose rendered height/content may have changed (edited rows or
    /// surviving rows immediately after an insertion/removal whose grouping or divider changed).
    remeasure: Vec<usize>,
    /// Number of timestamps retained from `prev` in `next`.
    shared: usize,
}

/// Diff two timestamp-sorted visible message lists into sequential scroller splices plus final
/// indices of rows to remeasure, so insertions, deletions, and edits preserve the scroll anchor.
fn diff_sorted_history(
    prev: &[Rc<Message>],
    next: &[Rc<Message>],
    show_deleted_messages: bool,
) -> HistoryDiff {
    let is_hidden_ghost = |m: &Message| {
        !show_deleted_messages && is_deleted_ghost(m) && m.reply_count.unwrap_or(0) == 0
    };
    let advance_membership_head = |head: &mut Option<usize>, idx: usize| {
        let msg = &next[idx];
        if is_hidden_ghost(msg) {
            return;
        }
        if let Some(head_ix) = *head
            && rows::membership_run(&next[head_ix], msg)
        {
            return;
        }
        *head = rows::membership_run(msg, msg).then_some(idx);
    };

    let mut splices = Vec::new();
    let mut remeasure = Vec::new();
    let mut shared = 0usize;
    let mut prev_was_splice = false;
    let mut last_membership_head: Option<usize> = None;
    let (mut i, mut j, mut cur) = (0usize, 0usize, 0usize);
    while i < prev.len() && j < next.len() {
        match prev[i].ts.cmp(&next[j].ts) {
            std::cmp::Ordering::Equal => {
                shared += 1;
                let changed = !Rc::ptr_eq(&prev[i], &next[j]) && prev[i] != next[j];
                let was_hidden = is_hidden_ghost(&prev[i]);
                let now_hidden = is_hidden_ghost(&next[j]);
                let folded_in_next = !now_hidden
                    && last_membership_head
                        .is_some_and(|head_ix| rows::membership_run(&next[head_ix], &next[j]));
                if changed || prev_was_splice {
                    remeasure.push(cur);
                }
                let ghost_reply_flipped = (is_deleted_ghost(&prev[i])
                    || is_deleted_ghost(&next[j]))
                    && ((prev[i].reply_count.unwrap_or(0) == 0)
                        != (next[j].reply_count.unwrap_or(0) == 0));
                let triggers_next = changed
                    && (is_deleted_ghost(&prev[i]) != is_deleted_ghost(&next[j])
                        || prev[i].subtype != next[j].subtype
                        || was_hidden != now_hidden
                        || ghost_reply_flipped);
                if triggers_next && let Some(head_ix) = last_membership_head {
                    remeasure.push(head_ix);
                }
                prev_was_splice = if now_hidden || folded_in_next {
                    prev_was_splice || triggers_next
                } else {
                    triggers_next
                };
                advance_membership_head(&mut last_membership_head, j);
                i += 1;
                j += 1;
                cur += 1;
            }
            std::cmp::Ordering::Greater => {
                let start_j = j;
                while j < next.len() && next[j].ts < prev[i].ts {
                    j += 1;
                }
                let count = j - start_j;
                let prev_head = last_membership_head;
                let mut any_non_hidden = false;
                for (idx, msg) in next.iter().enumerate().take(j).skip(start_j) {
                    if !is_hidden_ghost(msg) {
                        any_non_hidden = true;
                    }
                    advance_membership_head(&mut last_membership_head, idx);
                }
                if any_non_hidden && let Some(head_ix) = prev_head {
                    remeasure.push(head_ix);
                }
                splices.push(HistorySplice::Insert { at: cur, count });
                cur += count;
                prev_was_splice = true;
            }
            std::cmp::Ordering::Less => {
                let start_i = i;
                while i < prev.len() && prev[i].ts < next[j].ts {
                    i += 1;
                }
                if let Some(head_ix) = last_membership_head
                    && prev[start_i..i].iter().any(|m| !is_hidden_ghost(m))
                {
                    remeasure.push(head_ix);
                }
                splices.push(HistorySplice::Remove {
                    at: cur,
                    count: i - start_i,
                });
                prev_was_splice = true;
            }
        }
    }
    if j < next.len() {
        if let Some(head_ix) = last_membership_head
            && next[j..]
                .iter()
                .find(|m| !is_hidden_ghost(m))
                .is_some_and(|m| rows::membership_run(&next[head_ix], m))
        {
            remeasure.push(head_ix);
        }
        splices.push(HistorySplice::Insert {
            at: cur,
            count: next.len() - j,
        });
    }
    if i < prev.len() {
        if let Some(head_ix) = last_membership_head
            && prev[i..]
                .iter()
                .find(|m| !is_hidden_ghost(m))
                .is_some_and(|m| rows::membership_run(&next[head_ix], m))
        {
            remeasure.push(head_ix);
        }
        splices.push(HistorySplice::Remove {
            at: cur,
            count: prev.len() - i,
        });
    }
    HistoryDiff {
        splices,
        remeasure,
        shared,
    }
}

/// Coalesce final row indices into sorted, non-overlapping half-open ranges within `0..len`.
fn remeasure_ranges(indices: &mut Vec<usize>, len: usize) -> Vec<std::ops::Range<usize>> {
    indices.retain(|&ix| ix < len);
    indices.sort_unstable();
    indices.dedup();
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for &ix in indices.iter() {
        if let Some(last) = ranges.last_mut()
            && last.end == ix
        {
            last.end = ix + 1;
        } else {
            ranges.push(ix..ix + 1);
        }
    }
    ranges
}

/// Merge `older` (a page of history in any order) into `history` (oldest first), inserting new
/// timestamps in order and replacing any shown row whose verified copy differs (so edits or
/// deletion tombstones replace stale raw rows while unchanged rows keep their `Rc` allocation).
/// A disjoint page that fits before one loaded message goes in with a single splice.
fn merge_older(history: &mut Vec<Rc<Message>>, mut older: Vec<Message>) {
    older.sort_by(|a, b| a.ts.cmp(&b.ts));
    older.dedup_by(|later, earlier| later.ts == earlier.ts);
    let (Some(first), Some(last)) = (older.first(), older.last()) else {
        return;
    };
    let at = history.partition_point(|shown| shown.ts < first.ts);
    if history.get(at).is_none_or(|next| last.ts < next.ts) {
        history.splice(at..at, older.into_iter().map(Rc::new));
        return;
    }
    let mut incoming = older.into_iter().peekable();
    let mut merged = Vec::with_capacity(history.len() + incoming.len());
    for shown in history.drain(..) {
        while let Some(message) = incoming.next_if(|message| message.ts < shown.ts) {
            merged.push(Rc::new(message));
        }
        if let Some(updated) = incoming.next_if(|message| message.ts == shown.ts) {
            if *shown == updated {
                merged.push(shown);
            } else {
                merged.push(Rc::new(updated));
            }
        } else {
            merged.push(shown);
        }
    }
    merged.extend(incoming.map(Rc::new));
    *history = merged;
}

/// Transparent element wrapper that queues a coalesced deferred paging check in
/// [`DispatchPhase::Capture`] on non-zero scroll events inside `bounds`.
///
/// `MessageScroller` wraps its list in `gpui_base::ScrollBounce`, which registers a Capture-phase
/// [`ScrollEvent`] listener and calls `cx.stop_propagation()`. Scheduling `cx.defer` here runs
/// right after `ScrollBounce` finishes updating `list_state` in the same event dispatch, keeping
/// `MessageList::render` free of synchronous `ListState::logical_scroll_top()` reads.
struct ScrollEdgeCheckCapture<E> {
    child: E,
    list: WeakEntity<MessageList>,
    scroller: Entity<MessageScrollerState>,
    older_check_queued: Rc<std::cell::Cell<bool>>,
    newer_check_queued: Rc<std::cell::Cell<bool>>,
}

fn capture_scroll_edges<E: IntoElement>(
    child: E,
    list: WeakEntity<MessageList>,
    scroller: Entity<MessageScrollerState>,
    older_check_queued: Rc<std::cell::Cell<bool>>,
    newer_check_queued: Rc<std::cell::Cell<bool>>,
) -> ScrollEdgeCheckCapture<E::Element> {
    ScrollEdgeCheckCapture {
        child: child.into_element(),
        list,
        scroller,
        older_check_queued,
        newer_check_queued,
    }
}

impl<E: Element> Element for ScrollEdgeCheckCapture<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<ElementId> {
        self.child.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.child.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.child.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.child
            .prepaint(id, inspector_id, bounds, request_layout, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let list = self.list.clone();
        let scroller = self.scroller.clone();
        let older_queued = self.older_check_queued.clone();
        let newer_queued = self.newer_check_queued.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Capture
                && bounds.contains(&event.position)
                && event.delta.pixel_delta(window.line_height()) != Point::default()
            {
                let need_older = !older_queued.replace(true);
                let need_newer = !newer_queued.replace(true);
                if need_older || need_newer {
                    let list = list.clone();
                    let scroller = scroller.clone();
                    let older_queued = older_queued.clone();
                    let newer_queued = newer_queued.clone();
                    cx.defer(move |cx| {
                        if need_older {
                            older_queued.set(false);
                        }
                        if need_newer {
                            newer_queued.set(false);
                        }
                        let _ = list.update(cx, |list, cx| {
                            if need_older {
                                list.request_older_near_top(&scroller, cx);
                            }
                            if need_newer {
                                list.request_newer_near_bottom(&scroller, cx);
                            }
                        });
                    });
                }
            }
        });
        self.child.paint(
            id,
            inspector_id,
            bounds,
            request_layout,
            prepaint,
            window,
            cx,
        );
    }
}

impl Render for MessageList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scroller = self.scroller.clone();
        self.rendered_range.set(None);
        let row_count = self.data.read(cx).messages.len();
        let _perf = crate::perf::RenderTimer::start("MessageList", || {
            format!("channel={} rows={row_count}", self.channel)
        });
        let data = self.data.clone();
        let this = cx.entity();
        let now = CivilTime::now();
        let background = cx.theme().background;
        let detached_new_count = self
            .detached
            .get(&self.channel)
            .map(|detached| detached.tail_new_count);
        if data.read(cx).messages.is_empty()
            && let Some(label) = data.read(cx).loading_jump
        {
            return v_flex()
                .size_full()
                .bg(background)
                .child(loading_history_row(label, cx))
                .into_any_element();
        }

        let scroller_for_rows = scroller.clone();
        let rendered_range = self.rendered_range.clone();
        let older_check_queued = self.older_check_queued.clone();
        let newer_check_queued = self.newer_check_queued.clone();
        let is_detached = detached_new_count.is_some();
        let scroller_el = MessageScroller::new("message-list", scroller, move |ix, window, cx| {
            // Block Kit text inputs need a window-created textarea before the row renders.
            let (kit, with_inputs, msg_count) = {
                let store = data.read(cx);
                let len = store.messages.len();
                if len == 0 {
                    return div().id(("transcript-empty", ix)).into_any_element();
                }
                let message = &store.messages[ix];
                let has_inputs = crate::blockkit::needs_prepare_inputs(message);
                (store.kit.clone(), has_inputs.then(|| message.clone()), len)
            };
            rendered_range.set(Some(match rendered_range.get() {
                Some((lo, hi)) => (lo.min(ix), hi.max(ix)),
                None => (ix, ix),
            }));
            if ix <= NEAR_TOP_ROWS && !older_check_queued.replace(true) {
                let this = this.clone();
                let scroller = scroller_for_rows.clone();
                let queued = older_check_queued.clone();
                cx.defer(move |cx| {
                    queued.set(false);
                    this.update(cx, |list, cx| {
                        list.request_older_near_top(&scroller, cx);
                    });
                });
            }
            if is_detached
                && ix.saturating_add(NEAR_BOTTOM_ROWS) >= msg_count
                && !newer_check_queued.replace(true)
            {
                let this = this.clone();
                let scroller = scroller_for_rows.clone();
                let queued = newer_check_queued.clone();
                cx.defer(move |cx| {
                    queued.set(false);
                    this.update(cx, |list, cx| {
                        list.request_newer_near_bottom(&scroller, cx);
                    });
                });
            }
            if let Some(message) = with_inputs {
                blockkit::prepare_inputs(&kit, &message, window, cx);
            }
            let start = std::time::Instant::now();
            let row = {
                let store = data.read(cx);
                transcript_row(store, ix, &this, &now, cx)
            };
            crate::perf::record_list_row_render(start.elapsed().as_secs_f64() * 1000.0);
            row
        })
        .jump_button(detached_new_count.is_none())
        .with_jump_button_style(StyleRefinement::default().ml_auto().mr(px(GUTTER + 8.)))
        .with_jump_button_renderer(|button| {
            button.debug_selector(|| "message-list-jump-to-latest".into())
        })
        .with_jump_button_transition(std::time::Duration::ZERO)
        // Rows carry their own gap (see `ROW_GAP`), so a row that shows nothing takes no space;
        // this replaces the scroller's default 32px row padding.
        .with_row_style(
            StyleRefinement::default()
                .pb(px(0.))
                .pl(px(GUTTER))
                .pr(px(GUTTER)),
        )
        .with_bottom_fade(background);

        let scroller_el = capture_scroll_edges(
            scroller_el,
            cx.entity().downgrade(),
            self.scroller.clone(),
            self.older_check_queued.clone(),
            self.newer_check_queued.clone(),
        );
        let scroller_el = crate::perf::capture_scroll_activity(scroller_el);

        if let Some(new_count) = detached_new_count {
            v_flex()
                .size_full()
                .min_h_0()
                .child(div().flex_1().min_h_0().child(scroller_el))
                .child(detached_jump_recent_bar(
                    new_count,
                    cx.entity().downgrade(),
                    cx,
                ))
                .into_any_element()
        } else {
            scroller_el.into_any_element()
        }
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use gpui_kit::base::Root;
    use gpui_kit::gpui::TestAppContext;

    #[gpui_kit::gpui::test]
    fn thread_broadcast_copy_link_and_forward_emit_thread_permalink(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let domain = fixtures
            .own_team()
            .map(|t| t.domain.as_str())
            .filter(|d| !d.is_empty())
            .unwrap_or("app")
            .to_owned();
        let channel = ChannelId::from("C0GENERAL");
        let root_ts = Ts::from("1700000000.000100");
        let broadcast_ts = Ts::from("1700000100.000200");
        let plain_ts = Ts::from("1700000200.000300");

        let forwarded: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let forwarded_sub = forwarded.clone();
        let slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));

        let (_root, vcx) = cx.add_window_view({
            let fixtures = fixtures.clone();
            let channel = channel.clone();
            let slot = slot.clone();
            move |window, cx| {
                let list = MessageList::new(fixtures, channel, window, cx);
                cx.subscribe(&list, move |_, _, event: &MessageListEvent, _| {
                    if let MessageListEvent::Forward(url) = event {
                        forwarded_sub.borrow_mut().push(url.clone());
                    }
                })
                .detach();
                *slot.borrow_mut() = Some(list.clone());
                Root::new(list, window, cx)
            }
        });
        let list = slot.borrow().clone().expect("MessageList must mount");

        let root_msg = Message {
            ts: root_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            user: Some(UserId::from("U0ALICE")),
            text: "thread root".into(),
            reply_count: Some(1),
            ..Default::default()
        };
        let broadcast_msg = Message {
            ts: broadcast_ts.clone(),
            thread_ts: Some(root_ts.clone()),
            subtype: Some(MessageSubtype::ThreadBroadcast),
            root: Some(Box::new(root_msg.clone())),
            user: Some(UserId::from("U0ALICE")),
            text: "also sent to channel".into(),
            ..Default::default()
        };
        let plain_msg = Message {
            ts: plain_ts.clone(),
            user: Some(UserId::from("U0ALICE")),
            text: "normal message".into(),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history(
                    channel.clone(),
                    vec![root_msg, broadcast_msg, plain_msg],
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let expected_broadcast = format!(
            "https://{domain}.slack.com/archives/{channel}/p1700000100000200?thread_ts={root_ts}&cid={channel}"
        );
        let expected_root =
            format!("https://{domain}.slack.com/archives/{channel}/p1700000000000100");
        let expected_plain =
            format!("https://{domain}.slack.com/archives/{channel}/p1700000200000300");

        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.run_action(&broadcast_ts, MessageAction::CopyLink, window, cx);
            });
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(expected_broadcast.as_str()),
                "CopyLink on ThreadBroadcast must emit thread_permalink with thread_ts & cid"
            );
            list.update(cx, |list, cx| {
                list.run_action(&broadcast_ts, MessageAction::Forward, window, cx);
                list.run_action(&root_ts, MessageAction::CopyLink, window, cx);
            });
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(expected_root.as_str()),
                "CopyLink on thread root must emit plain channel permalink"
            );
            list.update(cx, |list, cx| {
                list.run_action(&root_ts, MessageAction::Forward, window, cx);
                list.run_action(&plain_ts, MessageAction::Forward, window, cx);
            });
        });

        assert_eq!(
            *forwarded.borrow(),
            vec![expected_broadcast, expected_root, expected_plain]
        );
    }

    #[gpui_kit::gpui::test]
    fn delete_and_dismiss_ephemeral_remeasure_surviving_successor_row(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let channel = ChannelId::from("C0GENERAL");
        let slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));
        let (_root, vcx) = cx.add_window_view({
            let fixtures = fixtures.clone();
            let channel = channel.clone();
            let slot = slot.clone();
            move |window, cx| {
                let list = MessageList::new(fixtures, channel, window, cx);
                *slot.borrow_mut() = Some(list.clone());
                Root::new(list, window, cx)
            }
        });
        let list = slot.borrow().clone().expect("MessageList must mount");

        // Three messages: row 0 (`t0`) + grouped successor row 1 (`t1`, same author 10s later) +
        // next-day row 2 (`t2`) whose `day-` divider sits at the very top of row 2.
        let t0 = Ts::from("1700000000.000100");
        let t1 = Ts::from("1700000010.000100");
        let t2 = Ts::from("1700100000.000100");
        let mk_group_msgs = || {
            vec![
                Message {
                    ts: t0.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: "first message in group".into(),
                    ..Default::default()
                },
                Message {
                    ts: t1.clone(),
                    user: Some(UserId::from("U0ALICE")),
                    text: "grouped successor that becomes head".into(),
                    reply_count: Some(1),
                    ..Default::default()
                },
                Message {
                    ts: t2.clone(),
                    user: Some(UserId::from("U0BOB")),
                    text: "next day message".into(),
                    ..Default::default()
                },
            ]
        };

        // 1. Delete head row 0 -> surviving successor row 0 (`t1`) gains date divider + author
        //    header and must be remeasured so it never overlaps `t2`'s date divider.
        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history(channel.clone(), mk_group_msgs(), cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            list.update(cx, |list, cx| {
                list.delete(&t0, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let day_1 = vcx
            .debug_bounds("day-1700000010.000100")
            .expect("successor must gain day divider after head deletion");
        let replies_1 = vcx
            .debug_bounds("replies-1700000010.000100")
            .expect("successor reply bar must paint");
        let day_2 = vcx
            .debug_bounds("day-1700100000.000100")
            .expect("following row day divider must paint");
        assert!(day_1.top() < replies_1.top());
        assert!(
            day_2.top() >= replies_1.bottom(),
            "deleting row 0 must remeasure surviving successor so it does not overlap row 1 \
             (replies_1.bottom={:?}, day_2.top={:?})",
            replies_1.bottom(),
            day_2.top()
        );

        // Deleting the final row (`row == new_len`) must not panic or pass an out-of-bounds range.
        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.delete(&t2, cx);
            });
            let _ = window.draw(cx);
            assert_eq!(list.read(cx).data.read(cx).messages.len(), 1);
        });

        // 2. DismissEphemeral on head row 0 -> surviving successor row 0 (`t1`) gains date divider
        //    and author header and must be remeasured cleanly without overlapping `t2`.
        let mut eph_msgs = mk_group_msgs();
        eph_msgs[0].is_ephemeral = true;
        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history(channel.clone(), eph_msgs, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            list.update(cx, |list, cx| {
                list.run_action(&t0, MessageAction::DismissEphemeral, window, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let replies_1_eph = vcx
            .debug_bounds("replies-1700000010.000100")
            .expect("successor reply bar must paint after ephemeral dismissal");
        let day_2_eph = vcx
            .debug_bounds("day-1700100000.000100")
            .expect("following row day divider must paint after ephemeral dismissal");
        assert!(
            day_2_eph.top() >= replies_1_eph.bottom(),
            "DismissEphemeral on row 0 must remeasure surviving successor without overlap \
             (replies_1.bottom={:?}, day_2.top={:?})",
            replies_1_eph.bottom(),
            day_2_eph.top()
        );
    }

    #[gpui_kit::gpui::test]
    fn scroll_activity_fires_in_capture_phase_before_scroll_bounce(cx: &mut TestAppContext) {
        use gpui::{ScrollDelta, TouchPhase, point};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let channel = ChannelId::from("C0GENERAL");
        let slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));
        let (_root, vcx) = cx.add_window_view({
            let channel = channel.clone();
            let slot = slot.clone();
            move |window, cx| {
                let list = MessageList::new(fixtures, channel, window, cx);
                *slot.borrow_mut() = Some(list.clone());
                Root::new(list, window, cx)
            }
        });
        let list = slot.borrow().clone().expect("MessageList must mount");

        // Populate enough rows to exceed the viewport height so `ScrollBounce` computes
        // `max_scroll_extent > 0` and actually calls `cx.stop_propagation()` in Capture phase.
        let messages: Vec<Message> = (0..40)
            .map(|ix| Message {
                ts: Ts::from(format!("170000{:04}.000100", ix * 10)),
                user: Some(UserId::from(if ix % 2 == 0 { "U0ALICE" } else { "U0BOB" })),
                text: format!("scrollable message {ix}"),
                ..Default::default()
            })
            .collect();

        let middle = vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history(channel.clone(), messages, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let size = window.viewport_size();
            point(size.width / 2., size.height / 2.)
        });

        crate::perf::reset_for_test();
        assert!(
            !crate::perf::is_actively_scrolling(),
            "perf scroll state must start idle after reset"
        );

        // 1. Non-zero scroll inside `MessageList` must record scroll activity even though
        //    `ScrollBounce` handles the event in `DispatchPhase::Capture` and stops propagation.
        vcx.simulate_event(ScrollEvent {
            position: middle,
            delta: ScrollDelta::Pixels(point(px(0.), px(120.))),
            touch_phase: TouchPhase::Moved,
            ..Default::default()
        });
        assert!(
            crate::perf::is_actively_scrolling(),
            "capture-phase scroll listener must record activity before ScrollBounce stops propagation"
        );
        assert!(
            !vcx.read(|cx| list.read(cx).scroller.read(cx).is_following_tail()),
            "ScrollBounce must still receive and apply the scroll event"
        );

        // 2. Zero-delta momentum-end events must not falsely mark the window as actively scrolling.
        crate::perf::reset_for_test();
        vcx.simulate_event(ScrollEvent {
            position: middle,
            delta: ScrollDelta::Pixels(Point::default()),
            touch_phase: TouchPhase::Ended,
            ..Default::default()
        });
        assert!(
            !crate::perf::is_actively_scrolling(),
            "zero-delta TouchPhase::Ended scroll event must not record scroll activity"
        );

        // 3. Scroll events outside the `MessageList` bounds must not trigger its capture listener.
        crate::perf::reset_for_test();
        vcx.simulate_event(ScrollEvent {
            position: point(px(-10.), px(-10.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(120.))),
            touch_phase: TouchPhase::Moved,
            ..Default::default()
        });
        assert!(
            !crate::perf::is_actively_scrolling(),
            "scroll outside MessageList bounds must not record scroll activity"
        );

        crate::perf::reset_for_test();
    }

    #[gpui_kit::gpui::test]
    fn jump_to_latest_button_aligns_bottom_right_away_from_center(cx: &mut TestAppContext) {
        use gpui::Modifiers;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fixtures = Arc::new(crate::fixtures::load());
        let channel = ChannelId::from("C0GENERAL");
        let slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));
        let (_root, vcx) = cx.add_window_view({
            let channel = channel.clone();
            let slot = slot.clone();
            move |window, cx| {
                let list = MessageList::new(fixtures, channel, window, cx);
                *slot.borrow_mut() = Some(list.clone());
                Root::new(list, window, cx)
            }
        });
        let list = slot.borrow().clone().expect("MessageList must mount");

        // Span multiple days with enough rows to overflow the viewport so both date-divider
        // pills and the floating jump-to-latest button are exercised.
        let messages: Vec<Message> = (0..40)
            .map(|ix| Message {
                ts: Ts::from(format!("{}.000100", 1_700_000_000u64 + ix * 43_200)),
                user: Some(UserId::from(if ix % 2 == 0 { "U0ALICE" } else { "U0BOB" })),
                text: format!("history message {ix}"),
                ..Default::default()
            })
            .collect();

        let viewport = vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history(channel.clone(), messages, cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            window.viewport_size()
        });

        // At the live tail, the jump-to-latest button is hidden.
        assert!(
            vcx.debug_bounds("message-list-jump-to-latest").is_none(),
            "jump-to-latest button must stay hidden while following the tail"
        );

        // Scroll away from the tail: with Duration::ZERO transition, the button snaps visible
        // immediately on the bottom-right, clear of the horizontal center where date-divider
        // pills sit and inset from the right edge to clear the scrollbar.
        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.scroller.update(cx, |scroller, cx| {
                    scroller.scroll_to_item(0, cx);
                });
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });

        let btn = vcx
            .debug_bounds("message-list-jump-to-latest")
            .expect("jump-to-latest button must render immediately when scrolled up");
        let center_x = viewport.width / 2.;
        assert!(
            btn.left() > center_x,
            "jump-to-latest button must sit right of horizontal center to avoid overlapping \
             date-divider pills (btn.left={:?}, center_x={:?})",
            btn.left(),
            center_x
        );
        let right_margin = viewport.width - btn.right();
        let expected_margin = px(GUTTER + 8.);
        assert!(
            right_margin >= expected_margin - px(1.) && right_margin <= expected_margin + px(4.),
            "jump-to-latest button must keep right margin {:?} for the scrollbar (got {:?})",
            expected_margin,
            right_margin
        );
        assert!(
            btn.bottom() <= viewport.height,
            "jump-to-latest button must stay inside viewport vertically (btn.bottom={:?}, height={:?})",
            btn.bottom(),
            viewport.height
        );

        // Clicking the button returns to following the tail and hides it immediately.
        vcx.simulate_click(btn.center(), Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.read(|cx| list.read(cx).scroller.read(cx).is_following_tail()),
            "clicking jump-to-latest button must resume tail following"
        );
        assert!(
            vcx.debug_bounds("message-list-jump-to-latest").is_none(),
            "jump-to-latest button must hide immediately upon returning to the tail"
        );
    }

    #[gpui::test]
    async fn devin_table_message_list_scroll_stays_virtualized_cached_and_silent(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Modifiers, ScrollDelta, TouchPhase, point};
        use slackless_core::types::Block;

        struct SelectionPaneListHost {
            pane: SelectionPaneId,
            list: Entity<MessageList>,
        }

        impl Render for SelectionPaneListHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                with_selection_pane(
                    self.pane,
                    div()
                        .w(px(900.))
                        .h(px(400.))
                        .overflow_hidden()
                        .child(self.list.clone()),
                )
            }
        }

        struct ScrollBudgetResetGuard;
        impl Drop for ScrollBudgetResetGuard {
            fn drop(&mut self) {
                crate::perf::reset_for_test();
                crate::blockkit::clear_virtual_table_height_cache();
                crate::blockkit::reset_virtual_table_telemetry();
                crate::blockkit::reset_table_parse_misses_for_test();
                BodyCache::reset_stats_for_test();
                selectable::reset_eager_update_runs_for_test();
            }
        }
        let _reset_guard = ScrollBudgetResetGuard;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        crate::perf::reset_for_test();
        crate::blockkit::clear_virtual_table_height_cache();
        crate::blockkit::reset_virtual_table_telemetry();
        crate::blockkit::reset_table_parse_misses_for_test();
        BodyCache::reset_stats_for_test();
        selectable::reset_eager_update_runs_for_test();

        let fixtures = Arc::new(crate::fixtures::load());
        let channel = ChannelId::from("C0GENERAL");
        let slot: Rc<RefCell<Option<Entity<MessageList>>>> = Rc::new(RefCell::new(None));
        let (_root, vcx) = cx.add_window_view({
            let channel = channel.clone();
            let slot = slot.clone();
            move |window, cx| {
                let list = MessageList::new(fixtures, channel, window, cx);
                *slot.borrow_mut() = Some(list.clone());
                let host = cx.new(|_| SelectionPaneListHost {
                    pane: SelectionPaneId::new(),
                    list,
                });
                Root::new(host, window, cx)
            }
        });
        let list = slot.borrow().clone().expect("MessageList must mount");

        // 18 messages spanning 3 calendar days (ensuring `date_divider` renders), including a
        // 44-row Devin Block Kit table (index 12) and a fenced code block (index 13).
        let mut messages: Vec<Message> = Vec::with_capacity(18);
        for ix in 0..10u64 {
            messages.push(Message {
                ts: Ts::from(format!("{}.000100", 1_700_000_000 + ix * 600)),
                user: Some(UserId::from(if ix % 2 == 0 { "U0ALICE" } else { "U0BOB" })),
                text: format!("Day 0 message {ix}"),
                ..Default::default()
            });
        }
        messages.push(Message {
            ts: Ts::from("1700090000.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: "Day 1 status summary".into(),
            ..Default::default()
        });
        messages.push(Message {
            ts: Ts::from("1700090600.000100"),
            user: Some(UserId::from("U0BOB")),
            text: "Pre-table rollout note".into(),
            ..Default::default()
        });
        messages.push(Message {
            ts: Ts::from("1700091200.000100"),
            user: Some(UserId::from("U0ALICE")),
            blocks: vec![Block::Unknown {
                r#type: "table".to_owned(),
                raw: crate::blockkit::build_devin_table_json(44),
            }],
            ..Default::default()
        });
        messages.push(Message {
            ts: Ts::from("1700091800.000100"),
            user: Some(UserId::from("U0BOB")),
            text: "```rust\nfn scroll_budget() -> usize { 16 }\n```".into(),
            ..Default::default()
        });
        for (offset, secs) in [1_700_092_400u64, 1_700_093_000, 1_700_093_600]
            .into_iter()
            .enumerate()
        {
            messages.push(Message {
                ts: Ts::from(format!("{secs}.000100")),
                user: Some(UserId::from(if offset % 2 == 0 {
                    "U0ALICE"
                } else {
                    "U0BOB"
                })),
                text: format!("Post-code follow-up {offset}"),
                ..Default::default()
            });
        }
        messages.push(Message {
            ts: Ts::from("1700180000.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: "Latest day 2 message".into(),
            ..Default::default()
        });

        // Warm up `BodyCache`, `TABLE_BLOCK_CACHE`, and `VIRTUAL_TABLE_HEIGHT_CACHE` across the
        // transcript, then settle at the live tail with 2 draws.
        vcx.update(|window, cx| {
            list.update(cx, |list, cx| {
                list.set_history(channel, messages, cx);
                list.scroll_to_item_for_test(0, cx);
            });
            let _ = window.draw(cx);
            list.update(cx, |list, cx| {
                list.show_latest(cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        // GPUI 0.3.0 does not expose `Window::painted_shadows()`; verify the Day 2 `date_divider`
        // rendered cleanly at the tail.
        assert!(
            vcx.debug_bounds("day-1700180000.000100").is_some(),
            "date_divider must render for multi-day transcript"
        );

        let notifies = Rc::new(std::cell::Cell::new(0usize));
        let notifies_sub = notifies.clone();
        vcx.update(|_, cx| {
            cx.observe(&list, move |_, _| {
                notifies_sub.set(notifies_sub.get() + 1);
            })
            .detach();
        });

        crate::perf::reset_for_test();
        crate::blockkit::reset_virtual_table_telemetry();
        crate::blockkit::reset_table_parse_misses_for_test();
        BodyCache::reset_stats_for_test();
        selectable::reset_eager_update_runs_for_test();

        let middle = point(px(450.), px(200.));
        let mut saw_table_frames = 0usize;

        for step in 0..7usize {
            crate::blockkit::reset_virtual_table_telemetry();
            vcx.simulate_event(ScrollEvent {
                position: middle,
                delta: ScrollDelta::Pixels(point(px(0.), px(140.))),
                touch_phase: TouchPhase::Moved,
                ..Default::default()
            });
            assert!(
                crate::perf::is_actively_scrolling(),
                "frame {step}: non-zero ScrollEvent must keep perf::is_actively_scrolling() active"
            );
            let pending_runs = vcx.update(|window, cx| {
                // Reset immediately before the single explicit draw so `simulate_event`'s
                // internal redraw does not double-count `prepainted_rows`.
                crate::blockkit::reset_virtual_table_telemetry();
                let _ = window.draw(cx);
                selectable::pending_pane_run_count_for_test(window, cx)
            });
            assert!(
                pending_runs > 0,
                "frame {step}: idle selection pane must stage pending runs lazily during scroll"
            );

            let snap = crate::blockkit::virtual_table_telemetry_snapshot();
            assert_eq!(
                snap.measured_rows, 0,
                "frame {step}: steady-state scroll must never re-measure virtual table rows"
            );
            if !snap.prepainted_rows.is_empty() {
                saw_table_frames += 1;
                assert!(
                    snap.prepainted_rows.len() <= 20,
                    "frame {step}: virtualized 44-row table must prepaint <= 20 visible rows, got {}",
                    snap.prepainted_rows.len()
                );
                assert_eq!(
                    snap.painted_rows,
                    snap.prepainted_rows.len(),
                    "frame {step}: painted row count must match prepainted row count"
                );
            }

            if step == 0 {
                // Mid-scroll pointer movement onto CopyCode and onto a message row must suppress
                // both `code-tooltip-Copy` and `HoverOverlay` with zero `MessageList` notifies.
                let copy_bounds = vcx
                    .debug_bounds("copy-code-1700091800.000100-t0-0")
                    .expect("fenced code block Copy button must be visible on first scroll frame");
                assert!(
                    copy_bounds.center().y > px(0.) && copy_bounds.center().y < px(400.),
                    "Copy button must lie inside the 400px viewport, got {:?}",
                    copy_bounds.center()
                );
                vcx.simulate_mouse_move(copy_bounds.center(), None, Modifiers::default());
                vcx.run_until_parked();
                vcx.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                assert!(
                    vcx.debug_bounds("code-tooltip-Copy").is_none(),
                    "mid-scroll hover over CopyCode must not reveal code-tooltip-Copy"
                );
                assert!(
                    vcx.read(|cx| list.read(cx).focused(cx)).is_none(),
                    "mid-scroll hover over CopyCode must not activate HoverOverlay"
                );

                vcx.simulate_mouse_move(point(px(120.), px(120.)), None, Modifiers::default());
                vcx.run_until_parked();
                vcx.update(|window, cx| {
                    let _ = window.draw(cx);
                });
                assert!(
                    vcx.read(|cx| list.read(cx).focused(cx)).is_none(),
                    "mid-scroll hover over a message row must not reveal HoverOverlay"
                );
                // Reset notify baseline after the step-0 tail-leave + explicit mouse moves so
                // steps 1..7 assert strictly bounded scroll-only notifies (<= 1 per scroll tick).
                notifies.set(0);
            }
        }

        assert!(
            saw_table_frames >= 2,
            "scroll sweep must intersect the 44-row Devin table on >= 2 frames, saw {saw_table_frames}"
        );
        assert_eq!(
            selectable::eager_update_runs_for_test(),
            0,
            "scrolling with no active selection inside a selection pane must run 0 eager update_runs"
        );
        let (body_cache_hits, body_cache_misses) = BodyCache::stats_for_test();
        assert_eq!(
            body_cache_misses, 0,
            "warm scroll sweep must incur 0 BodyCache misses"
        );
        assert!(
            body_cache_hits > 0,
            "warm scroll sweep must serve message bodies from BodyCache"
        );
        assert_eq!(
            crate::blockkit::table_parse_misses_for_test(),
            0,
            "warm scroll sweep must incur 0 TABLE_BLOCK_CACHE parse misses"
        );
        assert!(
            notifies.get() <= 6,
            "6 mid-list scroll ticks must emit at most 1 MessageList notify per tick (ScrollBounce), got {}",
            notifies.get()
        );
    }
}
