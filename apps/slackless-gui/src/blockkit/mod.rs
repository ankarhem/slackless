//! Block Kit rendering: the app-authored blocks a client must display, and legacy
//! attachments.
//!
//! `slackless_types` models only `rich_text` (rendered by `messages.rs`); every other block
//! arrives as `Block::Unknown { r#type, raw }` with its JSON preserved, which this module
//! renders: `section` (text, `fields`, `accessory`), `divider`, `image`, `context`, `header`,
//! `actions`, and `input`. Interactive elements are real gpui-kit widgets: `Button`s (primary /
//! danger / link styles), dropdown menus for `static_select` / `users_select` /
//! `conversations_select` / `overflow` / `datepicker` / `timepicker`, `Checkbox` and `Radio`
//! groups, and `Textarea`s for text inputs. An interaction updates the local
//! [`BlockKitState`] (selection, checks, drafts); a button press in live mode goes to the app
//! that posted the message (`blocks.actions`, see [`BlockDispatch`]), and fixture mode logs it
//! to stderr with a toast.
//!
//! Legacy attachments render Slack's way: a color bar (hex or `good`/`warning`/`danger`)
//! beside pretext, author, linked title, mrkdwn text, short/long fields, nested blocks, an
//! image and the footer line.
//!
//! Design tokens: colors via `cx.theme()`; text via the shared mrkdwn renderer in
//! `messages.rs`; images through [`Fixtures::block_images`] (live mode: cookie-authenticated
//! downloads), a framed placeholder otherwise.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::Radio;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, Size, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Div, Entity, FontWeight, Hsla, ImageSource,
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, img, px,
};
use slackless_core::api::ActionContainer;
use slackless_core::domain::mrkdwn::unescape_mrkdwn;
use slackless_core::types::{
    Attachment, Block, BotId, ChannelId, ConversationKind, Message, RichTextBlock, TeamId, Ts,
    UserId,
};

use crate::actions;
use crate::avatars;
use crate::emoji;
use crate::fixtures::Fixtures;
use crate::image_viewer::ImageOrigin;
use crate::messages::{self, LinkHandler, LinkTarget, THEME_ORDER_STRIDE};

/// Re-export workspace `serde_json` for Block Kit modules and callers that import it from here.
pub(crate) use ::serde_json;
pub(crate) type Json = serde_json::Value;

/// Text input state for Block Kit `input` elements: single-line fields use [`InputState`]
/// (so `Enter` never inserts a newline), while multiline and `rich_text_input` fields use
/// [`TextareaState`].
#[derive(Clone)]
pub(super) enum BlockInputState {
    Single(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl BlockInputState {
    pub(super) fn value(&self, cx: &App) -> SharedString {
        match self {
            Self::Single(st) => st.read(cx).value(),
            Self::Multi(st) => st.read(cx).value(),
        }
    }

    pub(super) fn render_box(&self, cx: &App) -> Div {
        match self {
            Self::Single(st) => crate::ui::forms::single_line_input_box(st, cx),
            Self::Multi(st) => crate::preferences::text_input_box(st, true, cx),
        }
    }
}

/// Local state of interactive Block Kit controls, keyed by [`control_key`].
#[derive(Default)]
pub struct BlockKitState {
    /// Chosen option value of selects, radio groups and date/time pickers.
    choices: HashMap<String, String>,
    /// Checked option values of checkbox groups (absent: the block's `initial_options`).
    checked: HashMap<String, HashSet<String>>,
    /// Drafts of text inputs; created on first render because inputs need the window.
    inputs: HashMap<String, BlockInputState>,
    /// Attachments whose long text the user expanded ("Show more"), by message and index.
    expanded: HashSet<String>,
    /// Image blocks the user collapsed with their title's caret, by message and block.
    collapsed: HashSet<String>,
    /// Link unfurl cards the user dismissed locally, by message ts and attachment index.
    dismissed_unfurls: HashSet<String>,
    /// Datepicker keys whose monthly calendar grid is currently expanded (`F-COLLAB-745`).
    open_calendars: HashSet<String>,
    /// Currently browsed month (its first day) per datepicker key.
    calendar_months: HashMap<String, jiff::civil::Date>,
    /// Live option suggestions fetched via `blocks.suggestions` for `external_select` (`F-COLLAB-786`).
    suggestions: HashMap<String, Vec<(String, String)>>,
    /// Single-line query inputs for `external_select` / `multi_external_select` elements.
    suggestion_queries: HashMap<String, Entity<InputState>>,
    /// Keys currently waiting on an in-flight `blocks.suggestions` request.
    suggestions_loading: HashSet<String>,
    /// Monotonic per-control sequence number for `blocks.suggestions` requests so stale
    /// out-of-order responses never overwrite newer queries.
    suggestion_seq: HashMap<String, u64>,
    /// Most recent in-flight query string per `external_select` control key for deduping.
    suggestion_last_query: HashMap<String, String>,
    /// Inline validation errors keyed by `block_id` (`views.submit` `response_action: "errors"`
    /// and local required/typed field checks, `F-COLLAB-612`).
    block_errors: HashMap<String, String>,
    /// Hydrated third-party `calls.info` payloads keyed by `call_id` (`F-COLLAB-087`).
    hydrated_calls: HashMap<String, slackless_core::api::CallInfo>,
    /// Locally chosen file paths for `file_input` elements in modals (`F-COLLAB-751`).
    files: HashMap<String, Vec<String>>,
}

impl BlockKitState {
    /// Start a sequenced `blocks.suggestions` request for `base_key` with `query`.
    /// Returns `None` if an identical query is already in flight for `base_key`, avoiding
    /// duplicate rapid clicks while still allowing a newer query to supersede a slow request.
    pub fn begin_suggestion_request(&mut self, base_key: &str, query: &str) -> Option<String> {
        if self.suggestions_loading.contains(base_key)
            && self
                .suggestion_last_query
                .get(base_key)
                .is_some_and(|prev| prev == query)
        {
            return None;
        }
        let next = self
            .suggestion_seq
            .get(base_key)
            .copied()
            .unwrap_or(0)
            .wrapping_add(1);
        self.suggestion_seq.insert(base_key.to_owned(), next);
        self.suggestion_last_query
            .insert(base_key.to_owned(), query.to_owned());
        self.suggestions_loading.insert(base_key.to_owned());
        Some(format!("{base_key}#seq={next}"))
    }

    /// Store dynamically loaded `blocks.suggestions` options for `key`.
    /// When `key` carries a `#seq=N` suffix from [`Self::begin_suggestion_request`], stale
    /// out-of-order responses whose sequence number does not match the latest request are dropped.
    pub fn set_suggestions(&mut self, key: String, options: Vec<(String, String)>) {
        let (base_key, seq) = match key.rsplit_once("#seq=") {
            Some((base, raw_seq)) => match raw_seq.parse::<u64>() {
                Ok(n) => (base.to_owned(), Some(n)),
                Err(_) => (key, None),
            },
            None => (key, None),
        };
        if let Some(seq) = seq
            && self.suggestion_seq.get(&base_key).copied() != Some(seq)
        {
            return;
        }
        self.suggestions_loading.remove(&base_key);
        self.suggestion_last_query.remove(&base_key);
        self.suggestions.insert(base_key, options);
    }

    /// Replace all inline `block_id -> error` validation messages (e.g. from `views.submit`).
    pub fn set_block_errors(&mut self, errors: HashMap<String, String>) {
        self.block_errors = errors;
    }

    /// Clear the inline validation error for `block_id` once the user edits that input.
    pub fn clear_block_error(&mut self, block_id: &str) {
        self.block_errors.remove(block_id);
    }

    /// Current inline validation error for `block_id`, if any.
    pub fn block_error(&self, block_id: &str) -> Option<&str> {
        self.block_errors.get(block_id).map(String::as_str)
    }

    /// Cache a hydrated `calls.info` payload for live `call` block updates (`F-COLLAB-087`).
    pub fn set_call_info(&mut self, call_id: String, info: slackless_core::api::CallInfo) {
        self.hydrated_calls.insert(call_id, info);
    }

    /// Look up hydrated `calls.info` metadata for `call_id`.
    pub fn call_info(&self, call_id: &str) -> Option<&slackless_core::api::CallInfo> {
        self.hydrated_calls.get(call_id)
    }
}

/// Legacy attachment target carried when an `external` legacy select queries
/// `chat.attachmentSuggestion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySuggestTarget {
    pub attachment_id: String,
    pub callback_id: String,
}

/// Request payload emitted when an `external_select` / `multi_external_select` queries
/// `blocks.suggestions`, or a legacy `data_source: "external"` attachment select queries
/// `chat.attachmentSuggestion`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestRequest {
    pub key: String,
    pub action_id: String,
    pub block_id: String,
    pub value: String,
    pub attachment: Option<i64>,
    pub legacy_attachment: Option<LegacySuggestTarget>,
}

/// Callback invoked when an `external_select` needs live options from `blocks.suggestions`.
pub type SuggestHandler = std::rc::Rc<dyn Fn(SuggestRequest, &mut App)>;

/// Request to inspect a workflow trigger's details (`workflows.triggers.info`, `F-COLLAB-432`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowDetailsRequest {
    pub trigger_id: Option<String>,
    pub url: Option<String>,
    pub title: String,
}

/// Callback invoked when a user asks to view workflow details from a workflow button or chip.
pub type WorkflowDetailsHandler =
    std::rc::Rc<dyn Fn(WorkflowDetailsRequest, &mut Window, &mut App)>;

/// Callback invoked when a user asks to refresh a `call` block via `calls.info`.
pub type CallRefreshHandler = std::rc::Rc<dyn Fn(String, &mut App)>;

/// What one message's blocks render with.
pub struct KitCx<'a> {
    pub fixtures: &'a Arc<Fixtures>,
    /// Interactive state; `None` renders controls from the payload's initial values only.
    pub kit: Option<&'a Entity<BlockKitState>>,
    pub ts: &'a Ts,
    /// Routing for this message's text links; with a handler the text is also selectable
    /// (see [`crate::messages`]).
    pub links: Option<LinkHandler>,
    /// The click handler opening the image viewer (the transcript provides it; static
    /// cards render their images without it).
    pub image_open: Option<crate::image_viewer::ImageClick>,
    /// Where this message's button presses go (the transcript's and thread panel's message
    /// actions); without it a press is only logged.
    pub on_action: Option<actions::ActionHandler>,
    /// Optional callback for fetching `external_select` options (`blocks.suggestions`).
    pub on_suggest: Option<SuggestHandler>,
    /// Optional callback for opening the Workflow Details dialog (`workflows.triggers.info`).
    pub on_workflow_details: Option<WorkflowDetailsHandler>,
    /// Optional callback for hydrating a `call` block via `calls.info`.
    pub on_call_refresh: Option<CallRefreshHandler>,
    /// The legacy attachment these blocks sit in, by its `id` (a button's container names it).
    attachment: Option<i64>,
    /// Base selection document order for the root message (`messages::message_order(ts)`),
    /// preserved across [`Self::nested`] calls even when a nested `ts` carries a suffix.
    order_base: u64,
    /// The next selection-order offset handed to a text theme (see [`messages::mrkdwn`]),
    /// shared across [`Self::nested`] contexts so body, table cells, and attachments claim
    /// strictly increasing, non-colliding document order slices.
    order: Rc<std::cell::Cell<u64>>,
    /// Keys handed to inline text renderers, so their element ids stay unique across the
    /// blocks and attachments of one message (GPUI keys a11y nodes by id alone).
    keys: std::cell::Cell<usize>,
}

impl<'a> KitCx<'a> {
    pub fn new(
        fixtures: &'a Arc<Fixtures>,
        kit: Option<&'a Entity<BlockKitState>>,
        ts: &'a Ts,
    ) -> Self {
        Self {
            fixtures,
            kit,
            ts,
            links: None,
            image_open: None,
            on_action: None,
            on_suggest: None,
            on_workflow_details: None,
            on_call_refresh: None,
            attachment: None,
            order_base: messages::message_order(ts),
            order: Rc::new(std::cell::Cell::new(0)),
            keys: std::cell::Cell::new(0),
        }
    }

    /// Routes this message's button presses through `on_action`, as
    /// [`MessageAction::BlockAction`](actions::MessageAction::BlockAction).
    pub fn dispatching_actions(mut self, on_action: actions::ActionHandler) -> Self {
        self.on_action = Some(on_action);
        self
    }

    /// Routes `external_select` / `multi_external_select` option queries through `on_suggest`.
    pub fn with_suggestions(mut self, on_suggest: SuggestHandler) -> Self {
        self.on_suggest = Some(on_suggest);
        self
    }

    /// Routes workflow details requests through `on_workflow_details`.
    pub fn with_workflow_details(mut self, on_workflow_details: WorkflowDetailsHandler) -> Self {
        self.on_workflow_details = Some(on_workflow_details);
        self
    }

    /// Routes `call` block live refresh requests through `on_call_refresh`.
    pub fn with_call_refresh(mut self, on_call_refresh: CallRefreshHandler) -> Self {
        self.on_call_refresh = Some(on_call_refresh);
        self
    }

    /// Routes this message's text links through `links` (also makes its text selectable).
    pub fn with_links(mut self, links: LinkHandler) -> Self {
        self.links = Some(links);
        self
    }

    /// Routes this message's image clicks to the image viewer (the transcript provides
    /// the handler; see [`crate::image_viewer`]). The click stops there: a row the message sits
    /// in (a search hit, a pinned message) must not also take it and navigate away.
    pub fn opening_images(mut self, on_open: crate::image_viewer::ImageClick) -> Self {
        self.image_open = Some(std::rc::Rc::new(move |origin, window, cx| {
            cx.stop_propagation();
            on_open(origin, window, cx);
        }));
        self
    }

    /// A [`KitCx`] for a nested render (an attachment's own blocks or a table cell): fresh keys,
    /// the parent's link routing, and a shared selection-order counter so nested blocks advance
    /// the parent's document order instead of colliding with sibling cells or later blocks.
    pub fn nested<'b>(
        &self,
        fixtures: &'b Arc<Fixtures>,
        kit: Option<&'b Entity<BlockKitState>>,
        ts: &'b Ts,
    ) -> KitCx<'b> {
        KitCx {
            fixtures,
            kit,
            ts,
            links: self.links.clone(),
            image_open: self.image_open.clone(),
            on_action: self.on_action.clone(),
            on_suggest: self.on_suggest.clone(),
            on_workflow_details: self.on_workflow_details.clone(),
            on_call_refresh: self.on_call_refresh.clone(),
            attachment: self.attachment,
            order_base: self.order_base,
            order: self.order.clone(),
            keys: std::cell::Cell::new(0),
        }
    }

    /// A fresh text-element key plus the selection-order base for one text theme of this
    /// message: each theme owns [`THEME_ORDER_STRIDE`] paragraph slots of the message's
    /// document order, so paragraphs of different blocks never interleave.
    pub fn text_theme(&self) -> (String, u64) {
        let key = self.text_key();
        let offset = self.order.get();
        self.order.set(offset + THEME_ORDER_STRIDE);
        (key, self.order_base + offset)
    }

    /// A fresh text-element key for this message.
    pub fn text_key(&self) -> String {
        let n = self.keys.get();
        self.keys.set(n + 1);
        format!("{}-t{n}", self.ts.as_str())
    }

    /// Reserve `count` consecutive [`Self::text_theme`] slots upfront and return the starting
    /// document-order base for that slice (used by row-virtualized tables so row document orders
    /// stay strictly increasing and deterministic regardless of which rows are currently visible).
    pub(super) fn reserve_order_slots(&self, count: u64) -> u64 {
        let offset = self.order.get();
        self.order.set(offset + count * THEME_ORDER_STRIDE);
        self.order_base + offset
    }

    /// Cheap owned snapshot of this context for deferred row rendering inside GPUI elements.
    pub(super) fn snapshot_owned(&self) -> OwnedKitCx {
        OwnedKitCx {
            fixtures: Arc::clone(self.fixtures),
            kit: self.kit.cloned(),
            ts: self.ts.clone(),
            links: self.links.clone(),
            image_open: self.image_open.clone(),
            on_action: self.on_action.clone(),
            on_suggest: self.on_suggest.clone(),
            on_workflow_details: self.on_workflow_details.clone(),
            on_call_refresh: self.on_call_refresh.clone(),
            attachment: self.attachment,
        }
    }
}

/// Owned snapshot of [`KitCx`] carried by deferred GPUI elements (such as virtualized tables).
pub(super) struct OwnedKitCx {
    fixtures: Arc<Fixtures>,
    kit: Option<Entity<BlockKitState>>,
    ts: Ts,
    links: Option<LinkHandler>,
    image_open: Option<crate::image_viewer::ImageClick>,
    on_action: Option<actions::ActionHandler>,
    on_suggest: Option<SuggestHandler>,
    on_workflow_details: Option<WorkflowDetailsHandler>,
    on_call_refresh: Option<CallRefreshHandler>,
    attachment: Option<i64>,
}

impl OwnedKitCx {
    /// Borrow a [`KitCx`] anchored at an explicit `order_base` (e.g. a virtualized table row's
    /// pre-reserved slice of the message's document order).
    pub(super) fn as_kit_cx(&self, order_base: u64) -> KitCx<'_> {
        KitCx {
            fixtures: &self.fixtures,
            kit: self.kit.as_ref(),
            ts: &self.ts,
            links: self.links.clone(),
            image_open: self.image_open.clone(),
            on_action: self.on_action.clone(),
            on_suggest: self.on_suggest.clone(),
            on_workflow_details: self.on_workflow_details.clone(),
            on_call_refresh: self.on_call_refresh.clone(),
            attachment: self.attachment,
            order_base,
            order: Rc::new(std::cell::Cell::new(0)),
            keys: std::cell::Cell::new(0),
        }
    }
}

/// Stable key of a control: message ts, block id (or index), action id (or index).
fn control_key(
    ts: &Ts,
    block: &Json,
    block_ix: usize,
    element: &Json,
    element_ix: usize,
) -> String {
    let block_id = block["block_id"]
        .as_str()
        .map_or_else(|| block_ix.to_string(), str::to_owned);
    let action_id = element["action_id"]
        .as_str()
        .map_or_else(|| element_ix.to_string(), str::to_owned);
    format!("{}/{block_id}/{action_id}", ts.as_str())
}

/// Extract the owning `block_id` from a `control_key` (`"{ts}/{block_id}/{action_id}"`) without
/// splitting on `/` inside `block_id`.
pub(super) fn block_id_from_control_key<'a>(key: &'a str, ts: &Ts, element: &Json) -> &'a str {
    let after_ts = key
        .strip_prefix(ts.as_str())
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(key);
    if let Some(action_id) = element["action_id"].as_str()
        && let Some(without_action) = after_ts
            .strip_suffix(action_id)
            .and_then(|rest| rest.strip_suffix('/'))
    {
        return without_action;
    }
    after_ts
        .rsplit_once('/')
        .map_or(after_ts, |(block_id, _)| block_id)
}

/// Resolve the owning block's `block_id` for a control: prefers explicit `block["block_id"]`
/// (preserving any `/` characters inside it), falling back to extracting the middle segment
/// of `control_key` when `block_id` was omitted and defaulted to `block_ix`.
pub(super) fn resolve_block_id(block: Option<&Json>, element: &Json, key: &str, ts: &Ts) -> String {
    if let Some(id) = block.and_then(|b| b["block_id"].as_str()) {
        return id.to_owned();
    }
    block_id_from_control_key(key, ts, element).to_owned()
}

/// Record a chosen control value in [`BlockKitState`] and clear any inline validation error for
/// the exact owning `block_id` (even when `block_id` contains `/`).
pub(super) fn set_choice_for_block(
    kit: Option<&Entity<BlockKitState>>,
    key: &str,
    block_id: &str,
    value: &str,
    cx: &mut App,
) {
    if key.split('/').nth(1) == Some(block_id) {
        set_choice(kit, key, value, cx);
        return;
    }
    if let Some(kit) = kit {
        kit.update(cx, |state, cx| {
            state.choices.insert(key.to_owned(), value.to_owned());
            state.clear_block_error(block_id);
            cx.notify();
        });
    }
}

/// Pure helper computing unix seconds for local `09:00:00` `days_ahead` calendar days after `now`,
/// given a UTC offset resolver (consistent with [`crate::later::Remind::at`]).
pub(super) fn local_9am_days_ahead_with_offset(
    now: i64,
    days_ahead: i64,
    offset_at: impl Fn(i64) -> i64,
) -> i64 {
    const HOUR: i64 = 3_600;
    const DAY: i64 = 86_400;
    let off_now = offset_at(now);
    let local_day = (now + off_now).div_euclid(DAY);
    let target_local = (local_day + days_ahead) * DAY + 9 * HOUR;
    let off_target = offset_at(target_local - off_now);
    target_local - off_target
}

/// Unix timestamp for local `09:00:00` `days_ahead` calendar days after `now` in the display
/// timezone (consistent with [`crate::later::Remind::at`]).
pub(super) fn local_9am_days_ahead(now: i64, days_ahead: i64) -> i64 {
    local_9am_days_ahead_with_offset(now, days_ahead, messages::local_utc_offset)
}

const TEXT_INPUTS: [&str; 5] = [
    "plain_text_input",
    "email_text_input",
    "url_text_input",
    "number_input",
    "rich_text_input",
];

/// Maximum container nesting depth walked by [`needs_prepare_inputs`] and [`prepare_inputs`].
const MAX_PREPARE_INPUT_DEPTH: usize = 8;

fn extract_rich_text_plain(value: &Json) -> String {
    if let Some(s) = value.as_str() {
        return s.to_owned();
    }
    let mut out = String::new();
    fn walk(node: &Json, out: &mut String) {
        if let Some(t) = node["text"].as_str() {
            out.push_str(t);
        }
        if let Some(arr) = node["elements"].as_array() {
            for child in arr {
                walk(child, out);
            }
        }
    }
    walk(value, &mut out);
    out
}

fn is_external_select_type(kind: Option<&str>) -> bool {
    matches!(kind, Some("external_select" | "multi_external_select"))
}

fn raw_block_needs_prepare_inputs(kind: &str, raw: &Json, depth: usize) -> bool {
    if depth > MAX_PREPARE_INPUT_DEPTH {
        return false;
    }
    match kind {
        "input" => true,
        "section" => raw
            .get("accessory")
            .filter(|v| v.is_object())
            .is_some_and(|acc| is_external_select_type(acc["type"].as_str())),
        "actions" | "context_actions" => raw["elements"].as_array().is_some_and(|els| {
            els.iter()
                .any(|el| is_external_select_type(el["type"].as_str()))
        }),
        "alert" | "callout" => raw["blocks"].as_array().is_some_and(|nested| {
            nested.iter().any(|child| {
                let child_kind = child["type"].as_str().unwrap_or_default();
                raw_block_needs_prepare_inputs(child_kind, child, depth + 1)
            })
        }),
        "card" | "container" => {
            ["blocks", "elements"].iter().any(|field| {
                raw[*field].as_array().is_some_and(|children| {
                    children.iter().any(|child| {
                        let child_kind = child["type"].as_str().unwrap_or_default();
                        raw_block_needs_prepare_inputs(child_kind, child, depth + 1)
                    })
                })
            }) || raw["actions"].as_array().is_some_and(|acts| {
                acts.iter()
                    .any(|el| is_external_select_type(el["type"].as_str()))
            })
        }
        "carousel" => raw["elements"]
            .as_array()
            .or_else(|| raw["cards"].as_array())
            .or_else(|| raw["blocks"].as_array())
            .is_some_and(|items| {
                items.iter().any(|item| {
                    let child_kind = item["type"].as_str().unwrap_or("card");
                    raw_block_needs_prepare_inputs(child_kind, item, depth + 1)
                })
            }),
        "layout" | "columns" => raw["columns"]
            .as_array()
            .or_else(|| raw["elements"].as_array())
            .or_else(|| raw["blocks"].as_array())
            .is_some_and(|cols| {
                cols.iter().any(|col| {
                    if let Some(nested) = col["blocks"]
                        .as_array()
                        .or_else(|| col["elements"].as_array())
                    {
                        nested.iter().any(|child| {
                            let child_kind = child["type"].as_str().unwrap_or_default();
                            raw_block_needs_prepare_inputs(child_kind, child, depth + 1)
                        })
                    } else {
                        let child_kind = col["type"].as_str().unwrap_or("section");
                        raw_block_needs_prepare_inputs(child_kind, col, depth + 1)
                    }
                })
            }),
        "task_card" => raw["actions"].as_array().is_some_and(|acts| {
            acts.iter()
                .any(|el| is_external_select_type(el["type"].as_str()))
        }),
        "plan" => raw["tasks"]
            .as_array()
            .or_else(|| raw["blocks"].as_array())
            .is_some_and(|tasks| {
                tasks
                    .iter()
                    .any(|task| raw_block_needs_prepare_inputs("task_card", task, depth + 1))
            }),
        _ => false,
    }
}

fn blocks_need_prepare_inputs(blocks: &[Block]) -> bool {
    blocks.iter().any(|block| {
        let Block::Unknown { r#type, raw } = block else {
            return false;
        };
        raw_block_needs_prepare_inputs(r#type.as_str(), raw, 0)
    })
}

/// Returns `true` when `message` contains any Block Kit block (including nested container blocks
/// and `attachment.blocks`) or legacy attachment action that [`prepare_inputs`] initializes widget
/// state for, allowing transcript rendering to skip [`prepare_inputs`] on plain messages.
pub fn needs_prepare_inputs(message: &Message) -> bool {
    if blocks_need_prepare_inputs(&message.blocks) {
        return true;
    }
    message.attachments.iter().any(|att| {
        blocks_need_prepare_inputs(&att.blocks)
            || att.actions.iter().any(|action| {
                action.kind == "select" && action.data_source.as_deref() == Some("external")
            })
    })
}

fn ensure_suggest_query(
    kit: &Entity<BlockKitState>,
    key: String,
    element: &Json,
    window: &mut Window,
    cx: &mut App,
) {
    if kit.read(cx).suggestion_queries.contains_key(&key) {
        return;
    }
    let min_len = element["min_query_length"].as_u64().unwrap_or(0);
    let placeholder = if min_len > 0 {
        format!("Type {min_len}+ chars to search\u{2026}")
    } else {
        text_of(&element["placeholder"])
            .map(|p| format!("Search {p}\u{2026}"))
            .unwrap_or_else(|| "Search options\u{2026}".to_owned())
    };
    kit.update(cx, |state, cx| {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        state.suggestion_queries.insert(key, query);
    });
}

#[allow(clippy::too_many_arguments)]
fn prepare_raw_block_inputs(
    kit: &Entity<BlockKitState>,
    ts: &Ts,
    kind: &str,
    raw: &Json,
    ix: usize,
    depth: usize,
    window: &mut Window,
    cx: &mut App,
) {
    if depth > MAX_PREPARE_INPUT_DEPTH {
        return;
    }
    match kind {
        "section" => {
            if let Some(acc) = raw.get("accessory").filter(|v| v.is_object())
                && is_external_select_type(acc["type"].as_str())
            {
                let key = control_key(ts, raw, ix, acc, 0);
                ensure_suggest_query(kit, key, acc, window, cx);
            }
        }
        "actions" | "context_actions" => {
            if let Some(elements) = raw["elements"].as_array() {
                for (n, el) in elements.iter().enumerate() {
                    if is_external_select_type(el["type"].as_str()) {
                        let key = control_key(ts, raw, ix, el, n);
                        ensure_suggest_query(kit, key, el, window, cx);
                    }
                }
            }
        }
        "input" => {
            let element = &raw["element"];
            let el_kind = element["type"].as_str().unwrap_or_default();
            if is_external_select_type(Some(el_kind)) {
                let key = control_key(ts, raw, ix, element, 0);
                ensure_suggest_query(kit, key, element, window, cx);
                return;
            }
            if !TEXT_INPUTS.contains(&el_kind) {
                return;
            }
            let key = control_key(ts, raw, ix, element, 0);
            if kit.read(cx).inputs.contains_key(&key) {
                return;
            }
            let placeholder = text_of(&element["placeholder"])
                .unwrap_or_default()
                .to_owned();
            let initial = if el_kind == "rich_text_input" {
                extract_rich_text_plain(&element["initial_value"])
            } else {
                element["initial_value"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            };
            let multi_line =
                el_kind == "rich_text_input" || element["multiline"].as_bool().unwrap_or(false);
            kit.update(cx, |state, cx| {
                let input = if multi_line {
                    BlockInputState::Multi(cx.new(|cx| {
                        let mut input = TextareaState::new(window, cx)
                            .placeholder(placeholder)
                            .auto_grow(3, 8);
                        input.set_value(initial, window, cx);
                        input
                    }))
                } else {
                    BlockInputState::Single(cx.new(|cx| {
                        let mut input = InputState::new(window, cx).placeholder(placeholder);
                        input.set_value(initial, window, cx);
                        input
                    }))
                };
                state.inputs.insert(key, input);
            });
        }
        "alert" | "callout" => {
            if let Some(nested) = raw["blocks"].as_array() {
                for (n, child) in nested.iter().enumerate() {
                    let child_kind = child["type"].as_str().unwrap_or_default();
                    prepare_raw_block_inputs(
                        kit,
                        ts,
                        child_kind,
                        child,
                        ix.wrapping_mul(31).wrapping_add(n),
                        depth + 1,
                        window,
                        cx,
                    );
                }
            }
        }
        "card" | "container" => {
            for field in ["blocks", "elements"] {
                if let Some(children) = raw[field].as_array() {
                    for (n, child) in children.iter().enumerate() {
                        let child_kind = child["type"].as_str().unwrap_or_default();
                        prepare_raw_block_inputs(
                            kit,
                            ts,
                            child_kind,
                            child,
                            ix.wrapping_mul(37).wrapping_add(n),
                            depth + 1,
                            window,
                            cx,
                        );
                    }
                }
            }
            if let Some(actions) = raw["actions"].as_array() {
                for (n, el) in actions.iter().enumerate() {
                    if is_external_select_type(el["type"].as_str()) {
                        let key = control_key(ts, raw, ix, el, n);
                        ensure_suggest_query(kit, key, el, window, cx);
                    }
                }
            }
        }
        "carousel" => {
            let items = raw["elements"]
                .as_array()
                .or_else(|| raw["cards"].as_array())
                .or_else(|| raw["blocks"].as_array());
            if let Some(items) = items {
                for (n, item) in items.iter().enumerate() {
                    let child_kind = item["type"].as_str().unwrap_or("card");
                    prepare_raw_block_inputs(
                        kit,
                        ts,
                        child_kind,
                        item,
                        ix.wrapping_mul(41).wrapping_add(n),
                        depth + 1,
                        window,
                        cx,
                    );
                }
            }
        }
        "layout" | "columns" => {
            let columns = raw["columns"]
                .as_array()
                .or_else(|| raw["elements"].as_array())
                .or_else(|| raw["blocks"].as_array());
            if let Some(cols) = columns {
                for (c_ix, col) in cols.iter().enumerate() {
                    if let Some(nested) = col["blocks"]
                        .as_array()
                        .or_else(|| col["elements"].as_array())
                    {
                        for (b_ix, child) in nested.iter().enumerate() {
                            let child_kind = child["type"].as_str().unwrap_or_default();
                            prepare_raw_block_inputs(
                                kit,
                                ts,
                                child_kind,
                                child,
                                ix.wrapping_mul(53)
                                    .wrapping_add(c_ix.wrapping_mul(11))
                                    .wrapping_add(b_ix),
                                depth + 1,
                                window,
                                cx,
                            );
                        }
                    } else {
                        let child_kind = col["type"].as_str().unwrap_or("section");
                        prepare_raw_block_inputs(
                            kit,
                            ts,
                            child_kind,
                            col,
                            ix.wrapping_mul(53).wrapping_add(c_ix),
                            depth + 1,
                            window,
                            cx,
                        );
                    }
                }
            }
        }
        "task_card" => {
            if let Some(actions) = raw["actions"].as_array() {
                for (n, el) in actions.iter().enumerate() {
                    if is_external_select_type(el["type"].as_str()) {
                        let key = control_key(ts, raw, ix, el, n);
                        ensure_suggest_query(kit, key, el, window, cx);
                    }
                }
            }
        }
        "plan" => {
            let tasks = raw["tasks"].as_array().or_else(|| raw["blocks"].as_array());
            if let Some(tasks) = tasks {
                for (n, task) in tasks.iter().enumerate() {
                    prepare_raw_block_inputs(
                        kit,
                        ts,
                        "task_card",
                        task,
                        ix.wrapping_mul(43).wrapping_add(n),
                        depth + 1,
                        window,
                        cx,
                    );
                }
            }
        }
        _ => {}
    }
}

fn prepare_blocks_inputs(
    kit: &Entity<BlockKitState>,
    ts: &Ts,
    blocks: &[Block],
    window: &mut Window,
    cx: &mut App,
) {
    for (ix, block) in blocks.iter().enumerate() {
        let Block::Unknown { r#type, raw } = block else {
            continue;
        };
        prepare_raw_block_inputs(kit, ts, r#type.as_str(), raw, ix, 0, window, cx);
    }
}

/// Give each text input and `external_select` query input of `message` (including nested
/// container blocks and `attachment.blocks`) its input state (needs the window, so the
/// transcript / modal calls this before painting).
pub fn prepare_inputs(
    kit: &Entity<BlockKitState>,
    message: &Message,
    window: &mut Window,
    cx: &mut App,
) {
    prepare_blocks_inputs(kit, &message.ts, &message.blocks, window, cx);

    // Prepare inputs inside `attachments[].blocks` and inline search query inputs for legacy
    // `attachments[].actions` external selects.
    for (att_ix, attachment) in message.attachments.iter().enumerate() {
        if !attachment.blocks.is_empty() {
            let block_ts = Ts::new(format!("{}-att{att_ix}", message.ts.as_str()));
            prepare_blocks_inputs(kit, &block_ts, &attachment.blocks, window, cx);
        }
        for (act_ix, action) in attachment.actions.iter().enumerate() {
            if action.kind == "select" && action.data_source.as_deref() == Some("external") {
                let key = format!("{}-att-{att_ix}-act-{act_ix}", message.ts.as_str());
                if kit.read(cx).suggestion_queries.contains_key(&key) {
                    continue;
                }
                let min_len = action.min_query_length.unwrap_or(0);
                let placeholder = if min_len > 0 {
                    format!("Type {min_len}+ chars to search\u{2026}")
                } else if !action.text.is_empty() {
                    format!("Search {}\u{2026}", action.text)
                } else {
                    "Search options\u{2026}".to_owned()
                };
                kit.update(cx, |state, cx| {
                    let query = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                    state.suggestion_queries.insert(key, query);
                });
            }
        }
    }
}

/// `label` as a clickable link routing through the message's link handler (a permalink
/// opens in-app; without a handler the URL opens in the browser).
fn routed_link(
    id: String,
    label: String,
    url: String,
    kcx: &KitCx,
    weight: FontWeight,
    cx: &App,
) -> gpui_kit::gpui::Stateful<Div> {
    let id = SharedString::from(id);
    let url = SharedString::from(url);
    let target = LinkTarget::Url(url.clone());
    let hover_key = id.clone();
    let hover_url = url.clone();
    let hover_links = kcx.links.clone();
    let ctx_links = kcx.links.clone();
    let links = kcx.links.clone();
    div()
        .id(id)
        .font_weight(weight)
        .text_color(cx.theme().link)
        .cursor_pointer()
        .hover(|el| el.underline())
        .on_hover(move |inside: &bool, window, cx| {
            if *inside {
                let at = window.mouse_position();
                crate::hover_card::link_entered(
                    crate::hover_card::LinkTrigger {
                        key: hover_key.clone(),
                        url: hover_url.clone(),
                        anchor: gpui_kit::gpui::Bounds::new(
                            gpui_kit::gpui::point(at.x - px(12.), at.y - px(10.)),
                            gpui_kit::gpui::size(px(40.), px(22.)),
                        ),
                        handler: hover_links.clone(),
                    },
                    window,
                    cx,
                );
            } else {
                crate::hover_card::link_left(&hover_key, window, cx);
            }
        })
        .on_mouse_down(gpui_kit::gpui::MouseButton::Right, move |_, window, cx| {
            crate::hover_card::link_dismiss(window, cx);
            crate::actions::set_context_link(url.clone(), ctx_links.clone(), window, cx);
        })
        .on_click(move |_, window, cx| {
            crate::hover_card::link_dismiss(window, cx);
            messages::route_link(links.as_ref(), target.clone(), window, cx)
        })
        .child(label)
}

/// The `text` of a text object.
fn text_of(object: &Json) -> Option<&str> {
    object["text"].as_str()
}

/// Decode Slack HTML entities (`&amp;`, `&lt;`, `&gt;`) and substitute `:shortcode:` emoji
/// unless Preferences -> Messages & media -> Emoji text mode is enabled.
fn plain_label(text: &str, cx: &App) -> String {
    let decoded = unescape_mrkdwn(text);
    if crate::preferences::display_prefs(cx).emoji_text_mode {
        decoded.into_owned()
    } else {
        emoji::replace_shortcodes(&decoded)
    }
}

/// A text object rendered by its type: mrkdwn through the shared renderer (honoring `verbatim`,
/// `F-COLLAB-758`), plain_text with HTML entities decoded and emoji shortcodes substituted.
fn text_object(object: &Json, kcx: &KitCx, muted: bool, cx: &App) -> Option<AnyElement> {
    let text = text_of(object)?;
    if object["type"].as_str() == Some("mrkdwn") {
        let verbatim = object["verbatim"].as_bool().unwrap_or(false);
        return Some(
            messages::mrkdwn_with_verbatim(text, kcx, muted, verbatim, cx).into_any_element(),
        );
    }
    Some(div().child(plain_label(text, cx)).into_any_element())
}

/// One top-level (or attachment) block that is not `rich_text`.
pub fn block(kind: &str, raw: &Json, ix: usize, kcx: &KitCx, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    let element =
        match kind {
            "section" => section(raw, ix, kcx, cx).into_any_element(),
            "divider" => div()
                .w_full()
                .h(px(1.))
                .my_1()
                .bg(theme.border)
                .into_any_element(),
            "header" => div()
                .pt_1()
                .text_lg()
                .font_weight(FontWeight::BOLD)
                .child(plain_label(text_of(&raw["text"])?, cx))
                .into_any_element(),
            "image" => image_block(raw, ix, kcx, cx).into_any_element(),
            "table" => table_block(raw, ix, kcx, cx).into_any_element(),
            "data_table" => data_table_block(raw, ix, kcx, cx).into_any_element(),
            // Slack's context row: 20px images, tags, citations, and 13px muted text, 4px apart.
            "context" => h_flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .text_size(px(13.))
                .text_color(theme.muted_foreground)
                .children(raw["elements"].as_array()?.iter().enumerate().filter_map(
                    |(n, element)| match element["type"].as_str()? {
                        "image" => Some(image_element(element, kcx, 20., cx)),
                        "tag" => Some(tag_element(element, cx).into_any_element()),
                        "citation" => Some(citation_element(element, ix * 19 + n, kcx, cx)),
                        "color" => Some(color_element(element, cx).into_any_element()),
                        "url_source" => Some(url_source_element(element, ix * 19 + n, kcx, cx)),
                        "work_object" => Some(work_object_element(element, ix * 19 + n, kcx, cx)),
                        "workflow" => Some(workflow_link_element(element, ix * 19 + n, kcx, cx)),
                        "file" => Some(file_block(element, cx).into_any_element()),
                        "canvas" | "canvas_unfurl" => {
                            Some(canvas_element(element, ix * 19 + n, kcx, cx).into_any_element())
                        }
                        "list_record" | "slack_list_record" => Some(
                            list_record_element(element, ix * 19 + n, kcx, cx).into_any_element(),
                        ),
                        _ => text_object(element, kcx, true, cx),
                    },
                ))
                .into_any_element(),
            "actions" => h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .children(
                    raw["elements"]
                        .as_array()?
                        .iter()
                        .enumerate()
                        .map(|(n, element)| {
                            let key = control_key(kcx.ts, raw, ix, element, n);
                            block_element(element, raw, key, kcx, cx)
                        }),
                )
                .into_any_element(),
            "input" => input_block(raw, ix, kcx, cx).into_any_element(),
            "rich_text" => {
                let parsed = parse_cached_rich_text_block(raw)?;
                v_flex()
                    .w_full()
                    .min_w_0()
                    .children(messages::render_block(&parsed, 0, kcx, false, cx))
                    .into_any_element()
            }
            "markdown" => {
                let text = raw["text"].as_str()?;
                let converted = memoized_markdown_to_mrkdwn(text);
                messages::mrkdwn(&converted, kcx, false, cx).into_any_element()
            }
            "video" => video_block(raw, ix, kcx, cx).into_any_element(),
            "call" => call_block(raw, ix, kcx, cx).into_any_element(),
            "alert" | "callout" => alert_block(raw, ix, kcx, cx).into_any_element(),
            "card" | "container" => card_block(raw, ix, kcx, cx).into_any_element(),
            "carousel" => carousel_block(raw, ix, kcx, cx).into_any_element(),
            "context_actions" => context_actions_block(raw, ix, kcx, cx).into_any_element(),
            "task_card" => task_card_block(raw, ix, kcx, cx).into_any_element(),
            "plan" => plan_block(raw, ix, kcx, cx).into_any_element(),
            "file" => file_block(raw, cx).into_any_element(),
            "data_visualization" | "chart" => data_visualization_block(raw, cx).into_any_element(),
            "layout" | "columns" => layout_block(raw, ix, kcx, cx).into_any_element(),
            "canvas" | "canvas_unfurl" => canvas_element(raw, ix, kcx, cx).into_any_element(),
            "list_record" | "slack_list_record" => {
                list_record_element(raw, ix, kcx, cx).into_any_element()
            }
            other => div()
                .text_xs()
                .italic()
                .text_color(theme.muted_foreground)
                .child(format!(
                    "This message contains a {other} block this client cannot show yet."
                ))
                .into_any_element(),
        };
    Some(element)
}

/// Structural hash of a `serde_json::Value` with zero allocation.
pub(crate) fn hash_json(value: &Json, state: &mut impl std::hash::Hasher) {
    use std::hash::Hash as _;
    std::mem::discriminant(value).hash(state);
    match value {
        Json::Null => {}
        Json::Bool(b) => b.hash(state),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                0u8.hash(state);
                i.hash(state);
            } else if let Some(u) = n.as_u64() {
                1u8.hash(state);
                u.hash(state);
            } else if let Some(f) = n.as_f64() {
                2u8.hash(state);
                f.to_bits().hash(state);
            }
        }
        Json::String(s) => s.hash(state),
        Json::Array(arr) => {
            arr.len().hash(state);
            for item in arr {
                hash_json(item, state);
            }
        }
        Json::Object(map) => {
            map.len().hash(state);
            for (k, v) in map {
                k.hash(state);
                hash_json(v, state);
            }
        }
    }
}

fn json_hash(value: &Json) -> u64 {
    use std::hash::Hasher as _;
    let mut hasher = std::hash::DefaultHasher::new();
    hash_json(value, &mut hasher);
    hasher.finish()
}

fn evict_lru_map<K, V>(map: &mut HashMap<K, V>, max_entries: usize, last_used: impl Fn(&V) -> u64)
where
    K: Eq + std::hash::Hash,
{
    if map.len() < max_entries {
        return;
    }
    let evict_count = (max_entries / 4).max(1);
    let mut ticks: Vec<u64> = map.values().map(&last_used).collect();
    if evict_count >= ticks.len() {
        map.clear();
        return;
    }
    let (_, cutoff, _) = ticks.select_nth_unstable(evict_count);
    let cutoff = *cutoff;
    map.retain(|_, v| last_used(v) >= cutoff);
    if map.len() >= max_entries {
        map.retain(|_, v| last_used(v) > cutoff);
    }
}

const BLOCKKIT_CACHE_CAP: usize = 2048;
const TABLE_BLOCK_CACHE_CAP: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug)]
pub(super) enum ParsedTableCell {
    RichText(Rc<Block>),
    Plain(SharedString),
}

#[derive(Debug)]
pub(crate) struct ParsedTable {
    pub(super) alignments: Vec<TableAlign>,
    pub(super) rows: Vec<Vec<ParsedTableCell>>,
    /// Prefix sum of `ParsedTableCell::RichText` counts across rows (`len == rows.len() + 1`),
    /// allowing virtualized tables to assign deterministic document-order bases in O(1).
    pub(super) row_rich_prefix: Vec<u64>,
}

#[derive(Debug)]
pub(super) enum ParsedDataTableCell {
    TextObjectMrkdwn { text: SharedString, verbatim: bool },
    TextObjectPlain(SharedString),
    Plain(SharedString),
    Literal(SharedString),
    Empty,
}

#[derive(Debug)]
pub(crate) struct ParsedDataTable {
    pub(super) headers: Vec<SharedString>,
    pub(super) rows: Vec<Vec<ParsedDataTableCell>>,
}

struct CachedJsonEntry<T> {
    raw: Json,
    parsed: T,
    last_used: u64,
}

struct JsonBlockCache<T> {
    entries: HashMap<u64, CachedJsonEntry<T>>,
    tick: u64,
}

impl<T> Default for JsonBlockCache<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }
}

impl<T: Clone> JsonBlockCache<T> {
    fn get_or_insert_with(&mut self, raw: &Json, cap: usize, parse: impl FnOnce(&Json) -> T) -> T {
        let key = json_hash(raw);
        self.tick += 1;
        let now = self.tick;
        if let Some(entry) = self.entries.get_mut(&key)
            && entry.raw == *raw
        {
            entry.last_used = now;
            return entry.parsed.clone();
        }
        let parsed = parse(raw);
        if !self.entries.contains_key(&key) {
            evict_lru_map(&mut self.entries, cap, |e| e.last_used);
        }
        self.entries.insert(
            key,
            CachedJsonEntry {
                raw: raw.clone(),
                parsed: parsed.clone(),
                last_used: now,
            },
        );
        parsed
    }
}

struct CachedMarkdown {
    mrkdwn: Rc<str>,
    last_used: u64,
}

#[derive(Default)]
struct MarkdownCache {
    entries: HashMap<String, CachedMarkdown>,
    tick: u64,
}

thread_local! {
    /// Bounded LRU cache of deserialized nested `rich_text` JSON blocks (`block()`, `task_card`)
    /// so scrolling never clones and re-parses JSON on every frame.
    static RICH_TEXT_BLOCK_CACHE: RefCell<JsonBlockCache<Option<Rc<Block>>>> =
        RefCell::new(JsonBlockCache::default());
    /// Bounded LRU cache of whole parsed Block Kit `table` blocks so scrolling avoids re-parsing
    /// hundreds of table cells into `Block`/`SharedString` models every frame.
    static TABLE_BLOCK_CACHE: RefCell<JsonBlockCache<Rc<ParsedTable>>> =
        RefCell::new(JsonBlockCache::default());
    /// Bounded LRU cache of whole parsed Block Kit `data_table` blocks.
    static DATA_TABLE_BLOCK_CACHE: RefCell<JsonBlockCache<Rc<ParsedDataTable>>> =
        RefCell::new(JsonBlockCache::default());
    /// Bounded LRU cache of standard Markdown -> Slack mrkdwn conversions for `markdown` blocks.
    static MARKDOWN_CACHE: RefCell<MarkdownCache> = RefCell::new(MarkdownCache::default());
}

/// Deserialize a raw `rich_text` JSON block once and reuse the parsed `Rc<Block>` across frames.
/// Verified against the stored `Json` on hit so hash collisions can never return the wrong block.
pub(super) fn parse_cached_rich_text_block(raw: &Json) -> Option<Rc<Block>> {
    use serde::Deserialize as _;
    RICH_TEXT_BLOCK_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .get_or_insert_with(raw, BLOCKKIT_CACHE_CAP, |raw| {
                if raw.get("type").and_then(Json::as_str) == Some("rich_text") {
                    RichTextBlock::deserialize(raw)
                        .ok()
                        .map(|rich| Rc::new(Block::RichText(rich)))
                } else {
                    None
                }
            })
    })
}

fn parse_table_block(raw: &Json) -> ParsedTable {
    use serde::Deserialize as _;
    let alignments = raw["column_settings"]
        .as_array()
        .map(|cols| {
            cols.iter()
                .map(|c| match c["align"].as_str() {
                    Some("center") => TableAlign::Center,
                    Some("right") => TableAlign::Right,
                    _ => TableAlign::Left,
                })
                .collect()
        })
        .unwrap_or_default();
    let rows: Vec<Vec<ParsedTableCell>> = raw["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(Json::as_array)
                .map(|cells| {
                    cells
                        .iter()
                        .map(|cell| {
                            if cell["type"].as_str() == Some("rich_text")
                                && let Ok(rich) = RichTextBlock::deserialize(cell)
                            {
                                ParsedTableCell::RichText(Rc::new(Block::RichText(rich)))
                            } else {
                                ParsedTableCell::Plain(
                                    cell["text"].as_str().unwrap_or_default().to_owned().into(),
                                )
                            }
                        })
                        .collect()
                })
                .collect()
        })
        .unwrap_or_default();
    let mut row_rich_prefix = Vec::with_capacity(rows.len() + 1);
    let mut rich_so_far = 0u64;
    row_rich_prefix.push(0);
    for row in &rows {
        for cell in row {
            if matches!(cell, ParsedTableCell::RichText(_)) {
                rich_so_far += 1;
            }
        }
        row_rich_prefix.push(rich_so_far);
    }
    ParsedTable {
        alignments,
        rows,
        row_rich_prefix,
    }
}

#[cfg(test)]
thread_local! {
    static TABLE_PARSE_MISSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_table_parse_misses_for_test() {
    TABLE_PARSE_MISSES.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn table_parse_misses_for_test() -> usize {
    TABLE_PARSE_MISSES.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) use blocks::{
    clear_virtual_table_height_cache, reset_virtual_table_telemetry,
    virtual_table_telemetry_snapshot,
};

/// Parse an entire Block Kit `table` block once and reuse the parsed `Rc<ParsedTable>` across
/// frames, verified against the stored `Json` on hit so hash collisions never return the wrong
/// table.
pub(crate) fn parse_cached_table_block(raw: &Json) -> Rc<ParsedTable> {
    TABLE_BLOCK_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .get_or_insert_with(raw, TABLE_BLOCK_CACHE_CAP, |raw| {
                #[cfg(test)]
                TABLE_PARSE_MISSES.with(|c| c.set(c.get() + 1));
                Rc::new(parse_table_block(raw))
            })
    })
}

fn parse_data_table_cell(val: &Json) -> ParsedDataTableCell {
    if let Some(text) = text_of(val) {
        if val["type"].as_str() == Some("mrkdwn") {
            ParsedDataTableCell::TextObjectMrkdwn {
                text: text.to_owned().into(),
                verbatim: val["verbatim"].as_bool().unwrap_or(false),
            }
        } else {
            ParsedDataTableCell::TextObjectPlain(text.to_owned().into())
        }
    } else if let Some(s) = val.as_str() {
        ParsedDataTableCell::Plain(s.to_owned().into())
    } else if val.is_number() || val.is_boolean() {
        ParsedDataTableCell::Literal(val.to_string().into())
    } else {
        ParsedDataTableCell::Empty
    }
}

fn parse_data_table_block(raw: &Json) -> ParsedDataTable {
    let columns: Vec<(String, String)> = raw["columns"]
        .as_array()
        .or_else(|| raw["headers"].as_array())
        .map(|cols| {
            cols.iter()
                .enumerate()
                .map(|(i, col)| {
                    if let Some(s) = col.as_str() {
                        (s.to_owned(), s.to_owned())
                    } else {
                        let key = col["key"]
                            .as_str()
                            .or_else(|| col["id"].as_str())
                            .or_else(|| col["name"].as_str())
                            .map(str::to_owned)
                            .unwrap_or_else(|| i.to_string());
                        let label = col["label"]
                            .as_str()
                            .or_else(|| text_of(&col["label"]))
                            .or_else(|| col["name"].as_str())
                            .or_else(|| text_of(&col["title"]))
                            .unwrap_or(&key)
                            .to_owned();
                        (key, label)
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let rows = raw["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    if let Some(arr) = row.as_array() {
                        Some(arr.iter().map(parse_data_table_cell).collect())
                    } else {
                        row.as_object().map(|obj| {
                            columns
                                .iter()
                                .map(|(k, _)| {
                                    obj.get(k)
                                        .map_or(ParsedDataTableCell::Empty, parse_data_table_cell)
                                })
                                .collect()
                        })
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let headers = columns.into_iter().map(|(_, label)| label.into()).collect();
    ParsedDataTable { headers, rows }
}

/// Parse an entire Block Kit `data_table` block once and reuse the parsed `Rc<ParsedDataTable>`
/// across frames.
pub(crate) fn parse_cached_data_table_block(raw: &Json) -> Rc<ParsedDataTable> {
    DATA_TABLE_BLOCK_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .get_or_insert_with(raw, TABLE_BLOCK_CACHE_CAP, |raw| {
                Rc::new(parse_data_table_block(raw))
            })
    })
}

/// Cached [`standard_markdown_to_mrkdwn`] conversion so `markdown` blocks do not re-allocate and
/// re-scan on every scroll frame.
fn memoized_markdown_to_mrkdwn(input: &str) -> Rc<str> {
    MARKDOWN_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.tick += 1;
        let now = cache.tick;
        if let Some(entry) = cache.entries.get_mut(input) {
            entry.last_used = now;
            return entry.mrkdwn.clone();
        }
        let converted: Rc<str> = Rc::from(standard_markdown_to_mrkdwn(input));
        evict_lru_map(&mut cache.entries, BLOCKKIT_CACHE_CAP, |e| e.last_used);
        cache.entries.insert(
            input.to_owned(),
            CachedMarkdown {
                mrkdwn: converted.clone(),
                last_used: now,
            },
        );
        converted
    })
}

/// Convert common standard Markdown constructs used by Slack's `markdown` block (`**bold**`,
/// `[label](url)`, `# Heading`, `~~strike~~`) into Slack `mrkdwn` while leaving fenced and
/// inline code spans untouched.
fn standard_markdown_to_mrkdwn(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_fence = false;
    for (line_ix, line) in input.split('\n').enumerate() {
        if line_ix > 0 {
            out.push('\n');
        }
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        let trimmed = line.trim_start();
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let heading = trimmed[hashes + 1..].trim();
            out.push('*');
            out.push_str(&convert_inline_markdown(heading));
            out.push('*');
        } else {
            out.push_str(&convert_inline_markdown(line));
        }
    }
    out
}

/// Find the closing `)` of a Markdown link destination while honoring balanced inner `(...)`
/// pairs (e.g. Wikipedia URLs like `https://en.wikipedia.org/wiki/Rust_(programming_language)`).
fn find_closing_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, b) in s.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn convert_inline_markdown(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut in_code = false;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            in_code = !in_code;
            out.push('`');
            i += 1;
            continue;
        }
        if in_code {
            let Some(ch) = line[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // `[label](url)` -> `<url|label>`
        if bytes[i] == b'['
            && let Some(close_bracket) = line[i + 1..].find("](")
        {
            let label_end = i + 1 + close_bracket;
            let label = &line[i + 1..label_end];
            let url_start = label_end + 2;
            if !label.contains(['[', ']'])
                && let Some(close_paren) = find_closing_paren(&line[url_start..])
            {
                let url = &line[url_start..url_start + close_paren];
                if !url.is_empty() && !url.contains(char::is_whitespace) {
                    out.push('<');
                    out.push_str(url);
                    if !label.is_empty() {
                        out.push('|');
                        out.push_str(label);
                    }
                    out.push('>');
                    i = url_start + close_paren + 1;
                    continue;
                }
            }
        }
        // `**bold**` -> `*bold*`, `~~strike~~` -> `~strike~`
        if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'*' {
            out.push('*');
            i += 2;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'~' && bytes[i + 1] == b'~' {
            out.push('~');
            i += 2;
            continue;
        }
        let Some(ch) = line[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

mod attachments;
mod blocks;
mod elements;
#[cfg(test)]
mod tests;

pub use attachments::attachments;
use blocks::*;
pub(crate) use blocks::{render_parsed_data_table_block, render_parsed_table_block};
use elements::*;
pub use elements::{AttachmentActionDispatch, BlockDispatch};
pub(crate) use elements::{log_attachment_action, log_button};

/// Prepare text input controls for raw modal JSON blocks (`views.open`, `F-COLLAB-725`).
pub fn prepare_raw_inputs(
    kit: &Entity<BlockKitState>,
    ts: &Ts,
    raw_blocks: &[Json],
    window: &mut Window,
    cx: &mut App,
) {
    let synthetic = Message {
        ts: ts.clone(),
        blocks: raw_blocks
            .iter()
            .map(|raw| Block::Unknown {
                r#type: raw["type"].as_str().unwrap_or_default().to_owned(),
                raw: raw.clone(),
            })
            .collect(),
        ..Default::default()
    };
    prepare_inputs(kit, &synthetic, window, cx);
}

/// Render raw Block Kit JSON blocks (used by interactive app modals from `views.open`).
pub fn render_raw_blocks(raw_blocks: &[Json], kcx: &KitCx, cx: &App) -> Div {
    let mut column = v_flex().gap_3().w_full().min_w_0();
    for (ix, raw) in raw_blocks.iter().enumerate() {
        let r#type = raw["type"].as_str().unwrap_or_default();
        if let Some(el) = block(r#type, raw, ix, kcx, cx) {
            column = column.child(el);
        }
    }
    column
}

/// Collect Slack `state.values` from modal `input` blocks and validate required / typed inputs,
/// returning either the `state.values` map or per-`block_id` inline validation errors.
pub fn collect_modal_state_errors(
    ts: &Ts,
    raw_blocks: &[Json],
    kit: &Entity<BlockKitState>,
    cx: &App,
) -> Result<Json, HashMap<String, String>> {
    let mut values = serde_json::Map::new();
    let mut errors = HashMap::new();
    let state = kit.read(cx);
    for (ix, raw) in raw_blocks.iter().enumerate() {
        if raw["type"].as_str() != Some("input") {
            continue;
        }
        let element = &raw["element"];
        let kind = element["type"].as_str().unwrap_or_default();
        let block_id = raw["block_id"]
            .as_str()
            .map_or_else(|| ix.to_string(), str::to_owned);
        let action_id = element["action_id"]
            .as_str()
            .map_or_else(|| "0".to_owned(), str::to_owned);
        let optional = raw["optional"].as_bool().unwrap_or(false);
        let label = text_of(&raw["label"]).unwrap_or(&block_id);
        let key = control_key(ts, raw, ix, element, 0);

        let entry = if TEXT_INPUTS.contains(&kind) {
            let val = state
                .inputs
                .get(&key)
                .map(|i| i.value(cx).to_string())
                .or_else(|| {
                    if kind == "rich_text_input" {
                        Some(extract_rich_text_plain(&element["initial_value"]))
                    } else {
                        element["initial_value"].as_str().map(str::to_owned)
                    }
                })
                .unwrap_or_default();
            if !optional && val.trim().is_empty() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            if let Some(err) = validate_text_input(element, &val) {
                errors.insert(block_id.clone(), format!("{label}: {err}"));
                continue;
            }
            if kind == "rich_text_input" {
                serde_json::json!({
                    "type": kind,
                    "rich_text_value": rich_text_input_value(&val),
                })
            } else {
                serde_json::json!({ "type": kind, "value": val })
            }
        } else if kind == "file_input" {
            let files = state.files.get(&key).cloned().unwrap_or_default();
            if !optional && files.is_empty() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            let arr: Vec<Json> = files
                .into_iter()
                .map(|path| serde_json::json!({ "name": path }))
                .collect();
            serde_json::json!({ "type": kind, "files": arr })
        } else if kind == "datepicker" {
            let val = state
                .choices
                .get(&key)
                .cloned()
                .or_else(|| element["initial_date"].as_str().map(str::to_owned));
            if !optional && val.is_none() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            serde_json::json!({ "type": kind, "selected_date": val })
        } else if kind == "datetimepicker" {
            let val = state
                .choices
                .get(&key)
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| {
                    element["initial_date_time"].as_i64().or_else(|| {
                        element["initial_date_time"]
                            .as_str()
                            .and_then(|s| s.parse::<i64>().ok())
                    })
                });
            if !optional && val.is_none() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            serde_json::json!({ "type": kind, "selected_date_time": val })
        } else if kind == "timepicker" {
            let val = state
                .choices
                .get(&key)
                .cloned()
                .or_else(|| element["initial_time"].as_str().map(str::to_owned));
            if !optional && val.is_none() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            serde_json::json!({ "type": kind, "selected_time": val })
        } else if kind == "checkboxes" || kind.starts_with("multi_") {
            let selected: Vec<String> = if let Some(set) = state.checked.get(&key) {
                let mut v: Vec<String> = set.iter().cloned().collect();
                v.sort();
                v
            } else {
                element["initial_options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|o| o["value"].as_str().map(str::to_owned))
                    .chain(
                        element["initial_users"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned)),
                    )
                    .chain(
                        element["initial_conversations"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned)),
                    )
                    .chain(
                        element["initial_channels"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned)),
                    )
                    .collect()
            };
            if !optional && selected.is_empty() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            match kind {
                "multi_users_select" => {
                    serde_json::json!({ "type": kind, "selected_users": selected })
                }
                "multi_conversations_select" => {
                    serde_json::json!({ "type": kind, "selected_conversations": selected })
                }
                "multi_channels_select" => {
                    serde_json::json!({ "type": kind, "selected_channels": selected })
                }
                _ => {
                    let arr: Vec<Json> = selected
                        .into_iter()
                        .map(|v| serde_json::json!({ "value": v }))
                        .collect();
                    serde_json::json!({ "type": kind, "selected_options": arr })
                }
            }
        } else {
            let val = state
                .choices
                .get(&key)
                .cloned()
                .or_else(|| {
                    element["initial_option"]["value"]
                        .as_str()
                        .map(str::to_owned)
                })
                .or_else(|| element["initial_user"].as_str().map(str::to_owned))
                .or_else(|| element["initial_conversation"].as_str().map(str::to_owned))
                .or_else(|| element["initial_channel"].as_str().map(str::to_owned));
            if !optional && val.is_none() {
                errors.insert(block_id.clone(), format!("{label} is required."));
                continue;
            }
            match kind {
                "users_select" => serde_json::json!({ "type": kind, "selected_user": val }),
                "conversations_select" => {
                    serde_json::json!({ "type": kind, "selected_conversation": val })
                }
                "channels_select" => serde_json::json!({ "type": kind, "selected_channel": val }),
                _ => serde_json::json!({
                    "type": kind,
                    "selected_option": val.map(|v| serde_json::json!({ "value": v })),
                }),
            }
        };

        let block_map = values
            .entry(block_id)
            .or_insert_with(|| Json::Object(serde_json::Map::new()));
        if let Some(obj) = block_map.as_object_mut() {
            obj.insert(action_id, entry);
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Json::Object(values))
}

#[cfg(test)]
mod suggestion_race_tests {
    use super::*;

    #[test]
    fn external_select_suggestions_dedupe_and_drop_stale_responses() {
        let mut state = BlockKitState::default();
        let key = "modal:V1/b1/act1";

        let req1 = state
            .begin_suggestion_request(key, "alp")
            .expect("first request starts");
        assert!(req1.starts_with(key));
        // Duplicate rapid click with same query while in flight is suppressed.
        assert!(state.begin_suggestion_request(key, "alp").is_none());

        // User edits query before req1 completes -> supersedes with req2.
        let req2 = state
            .begin_suggestion_request(key, "alpha")
            .expect("new query supersedes in-flight request");
        assert_ne!(req1, req2);

        // Latest response lands first.
        state.set_suggestions(req2, vec![("Alpha".into(), "a".into())]);
        assert!(!state.suggestions_loading.contains(key));
        assert_eq!(
            state.suggestions.get(key),
            Some(&vec![("Alpha".into(), "a".into())])
        );

        // Stale out-of-order req1 arrives later and must be ignored.
        state.set_suggestions(req1, vec![("Stale".into(), "s".into())]);
        assert_eq!(
            state.suggestions.get(key),
            Some(&vec![("Alpha".into(), "a".into())])
        );

        // Unsequenced keys remain backwards-compatible.
        state.set_suggestions(key.to_owned(), vec![("Direct".into(), "d".into())]);
        assert_eq!(
            state.suggestions.get(key),
            Some(&vec![("Direct".into(), "d".into())])
        );
    }

    #[test]
    fn rich_text_block_and_markdown_caches_reuse_rc_and_evict_lru() {
        let raw_a = serde_json::json!({
            "type": "rich_text",
            "elements": [{
                "type": "rich_text_section",
                "elements": [{ "type": "text", "text": "hello cached" }]
            }]
        });
        let raw_b = serde_json::json!({
            "type": "rich_text",
            "elements": [{
                "type": "rich_text_section",
                "elements": [{ "type": "text", "text": "different cached" }]
            }]
        });

        let a1 = parse_cached_rich_text_block(&raw_a).expect("parse raw_a");
        let a2 = parse_cached_rich_text_block(&raw_a).expect("cache hit raw_a");
        assert!(Rc::ptr_eq(&a1, &a2), "repeat parse must reuse Rc<Block>");

        let b1 = parse_cached_rich_text_block(&raw_b).expect("parse raw_b");
        assert_ne!(a1, b1);

        let md = "**bold** and [docs](https://example.com)";
        let m1 = memoized_markdown_to_mrkdwn(md);
        let m2 = memoized_markdown_to_mrkdwn(md);
        assert!(
            Rc::ptr_eq(&m1, &m2),
            "repeat markdown conversion must reuse Rc<str>"
        );
        assert_eq!(m1.as_ref(), standard_markdown_to_mrkdwn(md));

        // Fill past BLOCKKIT_CACHE_CAP and verify recent entries survive eviction (no full wipe).
        let mut recent_before = None;
        let recent_key = format!("**item {}**", BLOCKKIT_CACHE_CAP - 1);
        for ix in 0..BLOCKKIT_CACHE_CAP {
            let input = format!("**item {ix}**");
            let val = memoized_markdown_to_mrkdwn(&input);
            if ix == BLOCKKIT_CACHE_CAP - 1 {
                recent_before = Some(val);
            }
        }
        // Trigger one eviction past capacity.
        let _ = memoized_markdown_to_mrkdwn("**trigger-evict**");
        let recent_after = memoized_markdown_to_mrkdwn(&recent_key);
        assert!(
            Rc::ptr_eq(
                recent_before.as_ref().expect("captured recent entry"),
                &recent_after
            ),
            "LRU eviction must retain recently used entries"
        );
    }

    #[test]
    fn rich_text_block_cache_evicts_lru_and_caches_malformed_json_as_none() {
        // Clear thread-local cache so capacity measurements are deterministic.
        RICH_TEXT_BLOCK_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.entries.clear();
            cache.tick = 0;
        });

        // Malformed JSON parses to None and caches that None entry so repeat lookups hit.
        let malformed = serde_json::json!({
            "type": "rich_text",
            "elements": "not-an-array"
        });
        assert!(parse_cached_rich_text_block(&malformed).is_none());
        let bad_key = json_hash(&malformed);
        let first_tick = RICH_TEXT_BLOCK_CACHE.with(|cache| {
            let borrowed = cache.borrow();
            let entry = borrowed
                .entries
                .get(&bad_key)
                .expect("malformed JSON must be cached as None");
            assert!(entry.parsed.is_none());
            entry.last_used
        });
        assert!(parse_cached_rich_text_block(&malformed).is_none());
        let second_tick = RICH_TEXT_BLOCK_CACHE.with(|cache| {
            cache
                .borrow()
                .entries
                .get(&bad_key)
                .expect("cached None entry remains present")
                .last_used
        });
        assert!(
            second_tick > first_tick,
            "repeat lookup on cached None must refresh its LRU tick"
        );
        // Non-rich_text JSON must also parse to None rather than wrapping Block::Unknown.
        let non_rich_text = serde_json::json!({
            "type": "section",
            "text": { "type": "mrkdwn", "text": "hello" }
        });
        assert!(parse_cached_rich_text_block(&non_rich_text).is_none());

        // Reset and fill to exact BLOCKKIT_CACHE_CAP to verify incremental LRU eviction.
        RICH_TEXT_BLOCK_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.entries.clear();
            cache.tick = 0;
        });
        let raws: Vec<Json> = (0..=BLOCKKIT_CACHE_CAP)
            .map(|ix| {
                serde_json::json!({
                    "type": "rich_text",
                    "elements": [{
                        "type": "rich_text_section",
                        "elements": [{ "type": "text", "text": format!("rt-cache-{ix}") }]
                    }]
                })
            })
            .collect();
        let mut parsed = Vec::with_capacity(BLOCKKIT_CACHE_CAP);
        for raw in &raws[..BLOCKKIT_CACHE_CAP] {
            parsed.push(parse_cached_rich_text_block(raw).expect("valid rich_text"));
        }
        // Touch index 0 so index 1 becomes the oldest untouched entry.
        assert!(Rc::ptr_eq(
            &parsed[0],
            &parse_cached_rich_text_block(&raws[0]).expect("hit index 0")
        ));
        // Insert one more past BLOCKKIT_CACHE_CAP to trigger LRU eviction.
        let extra =
            parse_cached_rich_text_block(&raws[BLOCKKIT_CACHE_CAP]).expect("parse extra block");
        assert!(Rc::ptr_eq(
            &parsed[0],
            &parse_cached_rich_text_block(&raws[0]).expect("MRU index 0 kept")
        ));
        assert!(Rc::ptr_eq(
            &parsed[BLOCKKIT_CACHE_CAP - 1],
            &parse_cached_rich_text_block(&raws[BLOCKKIT_CACHE_CAP - 1])
                .expect("newest prior entry kept")
        ));
        assert!(Rc::ptr_eq(
            &extra,
            &parse_cached_rich_text_block(&raws[BLOCKKIT_CACHE_CAP]).expect("extra entry kept")
        ));
        assert!(
            !Rc::ptr_eq(
                &parsed[1],
                &parse_cached_rich_text_block(&raws[1]).expect("re-parse evicted index 1")
            ),
            "oldest untouched rich_text entry must be evicted past BLOCKKIT_CACHE_CAP"
        );
    }

    #[test]
    fn table_block_cache_reuses_rc_is_collision_safe_and_parses_devin_scale_table() {
        TABLE_BLOCK_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.entries.clear();
            cache.tick = 0;
        });

        // Build a 44-row, 4-column Devin-like table with 166 rich_text cells + raw_text cells
        // + a malformed rich_text cell that must fall back to plain text.
        let mut rows = Vec::with_capacity(44);
        // Header row: 4 raw_text cells.
        rows.push(serde_json::json!([
            { "type": "raw_text", "text": "Service" },
            { "type": "raw_text", "text": "Status" },
            { "type": "raw_text", "text": "Latency" },
            { "type": "raw_text", "text": "Notes" }
        ]));
        let mut rich_count = 0usize;
        for r in 1..44usize {
            let mut cells = Vec::with_capacity(4);
            for c in 0..4usize {
                if rich_count < 166 {
                    rich_count += 1;
                    cells.push(serde_json::json!({
                        "type": "rich_text",
                        "elements": [{
                            "type": "rich_text_section",
                            "elements": [{ "type": "text", "text": format!("r{r}c{c}") }]
                        }]
                    }));
                } else if r == 43 && c == 3 {
                    // Malformed rich_text falls back to its plain `text` field.
                    cells.push(serde_json::json!({
                        "type": "rich_text",
                        "elements": "not-an-array",
                        "text": "fallback-plain"
                    }));
                } else {
                    cells.push(serde_json::json!({
                        "type": "raw_text",
                        "text": format!("plain-r{r}c{c}")
                    }));
                }
            }
            rows.push(Json::Array(cells));
        }

        let devin_table = serde_json::json!({
            "type": "table",
            "column_settings": [
                { "align": "left" },
                { "align": "center" },
                { "align": "right" },
                {}
            ],
            "rows": rows,
        });

        let parsed1 = parse_cached_table_block(&devin_table);
        let parsed2 = parse_cached_table_block(&devin_table);
        assert!(
            Rc::ptr_eq(&parsed1, &parsed2),
            "repeat parse_cached_table_block must return pointer-identical Rc<ParsedTable>"
        );
        assert_eq!(
            parsed1.alignments,
            vec![
                TableAlign::Left,
                TableAlign::Center,
                TableAlign::Right,
                TableAlign::Left,
            ]
        );
        assert_eq!(parsed1.rows.len(), 44);

        let parsed_rich = parsed1
            .rows
            .iter()
            .flatten()
            .filter(|cell| matches!(cell, ParsedTableCell::RichText(_)))
            .count();
        let parsed_plain = parsed1
            .rows
            .iter()
            .flatten()
            .filter(|cell| matches!(cell, ParsedTableCell::Plain(_)))
            .count();
        assert_eq!(parsed_rich, 166);
        assert_eq!(parsed_plain, 44 * 4 - 166);
        assert!(matches!(
            &parsed1.rows[43][3],
            ParsedTableCell::Plain(text) if text.as_ref() == "fallback-plain"
        ));

        // Distinct table gets a distinct Rc<ParsedTable>.
        let other_table = serde_json::json!({
            "type": "table",
            "column_settings": [{ "align": "right" }],
            "rows": [[{ "type": "raw_text", "text": "only" }]],
        });
        let other_parsed = parse_cached_table_block(&other_table);
        assert!(!Rc::ptr_eq(&parsed1, &other_parsed));
        assert_eq!(other_parsed.alignments, vec![TableAlign::Right]);
        assert_eq!(other_parsed.rows.len(), 1);

        // Hash-collision safety: even if an entry with a different raw Json sits under the same
        // hash slot, equality verification must reject the stale entry and re-parse.
        let collision_key = json_hash(&other_table);
        TABLE_BLOCK_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            let next_tick = cache.tick + 1;
            cache.entries.insert(
                collision_key,
                CachedJsonEntry {
                    raw: devin_table.clone(),
                    parsed: parsed1.clone(),
                    last_used: next_tick,
                },
            );
        });
        let recovered = parse_cached_table_block(&other_table);
        assert!(!Rc::ptr_eq(&parsed1, &recovered));
        assert_eq!(recovered.rows.len(), 1);
        assert!(matches!(
            &recovered.rows[0][0],
            ParsedTableCell::Plain(text) if text.as_ref() == "only"
        ));
    }

    #[test]
    fn data_table_block_cache_reuses_rc_and_parses_object_and_array_rows() {
        DATA_TABLE_BLOCK_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.entries.clear();
            cache.tick = 0;
        });

        let raw = serde_json::json!({
            "type": "data_table",
            "columns": [
                { "key": "svc", "label": "Service" },
                { "key": "ok", "label": "Healthy" },
                { "key": "note", "label": "Note" }
            ],
            "rows": [
                {
                    "svc": "api",
                    "ok": true,
                    "note": { "type": "mrkdwn", "text": "*fast*", "verbatim": true }
                },
                [
                    { "type": "plain_text", "text": "worker" },
                    42,
                    null
                ]
            ]
        });

        let p1 = parse_cached_data_table_block(&raw);
        let p2 = parse_cached_data_table_block(&raw);
        assert!(Rc::ptr_eq(&p1, &p2));
        assert_eq!(p1.headers.len(), 3);
        assert_eq!(p1.headers[0].as_ref(), "Service");
        assert_eq!(p1.rows.len(), 2);
        assert!(matches!(&p1.rows[0][0], ParsedDataTableCell::Plain(s) if s.as_ref() == "api"));
        assert!(matches!(&p1.rows[0][1], ParsedDataTableCell::Literal(s) if s.as_ref() == "true"));
        assert!(matches!(
            &p1.rows[0][2],
            ParsedDataTableCell::TextObjectMrkdwn { text, verbatim: true } if text.as_ref() == "*fast*"
        ));
        assert!(matches!(
            &p1.rows[1][0],
            ParsedDataTableCell::TextObjectPlain(s) if s.as_ref() == "worker"
        ));
        assert!(matches!(&p1.rows[1][1], ParsedDataTableCell::Literal(s) if s.as_ref() == "42"));
        assert!(matches!(&p1.rows[1][2], ParsedDataTableCell::Empty));
    }

    #[test]
    fn blockkit_cache_holds_over_350_distinct_entries_without_eviction() {
        const { assert!(BLOCKKIT_CACHE_CAP >= 2048) };
        RICH_TEXT_BLOCK_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.entries.clear();
            cache.tick = 0;
        });

        let count = 400usize;
        let raws: Vec<Json> = (0..count)
            .map(|ix| {
                serde_json::json!({
                    "type": "rich_text",
                    "elements": [{
                        "type": "rich_text_section",
                        "elements": [{ "type": "text", "text": format!("bk-cell-{ix}") }]
                    }]
                })
            })
            .collect();
        let first: Vec<Rc<Block>> = raws
            .iter()
            .map(|raw| parse_cached_rich_text_block(raw).expect("valid rich_text"))
            .collect();
        for (ix, raw) in raws.iter().enumerate() {
            let hit = parse_cached_rich_text_block(raw).expect("cached rich_text");
            assert!(
                Rc::ptr_eq(&first[ix], &hit),
                "BLOCKKIT_CACHE_CAP must retain entry {ix} of {count} without evicting"
            );
        }
    }
}

#[cfg(test)]
pub(crate) fn build_devin_table_json(row_count: usize) -> Json {
    let mut rows = Vec::with_capacity(row_count);
    rows.push(serde_json::json!([
        { "type": "raw_text", "text": "Service" },
        { "type": "raw_text", "text": "Status" },
        { "type": "raw_text", "text": "Endpoint" },
        { "type": "raw_text", "text": "Notes" }
    ]));
    for r in 1..row_count {
        rows.push(serde_json::json!([
            {
                "type": "rich_text",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [{ "type": "text", "text": format!("Service alpha row {r}") }]
                }]
            },
            { "type": "raw_text", "text": "Healthy" },
            {
                "type": "rich_text",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [{
                        "type": "link",
                        "url": format!("https://example.com/row/{r}"),
                        "text": format!("Open row {r} details")
                    }]
                }]
            },
            {
                "type": "rich_text",
                "elements": [{
                    "type": "rich_text_section",
                    "elements": [{ "type": "text", "text": format!("Latency {r}ms steady") }]
                }]
            }
        ]));
    }
    serde_json::json!({
        "type": "table",
        "column_settings": [
            { "align": "left" },
            { "align": "center" },
            { "align": "left" },
            { "align": "right" }
        ],
        "rows": rows
    })
}

#[cfg(test)]
mod virtual_table_tests {
    use super::*;

    #[gpui::test]
    fn virtual_table_virtualizes_rows_scrolls_clicks_links_and_participates_in_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{
            Context, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
            Render, point,
        };
        use gpui_kit::base::{Root, TextSelection};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        blocks::clear_virtual_table_height_cache();

        let fixtures = Arc::new(crate::fixtures::load());
        let ts = Ts::from("1700000999.000044");
        let parsed = parse_cached_table_block(&build_devin_table_json(44));
        assert_eq!(parsed.rows.len(), 44);
        assert_eq!(parsed.row_rich_prefix.len(), 45);
        assert_eq!(parsed.row_rich_prefix[44], 43 * 3);

        let clicked: Rc<RefCell<Vec<LinkTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let clicked_for_handler = Rc::clone(&clicked);
        let handler: LinkHandler = Rc::new(move |target, _, _| {
            clicked_for_handler.borrow_mut().push(target);
        });

        struct VirtualTableHost {
            pane: crate::messages::SelectionPaneId,
            fixtures: Arc<Fixtures>,
            ts: Ts,
            parsed: Rc<ParsedTable>,
            links: LinkHandler,
            scroll_y: Pixels,
            width: Pixels,
            mounted: bool,
        }

        impl Render for VirtualTableHost {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let app: &App = cx;
                let kcx = KitCx::new(&self.fixtures, None, &self.ts).with_links(self.links.clone());
                crate::messages::with_selection_pane(
                    self.pane,
                    div()
                        .w(self.width)
                        .h(px(300.))
                        .overflow_hidden()
                        .when(self.mounted, |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .mt(-self.scroll_y)
                                    .child(render_parsed_table_block(&self.parsed, 0, &kcx, app)),
                            )
                        }),
                )
            }
        }

        let reset_telemetry = || {
            blocks::VIRTUAL_TABLE_TELEMETRY.with(|t| {
                *t.borrow_mut() = blocks::VirtualTableTelemetry::default();
            });
        };
        let snapshot_telemetry = || {
            blocks::VIRTUAL_TABLE_TELEMETRY.with(|t| {
                let t = t.borrow();
                (
                    t.measured_rows,
                    t.prepainted_rows.clone(),
                    t.painted_rows,
                    t.last_bounds,
                    t.row_heights.clone(),
                )
            })
        };

        let mut host_entity: Option<Entity<VirtualTableHost>> = None;
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| VirtualTableHost {
                pane: crate::messages::SelectionPaneId::new(),
                fixtures: Arc::clone(&fixtures),
                ts: ts.clone(),
                parsed: Rc::clone(&parsed),
                links: handler.clone(),
                scroll_y: px(0.),
                width: px(760.),
                mounted: true,
            });
            host_entity = Some(host.clone());
            Root::new(host, window, cx)
        });
        let host = host_entity.expect("VirtualTableHost entity created");
        vcx.run_until_parked();

        // 1. Cold first draw populates cached row heights; second steady-state draw is O(1) in
        //    request_layout and builds/paints only the visible slice (~8-12 rows, NOT all 44).
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, bounds_opt, row_heights) = snapshot_telemetry();
        let top_bounds = bounds_opt.expect("virtual table bounds recorded");
        assert!(
            top_bounds.size.height > px(1000.),
            "44-row table total layout height must span all rows (> 1000px), got {:?}",
            top_bounds.size.height
        );
        assert_eq!(row_heights.len(), 44);
        assert_eq!(
            measured, 0,
            "steady-state draw must hit cached row heights without re-measuring"
        );
        assert!(
            (4..=16).contains(&prepainted.len()),
            "only visible rows in 300px viewport should be built, got {} ({:?})",
            prepainted.len(),
            prepainted
        );
        assert_eq!(painted, prepainted.len());
        assert!(prepainted.contains(&0), "header row 0 must be visible");
        assert!(
            !prepainted.contains(&43),
            "bottom row 43 must be culled at scroll_y=0"
        );

        // 2. Scroll down to reveal row 40 near the top of the viewport, verify O(1) layout +
        //    middle/bottom virtualization, and click the scrolled-in row's rich_text link.
        let target_row = 40usize;
        let y_in_table = row_heights[..target_row]
            .iter()
            .copied()
            .fold(px(0.), |acc, h| acc + h);
        let scroll_down = (y_in_table - px(80.)).max(px(0.));
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.scroll_y = scroll_down;
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, scrolled_bounds_opt, _) = snapshot_telemetry();
        let scrolled_bounds = scrolled_bounds_opt.expect("scrolled bounds recorded");
        assert_eq!(measured, 0, "scrolling must not re-measure rows");
        assert!(
            (4..=16).contains(&prepainted.len()),
            "scrolled viewport should only build visible rows, got {} ({:?})",
            prepainted.len(),
            prepainted
        );
        assert_eq!(painted, prepainted.len());
        assert!(
            !prepainted.contains(&0),
            "header row 0 scrolled out of view must be culled"
        );
        assert!(
            prepainted.contains(&target_row),
            "target row {target_row} must be visible after scrolling down"
        );

        let link_pt = point(
            scrolled_bounds.origin.x + scrolled_bounds.size.width * 0.5 + px(24.),
            scrolled_bounds.origin.y + y_in_table + row_heights[target_row] / 2.,
        );
        assert!(
            link_pt.y > px(0.) && link_pt.y < px(300.),
            "target link point must lie inside the 300px viewport, got {:?}",
            link_pt
        );
        vcx.simulate_event(MouseDownEvent {
            position: link_pt,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            position: link_pt,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
        });
        assert!(
            clicked.borrow().contains(&LinkTarget::Url(
                format!("https://example.com/row/{target_row}").into()
            )),
            "clicking scrolled-into-view rich_text link must route target, got {:?}",
            clicked.borrow()
        );

        // 3. Scroll completely past the table: off-screen table builds ZERO rows.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.scroll_y = top_bounds.size.height + px(400.);
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, _, _) = snapshot_telemetry();
        assert_eq!(measured, 0);
        assert!(
            prepainted.is_empty(),
            "completely off-screen table must prepaint 0 rows, got {:?}",
            prepainted
        );
        assert_eq!(painted, 0);

        // 4. Scroll back to top and drag-select text in row 1: while TextSelection::has_selection
        //    is true, all 44 rows participate cleanly; clearing selection restores virtualization.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.scroll_y = px(0.);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        let row1_y = top_bounds.origin.y + row_heights[0] + row_heights[1] / 2.;
        let drag_start = point(top_bounds.origin.x + px(14.), row1_y);
        let drag_end = point(top_bounds.origin.x + px(110.), row1_y);
        vcx.simulate_event(MouseDownEvent {
            position: drag_start,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: drag_end,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        vcx.simulate_event(MouseUpEvent {
            position: drag_end,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 1,
        });

        let has_sel = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            reset_telemetry();
            let _ = window.draw(cx);
            TextSelection::has_selection(window, cx)
        });
        let (measured, prepainted, _, _, _) = snapshot_telemetry();
        assert!(has_sel, "dragging across row 1 must activate TextSelection");
        assert_eq!(measured, 0);
        assert_eq!(
            prepainted.len(),
            44,
            "all 44 rows must participate in prepaint while TextSelection is active"
        );

        // 5. Clearing selection schedules a `refresh_window_on_change` redraw when `vcx.update`
        //    flushes effects; drain it before measuring the restored virtualized draw.
        vcx.update(|window, cx| {
            TextSelection::clear(window, cx);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        let cleared_sel = vcx.update(|window, cx| {
            reset_telemetry();
            let _ = window.draw(cx);
            TextSelection::has_selection(window, cx)
        });
        let (measured, prepainted, _, _, _) = snapshot_telemetry();
        assert!(
            !cleared_sel,
            "TextSelection::clear must deactivate selection"
        );
        assert_eq!(measured, 0);
        assert!(
            (4..=16).contains(&prepainted.len()),
            "clearing selection must restore row virtualization, got {}",
            prepainted.len()
        );

        // 6. Replacing `host.fixtures` with a new `Arc::new(...)` snapshot (`!shares_data`)
        //    invalidates `VirtualTableState` and triggers a clean single 44-row re-measure,
        //    then returns to O(1) (`measured == 0`) on the next frame.
        let fresh_fixtures = Arc::new(crate::fixtures::load());
        assert!(
            !fixtures.shares_data(&fresh_fixtures),
            "fresh fixtures snapshot must not share data with the previous snapshot"
        );
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.fixtures = Arc::clone(&fresh_fixtures);
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, _, _, _, _) = snapshot_telemetry();
        assert_eq!(
            measured, 44,
            "replacing fixtures snapshot (!shares_data) must invalidate and re-measure all 44 rows once"
        );
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, _, _) = snapshot_telemetry();
        assert_eq!(
            measured, 0,
            "frame after fixtures re-measure must return to O(1) cached heights"
        );
        assert!(
            (4..=16).contains(&prepainted.len()),
            "post-invalidation steady-state draw must stay virtualized, got {}",
            prepainted.len()
        );
        assert_eq!(painted, prepainted.len());

        // 7. Changing display timezone or UI font invalidates `VirtualTableState` once, then
        //    returns to O(1) cached heights on the next frame.
        crate::messages::set_timezone_override(Some("Asia/Tokyo"));
        vcx.update(|window, cx| {
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, _, _, _, _) = snapshot_telemetry();
        assert_eq!(
            measured, 44,
            "changing display timezone must invalidate and re-measure all 44 rows once"
        );
        vcx.update(|window, cx| {
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, _, _, _, _) = snapshot_telemetry();
        assert_eq!(
            measured, 0,
            "frame after timezone re-measure must return to O(1) cached heights"
        );

        vcx.update(|window, cx| {
            crate::theme::set_font(0, cx);
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, _, _, _, _) = snapshot_telemetry();
        assert_eq!(
            measured, 44,
            "switching UI font must invalidate and re-measure all 44 rows once"
        );
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, _, _, before_unmount_bounds_opt, _) = snapshot_telemetry();
        let before_unmount_bounds =
            before_unmount_bounds_opt.expect("bounds recorded before unmount");
        assert_eq!(
            measured, 0,
            "frame after font re-measure must return to O(1) cached heights"
        );

        // 8. Unmounting & remounting `VirtualTableElement` (simulating `List` off-screen
        //    eviction of GPUI element state) hits `VIRTUAL_TABLE_HEIGHT_CACHE` with `measured == 0`
        //    and preserves exact cached height on its very first frame.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.mounted = false;
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, _, _) = snapshot_telemetry();
        assert_eq!(measured, 0);
        assert!(prepainted.is_empty());
        assert_eq!(painted, 0);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.mounted = true;
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, remount_bounds_opt, _) = snapshot_telemetry();
        let remount_bounds = remount_bounds_opt.expect("remounted virtual table bounds recorded");
        assert_eq!(
            measured, 0,
            "remounting after element_state eviction must hit VIRTUAL_TABLE_HEIGHT_CACHE with 0 row measurements"
        );
        assert_eq!(
            remount_bounds.size.height, before_unmount_bounds.size.height,
            "remounted table must preserve exact cached total height on its first frame"
        );
        assert!(
            (4..=16).contains(&prepainted.len()),
            "remounted table must stay virtualized on its first frame, got {}",
            prepainted.len()
        );
        assert_eq!(painted, prepainted.len());
        vcx.run_until_parked();

        // 9. Narrow pane (e.g. ThreadPanel at 380px): once measured, unmounting and remounting
        //    also hits `VIRTUAL_TABLE_HEIGHT_CACHE` at the real narrow width with `measured == 0`
        //    and zero 1-frame height jump.
        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.width = px(380.);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, _, _, narrow_bounds_opt, _) = snapshot_telemetry();
        let narrow_bounds = narrow_bounds_opt.expect("narrow virtual table bounds recorded");
        assert_eq!(measured, 0);
        assert!(
            narrow_bounds.size.width < px(400.),
            "narrow table bounds should reflect 380px host width, got {:?}",
            narrow_bounds.size.width
        );

        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.mounted = false;
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            host.update(cx, |h, cx| {
                h.mounted = true;
                cx.notify();
            });
            reset_telemetry();
            let _ = window.draw(cx);
        });
        let (measured, prepainted, painted, remount_narrow_opt, _) = snapshot_telemetry();
        let remount_narrow = remount_narrow_opt.expect("remounted narrow bounds recorded");
        assert_eq!(
            measured, 0,
            "remounting narrow table must hit VIRTUAL_TABLE_HEIGHT_CACHE without re-measuring"
        );
        assert_eq!(
            remount_narrow.size.height, narrow_bounds.size.height,
            "remounted narrow table must keep exact cached height on its first frame"
        );
        assert!(
            (2..=16).contains(&prepainted.len()),
            "remounted narrow table must stay virtualized, got {}",
            prepainted.len()
        );
        assert_eq!(painted, prepainted.len());

        crate::messages::set_timezone_override(None);
        blocks::clear_virtual_table_height_cache();
    }
}
