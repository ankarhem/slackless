//! The Activity page (the rail's Activity destination): Slack's own Activity inbox
//! (`activity.feed`, hydrated through `messages.list`), rendered full-width beside the rail
//! like the official app - a title, the All / DMs / Mentions / Threads tabs plus any
//! user-added views (Unreads, Reactions, sidebar sections, Starred) and a "+" menu, the
//! Unreads toggle and "Filter by" popover (DMs, Mentions, Threads, Reactions, Apps, VIP),
//! and rows with rose unread pills and a hover action bar, newest first.
//!
//! Data: live mode asks the core for Slack's feed ([`slackless_core::Command::FetchActivity`],
//! answered by [`slackless_core::Event::ActivityView`]); the boot fetch fills the rail and
//! dock badges before the page is ever opened. Fixture mode (no session) derives the rows
//! from the workspace fixtures in the same layout:
//! - mentions: messages by others that @-mention the signed-in user; unread when newer than
//!   the conversation's `last_read`;
//! - reactions: the signed-in user's messages that others reacted to; the newest two unread;
//! - threads: threads the signed-in user started or replied in whose latest reply is by
//!   someone else; unread.
//!
//! `ActivityFeed::new(Arc<Fixtures>, &mut App) -> Entity<ActivityFeed>` emits
//! `ActivityEvent::Open { channel, thread_ts }` (thread rows open their thread),
//! `ActivityEvent::Mark { entries, read }` (the read toggles), `ActivityEvent::Retry`,
//! `ActivityEvent::PopOut`, and `ActivityEvent::ViewsChanged` (persisted per workspace).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Edges, Entity, EventEmitter, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, anchored, deferred, div,
    px, relative,
};
use slackless_core::api::{ActivityEntry, ActivityFeed as SlackFeed, ActivityItem, ActivityKind};
use slackless_core::types::{ChannelId, ChannelSection, Message, SectionKind, Ts, UserId};

use crate::avatars::{author_avatar, user_chip};
use crate::emoji;
use crate::fixtures::Fixtures;
use crate::messages::{activity_stamp, memoized_preview, plain_text, render_preview};
use crate::sidebar::mentions_user;

/// Rows kept beyond Slack's page are dropped (bounded memory; a page holds ~50 and the
/// fixture workspace fewer still).
const MAX_ITEMS: usize = 200;

/// Reaction items marked unread in fixture mode (the newest ones).
const UNREAD_REACTIONS: usize = 2;

/// Where a live fetch stands; the rows stay visible across refreshes, so the states only
/// matter before the first page lands.
#[derive(Default)]
enum Load {
    #[default]
    Idle,
    Loading,
    Failed(String),
}

/// Fixed tabs always present on the Activity bar, matching Slack (`F-SHELL-046`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FixedTab {
    All,
    Dms,
    Mentions,
    Threads,
}

impl FixedTab {
    const ALL: [FixedTab; 4] = [
        FixedTab::All,
        FixedTab::Dms,
        FixedTab::Mentions,
        FixedTab::Threads,
    ];

    fn label(self) -> &'static str {
        match self {
            FixedTab::All => "All",
            FixedTab::Dms => "DMs",
            FixedTab::Mentions => "Mentions",
            FixedTab::Threads => "Threads",
        }
    }

    /// Small leading icon shown before DMs, Mentions, and Threads; none before All.
    fn icon(self) -> Option<IconName> {
        match self {
            FixedTab::All => None,
            FixedTab::Dms => Some(IconName::MessageCircle),
            FixedTab::Mentions => Some(IconName::AtSign),
            FixedTab::Threads => Some(IconName::MessageSquareText),
        }
    }

    fn admits(self, item: &Item) -> bool {
        match self {
            FixedTab::All => true,
            FixedTab::Dms => matches!(item.kind, ActivityKind::Dm | ActivityKind::App),
            FixedTab::Mentions => item.kind == ActivityKind::Mention,
            FixedTab::Threads => item.kind == ActivityKind::Thread,
        }
    }
}

/// User-added tabs shown after Threads and persisted per workspace (`bridge::ACTIVITY_VIEWS`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AddedView {
    Unreads,
    Reactions,
    Starred,
    Section {
        id: String,
        #[serde(default)]
        name: String,
    },
}

/// Decode persisted [`AddedView`] entries one item at a time, skipping unknown or malformed
/// variants (e.g. saved by a newer build before a downgrade) so surviving views still load.
pub(crate) fn decode_added_views(raw: &str) -> Option<Vec<AddedView>> {
    let items: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    Some(
        items
            .into_iter()
            .filter_map(|value| serde_json::from_value::<AddedView>(value).ok())
            .collect(),
    )
}

impl AddedView {
    /// Identity comparison ignoring cached fallback section names so renamed sections stay matched.
    fn same_view(&self, other: &Self) -> bool {
        match (self, other) {
            (AddedView::Unreads, AddedView::Unreads)
            | (AddedView::Reactions, AddedView::Reactions)
            | (AddedView::Starred, AddedView::Starred) => true,
            (AddedView::Section { id: a, .. }, AddedView::Section { id: b, .. }) => a == b,
            _ => false,
        }
    }

    fn label<'a>(&'a self, sections: &'a SectionIndex) -> &'a str {
        match self {
            AddedView::Unreads => "Unreads",
            AddedView::Reactions => "Reactions",
            AddedView::Starred => "Starred",
            AddedView::Section { id, name } => {
                let resolved = sections.section_name(id, name);
                if resolved.is_empty() { id } else { resolved }
            }
        }
    }

    fn icon(&self) -> IconName {
        match self {
            AddedView::Unreads => IconName::Inbox,
            AddedView::Reactions => IconName::FaceSlightlySmiling,
            AddedView::Starred => IconName::Star,
            AddedView::Section { .. } => IconName::Folder,
        }
    }

    fn tab_id(&self) -> SharedString {
        match self {
            AddedView::Unreads => SharedString::from("activity-tab-unreads"),
            AddedView::Reactions => SharedString::from("activity-tab-reactions"),
            AddedView::Starred => SharedString::from("activity-tab-starred"),
            AddedView::Section { id, .. } => SharedString::from(format!("activity-tab-sec-{id}")),
        }
    }

    fn admits(&self, item: &Item, sections: &SectionIndex) -> bool {
        match self {
            AddedView::Unreads => item.unread,
            AddedView::Reactions => item.kind == ActivityKind::Reaction,
            AddedView::Starred => sections.contains_starred(&item.channel),
            AddedView::Section { id, .. } => sections.contains_section(id, &item.channel),
        }
    }
}

/// The active tab on the Activity page: one of the four fixed tabs or an added view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActivityTab {
    Fixed(FixedTab),
    Added(AddedView),
}

impl ActivityTab {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (ActivityTab::Fixed(a), ActivityTab::Fixed(b)) => a == b,
            (ActivityTab::Added(a), ActivityTab::Added(b)) => a.same_view(b),
            _ => false,
        }
    }

    fn admits(&self, item: &Item, sections: &SectionIndex) -> bool {
        match self {
            ActivityTab::Fixed(tab) => tab.admits(item),
            ActivityTab::Added(view) => view.admits(item, sections),
        }
    }
}

/// Checked kinds and VIP filter from the toolbar's "Filter by" popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FilterBy {
    pub dms: bool,
    pub mentions: bool,
    pub threads: bool,
    pub reactions: bool,
    pub apps: bool,
    pub vip: bool,
}

impl FilterBy {
    fn has_kind_filter(self) -> bool {
        self.dms || self.mentions || self.threads || self.reactions || self.apps
    }

    fn is_active(self) -> bool {
        self.has_kind_filter() || self.vip
    }

    fn admits_kind(self, kind: ActivityKind) -> bool {
        if !self.has_kind_filter() {
            return true;
        }
        match kind {
            ActivityKind::Dm => self.dms,
            ActivityKind::Mention => self.mentions,
            ActivityKind::Thread => self.threads,
            ActivityKind::Reaction => self.reactions,
            ActivityKind::App => self.apps,
            ActivityKind::Channel | ActivityKind::Unknown => false,
        }
    }
}

/// Precomputed sidebar-section lookup derived when the workspace snapshot changes, so rendering
/// and filtering never walk sections or conversations per frame.
#[derive(Default)]
struct SectionIndex {
    /// Custom (`Standard`) sections and `"Starred"` (`Stars`) in snapshot display order.
    suggestions: Vec<AddedView>,
    /// Conversation membership per custom section id.
    channels_by_section: HashMap<String, HashSet<ChannelId>>,
    /// Display name and optional emoji shortcode per custom section id.
    meta_by_section: HashMap<String, (String, String)>,
    /// Starred conversations across every `SectionKind::Stars` section in the snapshot.
    starred: HashSet<ChannelId>,
}

impl SectionIndex {
    fn from_sections(sections: &[ChannelSection]) -> Self {
        let mut index = Self::default();
        let mut saw_stars = false;
        for section in sections {
            match section.kind {
                SectionKind::Stars => {
                    index.starred.extend(section.channel_ids.iter().cloned());
                    if !saw_stars {
                        saw_stars = true;
                        index.suggestions.push(AddedView::Starred);
                    }
                }
                SectionKind::Standard if !section.id.is_empty() && !section.name.is_empty() => {
                    let members: HashSet<ChannelId> = section.channel_ids.iter().cloned().collect();
                    index
                        .channels_by_section
                        .insert(section.id.clone(), members);
                    index.meta_by_section.insert(
                        section.id.clone(),
                        (section.name.clone(), section.emoji.clone()),
                    );
                    index.suggestions.push(AddedView::Section {
                        id: section.id.clone(),
                        name: section.name.clone(),
                    });
                }
                _ => {}
            }
        }
        index
    }

    fn contains_starred(&self, channel: &ChannelId) -> bool {
        self.starred.contains(channel)
    }

    fn contains_section(&self, section_id: &str, channel: &ChannelId) -> bool {
        self.channels_by_section
            .get(section_id)
            .is_some_and(|set| set.contains(channel))
    }

    fn has_section(&self, section_id: &str) -> bool {
        self.meta_by_section.contains_key(section_id)
    }

    fn section_name<'a>(&'a self, section_id: &str, fallback: &'a str) -> &'a str {
        self.meta_by_section
            .get(section_id)
            .map(|(name, _)| name.as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(fallback)
    }

    fn section_emoji(&self, section_id: &str) -> Option<&str> {
        self.meta_by_section
            .get(section_id)
            .map(|(_, emoji)| emoji.as_str())
            .filter(|emoji| !emoji.is_empty())
    }
}

/// Items offered in the "+" ("Add new view") menu, excluding views already added.
#[derive(Debug, Default, PartialEq, Eq)]
struct AddViewSuggestions {
    defaults: Vec<AddedView>,
    sidebar: Vec<AddedView>,
}

fn add_view_suggestions(sections: &SectionIndex, added: &[AddedView]) -> AddViewSuggestions {
    let not_added = |candidate: &AddedView| !added.iter().any(|known| known.same_view(candidate));
    let defaults = [AddedView::Unreads, AddedView::Reactions]
        .into_iter()
        .filter(&not_added)
        .collect();
    let sidebar = sections
        .suggestions
        .iter()
        .filter(|view| not_added(view))
        .cloned()
        .collect();
    AddViewSuggestions { defaults, sidebar }
}

/// The context line under a row's body.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowContext {
    /// "@ Mention in # eng-order-public thread".
    Mention { label: String, thread: bool },
    /// "Thread in # channel".
    Thread { label: String },
    /// "Direct message".
    Dm,
    /// "App".
    App,
    /// "# channel" (channel activity and reactions).
    Channel { label: String },
}

/// One row, live or fixture-derived; every field the page renders.
#[derive(Clone)]
struct Item {
    /// Precomputed stable row identity so `render` never rebuilds it per row or click handler.
    id: ItemId,
    kind: ActivityKind,
    channel: ChannelId,
    /// Thread root, for thread rows (opens the thread panel).
    thread_ts: Option<Ts>,
    /// When the row's message happened (the stamp).
    ts: Ts,
    /// When the activity entry landed in the feed (sorting and day grouping).
    feed_ts: Ts,
    /// The `activity.markRead` handles; `None` for fixture rows (nothing to mark).
    entry: Option<ActivityEntry>,
    /// Who the row is about (the mentioning author, the reactor).
    actor: Option<UserId>,
    /// Display name when no profile resolves.
    actor_label: String,
    /// Precomputed base author/reactor name for avatar initials (without `" +N"`).
    base_author: SharedString,
    /// Precomputed row author line (`base_author`, or `"{base_author} +N"` when `extra_actors > 0`).
    author_line: SharedString,
    /// Additional reactors (reaction rows) or other participants (thread rows), rendered as
    /// `" +N"` after the author name when non-zero.
    extra_actors: u32,
    /// The reaction shortcode, for reaction rows and popout snapshots.
    reaction: Option<String>,
    /// Precomputed semibold body for reaction rows (`"Reacted 👍 to: …"`).
    reaction_body: Option<SharedString>,
    context: RowContext,
    /// The body, as mrkdwn.
    text: String,
    unread: bool,
    /// The unread pill's count (0 renders a dot).
    count: u32,
    /// The message the row points at: the avatar/name source, the live body, and reaction pills.
    message: Option<Message>,
}

/// Stable per-row identity so rows sharing `(channel, ts, thread_ts)` (e.g. multiple reactions
/// on the same message, or a mention + thread reply) never collide on click or mark-read.
/// Reference-counted so cloning into row click handlers during `render` allocates nothing.
#[derive(Clone, PartialEq, Eq)]
struct ItemId(Arc<ItemIdData>);

#[derive(PartialEq, Eq)]
struct ItemIdData {
    entry_key: Option<String>,
    kind: ActivityKind,
    channel: ChannelId,
    ts: Ts,
    thread_ts: Option<Ts>,
    actor: Option<UserId>,
    reaction: Option<String>,
}

impl ItemId {
    fn new(
        entry_key: Option<String>,
        kind: ActivityKind,
        channel: ChannelId,
        ts: Ts,
        thread_ts: Option<Ts>,
        actor: Option<UserId>,
        reaction: Option<String>,
    ) -> Self {
        Self(Arc::new(ItemIdData {
            entry_key,
            kind,
            channel,
            ts,
            thread_ts,
            actor,
            reaction,
        }))
    }

    fn matches(&self, target: &Self) -> bool {
        if let Some(key) = &target.0.entry_key {
            self.0.entry_key.as_deref() == Some(key.as_str())
        } else {
            self.0 == target.0
        }
    }
}

impl Item {
    fn refresh_author_lines(&mut self, fixtures: &Fixtures) {
        let base = if self.kind == ActivityKind::Reaction {
            if !self.actor_label.is_empty() {
                SharedString::from(self.actor_label.clone())
            } else if let Some(user) = self.actor.as_ref() {
                SharedString::from(fixtures.user_name(user).to_owned())
            } else {
                SharedString::default()
            }
        } else if let Some(name) = self.message.as_ref().and_then(|m| m.username.as_deref())
            && !name.is_empty()
        {
            SharedString::from(name.to_owned())
        } else if let Some(user) = self.actor_user() {
            SharedString::from(fixtures.user_name(user).to_owned())
        } else {
            SharedString::from(self.actor_label.clone())
        };
        self.author_line = if self.extra_actors > 0 && !base.is_empty() {
            SharedString::from(format!("{base} +{}", self.extra_actors))
        } else {
            base.clone()
        };
        self.base_author = base;
    }

    /// The body text rendered for the row (live rows store it on `message.text`, fixture rows
    /// on `text`).
    fn body(&self) -> &str {
        self.message
            .as_ref()
            .filter(|message| !message.text.is_empty())
            .map_or(self.text.as_str(), |message| message.text.as_str())
    }

    /// When the activity happened, as the row's stamp: the feed time, which for a reaction is
    /// when it was added ("19 mins"), not when the reacted-to message was sent.
    fn stamp(&self, clock_24h: bool) -> String {
        activity_stamp(&self.feed_ts, clock_24h)
    }

    /// The user responsible for this activity row. For reactions, `message.user` is the author of
    /// the reacted-to message (typically self), so the reactor (`self.actor`) must take priority.
    fn actor_user(&self) -> Option<&UserId> {
        if self.kind == ActivityKind::Reaction {
            self.actor.as_ref()
        } else {
            self.message
                .as_ref()
                .and_then(|message| message.user.as_ref())
                .or(self.actor.as_ref())
        }
    }
}

pub enum ActivityEvent {
    /// A row was clicked: open its conversation (its thread for thread rows).
    Open {
        channel: ChannelId,
        thread_ts: Option<Ts>,
    },
    /// A row's read state was toggled; live mode forwards this to the core.
    Mark {
        entries: Vec<ActivityEntry>,
        read: bool,
    },
    /// The error state's Retry: fetch the page again.
    Retry,
    /// Open the Activity feed in a standalone pop-out window (`F-SHELL-149`).
    PopOut,
    /// User added or removed a view tab; root persists `added_views()` per workspace.
    ViewsChanged,
}

pub struct ActivityFeed {
    /// Re-renders the page once a minute so "Just now" and "N mins" stamps move on, as
    /// Slack's do.
    _tick: gpui_kit::gpui::Task<()>,
    fixtures: Arc<Fixtures>,
    sections: SectionIndex,
    items: Vec<Item>,
    /// Cached unread row count across `items`, kept in sync whenever `items` or a row's unread
    /// flag changes so `tabs()` and badge sync never walk every item per frame.
    unread_count: u32,
    /// Precomputed indices into `items` for the active tab, Unreads toggle, and Filter by state;
    /// refreshed on state/feed/snapshot changes so `render` allocates no list per frame.
    visible_cache: Vec<usize>,
    active_tab: ActivityTab,
    added_views: Vec<AddedView>,
    unreads_only: bool,
    filters: FilterBy,
    filter_popover_open: bool,
    vips: Vips,
    load: Load,
    /// Keyboard-selected visible row index (`Up` / `Down` / `Enter` in Activity).
    selected: Option<usize>,
}

impl EventEmitter<ActivityEvent> for ActivityFeed {}

impl ActivityFeed {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<ActivityFeed> {
        cx.new(|cx| {
            let sections = SectionIndex::from_sections(&fixtures.sections);
            let items = if fixtures.sample {
                fixture_items(&fixtures)
            } else {
                Vec::new()
            };
            let mut feed = ActivityFeed {
                _tick: cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(60))
                            .await;
                        if this.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    }
                }),
                fixtures,
                sections,
                items,
                unread_count: 0,
                visible_cache: Vec::new(),
                active_tab: ActivityTab::Fixed(FixedTab::All),
                added_views: Vec::new(),
                unreads_only: false,
                filters: FilterBy::default(),
                filter_popover_open: false,
                vips: Vips::default(),
                load: Load::Idle,
                selected: None,
            };
            feed.recompute_unread_count();
            feed.rebuild_visible();
            feed
        })
    }

    fn recompute_unread_count(&mut self) {
        self.unread_count = self.items.iter().filter(|item| item.unread).count() as u32;
    }

    /// Drop `Section` views whose section no longer exists once the snapshot's sections are known,
    /// adopt renamed section names, and fall back to `All` if the active tab disappeared. Returns
    /// `true` when `added_views` was modified so callers can persist the updated list.
    fn reconcile_section_views(&mut self) -> bool {
        let mut changed = false;
        if !self.fixtures.sections.is_empty() {
            let before = self.added_views.len();
            self.added_views.retain(|view| match view {
                AddedView::Section { id, .. } => self.sections.has_section(id),
                _ => true,
            });
            changed |= self.added_views.len() != before;
        }
        for view in &mut self.added_views {
            if let AddedView::Section { id, name } = view {
                let resolved = self.sections.section_name(id, name);
                if !resolved.is_empty() && resolved != name.as_str() {
                    *name = resolved.to_owned();
                    changed = true;
                }
            }
        }
        match &mut self.active_tab {
            ActivityTab::Added(active)
                if !self.added_views.iter().any(|known| known.same_view(active)) =>
            {
                self.active_tab = ActivityTab::Fixed(FixedTab::All);
            }
            ActivityTab::Added(AddedView::Section { id, name }) => {
                let resolved = self.sections.section_name(id, name);
                if !resolved.is_empty() && resolved != name.as_str() {
                    *name = resolved.to_owned();
                }
            }
            _ => {}
        }
        changed
    }

    /// Persisted user-added views for this workspace (`bridge::ACTIVITY_VIEWS`).
    pub(crate) fn added_views(&self) -> &[AddedView] {
        &self.added_views
    }

    /// Restore persisted user-added views for the active workspace.
    pub(crate) fn restore_added_views(&mut self, views: Vec<AddedView>, cx: &mut Context<Self>) {
        let mut deduped: Vec<AddedView> = Vec::with_capacity(views.len());
        for view in views {
            if !deduped.iter().any(|existing| existing.same_view(&view)) {
                deduped.push(view);
            }
        }
        self.added_views = deduped;
        let views_changed = self.reconcile_section_views();
        self.rebuild_visible();
        self.clamp_selection();
        if views_changed {
            cx.emit(ActivityEvent::ViewsChanged);
        }
        cx.notify();
    }

    /// Rebuild `visible_cache`, reset keyboard selection for the new view, and re-render.
    fn refresh_visible(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        self.rebuild_visible();
        cx.notify();
    }

    /// Switch the active tab (fixed or user-added view) and refresh visible rows.
    pub(crate) fn select_tab(&mut self, tab: ActivityTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        self.refresh_visible(cx);
    }

    /// Toggle the toolbar's Unreads filter and refresh visible rows.
    pub(crate) fn toggle_unreads(&mut self, cx: &mut Context<Self>) {
        self.unreads_only = !self.unreads_only;
        self.refresh_visible(cx);
    }

    /// Replace the "Filter by" popover state and refresh visible rows.
    pub(crate) fn set_filters(&mut self, filters: FilterBy, cx: &mut Context<Self>) {
        self.filters = filters;
        self.refresh_visible(cx);
    }

    /// Add a view tab after Threads (no-op if already present) and select it.
    pub(crate) fn add_view(&mut self, view: AddedView, cx: &mut Context<Self>) {
        let changed = !self
            .added_views
            .iter()
            .any(|existing| existing.same_view(&view));
        if changed {
            self.added_views.push(view.clone());
        }
        self.active_tab = ActivityTab::Added(view);
        self.refresh_visible(cx);
        if changed {
            cx.emit(ActivityEvent::ViewsChanged);
        }
    }

    /// Remove a previously added view tab; falls back to `All` if it was active.
    pub(crate) fn remove_view(&mut self, view: &AddedView, cx: &mut Context<Self>) {
        let before = self.added_views.len();
        self.added_views.retain(|known| !known.same_view(view));
        if self.added_views.len() == before {
            return;
        }
        if matches!(&self.active_tab, ActivityTab::Added(active) if active.same_view(view)) {
            self.active_tab = ActivityTab::Fixed(FixedTab::All);
        }
        self.refresh_visible(cx);
        cx.emit(ActivityEvent::ViewsChanged);
    }

    /// Update the configured VIP list used by the "Filter by" VIP toggle (`F-SHELL-061`).
    pub fn set_vip_users(&mut self, vip_users: String, cx: &mut Context<Self>) {
        let vips = Vips::parse(&vip_users);
        if self.vips != vips {
            self.vips = vips;
            self.rebuild_visible();
            self.clamp_selection();
            cx.notify();
        }
    }

    fn rebuild_visible(&mut self) {
        visible_into(
            &self.items,
            &self.active_tab,
            self.unreads_only,
            self.filters,
            &self.sections,
            &self.vips,
            &self.fixtures,
            &mut self.visible_cache,
        );
    }

    fn clamp_selection(&mut self) {
        let count = self.visible_cache.len();
        self.selected = if count == 0 {
            None
        } else {
            self.selected.map(|pos| pos.min(count - 1))
        };
    }

    /// Snapshot of currently visible items for a popped-out Activity window (`F-SHELL-149`).
    pub fn snapshot_for_popout(
        &self,
        cx: &gpui_kit::gpui::App,
    ) -> Vec<crate::popout::PopoutActivityRow> {
        let clock_24h = crate::preferences::display_prefs(cx).clock_24h;
        self.visible_cache
            .iter()
            .map(|&ix| {
                let item = &self.items[ix];
                let title = item.author_line.to_string();
                let body_text = item.body();
                let body = match &item.reaction {
                    Some(emoji) if body_text.is_empty() => format!(":{emoji}:"),
                    Some(emoji) => format!(":{emoji}: {body_text}"),
                    None => body_text.to_owned(),
                };
                let place = self
                    .fixtures
                    .conversation(&item.channel)
                    .map(|c| self.fixtures.conversation_label(c))
                    .unwrap_or_else(|| item.channel.to_string());
                crate::popout::PopoutActivityRow {
                    channel: item.channel.clone(),
                    thread_ts: item.thread_ts.clone(),
                    title,
                    body,
                    context: format!("{place} · {}", item.stamp(clock_24h)),
                    unread: item.unread,
                }
            })
            .collect()
    }

    /// Move keyboard selection up or down across visible Activity items (`F-SHELL-276`).
    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.visible_cache.is_empty() {
            self.selected = None;
            return;
        }
        let last = self.visible_cache.len() - 1;
        let next = match self.selected.map(|pos| pos.min(last)) {
            Some(pos) if forward => (pos + 1).min(last),
            Some(pos) => pos.saturating_sub(1),
            None => 0,
        };
        self.selected = Some(next);
        cx.notify();
    }

    /// Open the currently keyboard-selected Activity item (`Enter`).
    pub fn open_selected(&mut self, cx: &mut Context<Self>) {
        if self.visible_cache.is_empty() {
            self.selected = None;
            return;
        }
        if let Some(pos) = self
            .selected
            .map(|pos| pos.min(self.visible_cache.len() - 1))
            && let Some(&ix) = self.visible_cache.get(pos)
        {
            self.open(ix, cx);
        }
    }

    /// Snapshot refresh: the fixture workspace rebuilds its rows; a live snapshot keeps
    /// Slack's feed and refreshes section membership, channel labels, and reaction bodies.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let same_data = self.fixtures.shares_data(&fixtures);
        self.fixtures = fixtures;
        if same_data && !self.fixtures.sample {
            return;
        }
        self.sections = SectionIndex::from_sections(&self.fixtures.sections);
        let views_changed = self.reconcile_section_views();
        if self.fixtures.sample {
            self.items = fixture_items(&self.fixtures);
            self.recompute_unread_count();
        } else {
            for item in &mut self.items {
                match &mut item.context {
                    RowContext::Mention { label, .. }
                    | RowContext::Thread { label }
                    | RowContext::Channel { label } => {
                        *label = channel_label(&self.fixtures, &item.channel);
                    }
                    RowContext::Dm | RowContext::App => {}
                }
                if item.kind == ActivityKind::Reaction {
                    item.reaction_body = Some(item_reaction_body(
                        item.reaction.as_deref(),
                        item.body(),
                        &self.fixtures,
                    ));
                } else if item.kind == ActivityKind::Thread {
                    item.extra_actors = thread_other_participants(
                        &item.channel,
                        item.thread_ts.as_ref(),
                        item.actor_user(),
                        item.message.as_ref(),
                        &self.fixtures,
                    );
                }
                item.refresh_author_lines(&self.fixtures);
            }
        }
        self.rebuild_visible();
        self.clamp_selection();
        if views_changed {
            cx.emit(ActivityEvent::ViewsChanged);
        }
        cx.notify();
    }

    /// Drop cached live activity rows when switching to another workspace so the outgoing
    /// workspace's feed, tabs, and unread badge never leak into the incoming workspace.
    pub fn clear_for_workspace(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.sections = SectionIndex::from_sections(&self.fixtures.sections);
        self.active_tab = ActivityTab::Fixed(FixedTab::All);
        self.added_views.clear();
        self.unreads_only = false;
        self.filters = FilterBy::default();
        self.filter_popover_open = false;
        self.load = Load::Idle;
        self.selected = None;
        if self.fixtures.sample {
            self.items = fixture_items(&self.fixtures);
        } else {
            self.items.clear();
        }
        self.recompute_unread_count();
        self.rebuild_visible();
        cx.notify();
    }

    /// A live fetch started; only the first page shows a loading state (refreshes keep the
    /// rows visible, while clearing any prior failure banner on Retry).
    pub fn start_loading(&mut self, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            self.load = Load::Loading;
            cx.notify();
        } else if matches!(self.load, Load::Failed(_)) {
            self.load = Load::Idle;
            cx.notify();
        }
    }

    /// Slack's page landed ([`slackless_core::Event::ActivityView`]).
    pub fn show_remote(&mut self, feed: SlackFeed, cx: &mut Context<Self>) {
        let selected_id = self
            .selected
            .and_then(|pos| self.visible_cache.get(pos).copied())
            .and_then(|ix| self.items.get(ix))
            .map(|item| item.id.clone());
        self.items = feed
            .items
            .into_iter()
            .map(|item| from_remote(item, &self.fixtures))
            .collect();
        // Sort newest-first by feed timestamp (so fresh reactions on older messages surface at the
        // top instead of getting buried or truncated), breaking ties by message timestamp.
        self.items
            .sort_by(|a, b| b.feed_ts.cmp(&a.feed_ts).then_with(|| b.ts.cmp(&a.ts)));
        self.items.truncate(MAX_ITEMS);
        self.recompute_unread_count();
        self.load = Load::Idle;
        self.rebuild_visible();
        self.selected = selected_id.and_then(|target| {
            self.visible_cache
                .iter()
                .position(|&ix| self.items[ix].id.matches(&target))
        });
        cx.notify();
    }

    /// A live fetch failed; the rows stay and the error shows until Retry.
    pub fn show_error(&mut self, text: &str, cx: &mut Context<Self>) {
        self.load = Load::Failed(text.to_owned());
        cx.notify();
    }

    /// Unread rows across every tab (the rail and dock badges).
    pub fn unread_count(&self) -> u32 {
        self.unread_count
    }

    fn item_index(&self, target: &ItemId) -> Option<usize> {
        self.items.iter().position(|item| item.id.matches(target))
    }

    fn toggle_read_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        if let Some(ix) = self.item_index(target) {
            self.toggle_read(ix, cx);
        }
    }

    fn open_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        if let Some(ix) = self.item_index(target) {
            self.open(ix, cx);
        }
    }

    fn toggle_read(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get_mut(ix) else {
            return;
        };
        item.unread = !item.unread;
        let now_unread = item.unread;
        let read = !now_unread;
        let entry = item.entry.clone();
        if now_unread {
            self.unread_count = self.unread_count.saturating_add(1);
        } else {
            self.unread_count = self.unread_count.saturating_sub(1);
        }
        if let Some(entry) = entry {
            cx.emit(ActivityEvent::Mark {
                entries: vec![entry],
                read,
            });
        }
        self.rebuild_visible();
        self.clamp_selection();
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn toggle_read_for_test(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.toggle_read(ix, cx);
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get_mut(ix) else {
            return;
        };
        let was_unread = item.unread;
        item.unread = false;
        let channel = item.channel.clone();
        let thread_ts = item.thread_ts.clone();
        let entry = if was_unread { item.entry.clone() } else { None };
        if was_unread {
            self.unread_count = self.unread_count.saturating_sub(1);
        }
        if let Some(entry) = entry {
            cx.emit(ActivityEvent::Mark {
                entries: vec![entry],
                read: true,
            });
        }
        cx.emit(ActivityEvent::Open { channel, thread_ts });
        self.rebuild_visible();
        self.clamp_selection();
        cx.notify();
    }

    /// Row `ix` of the feed; `is_selected` draws the keyboard selection.
    fn row(
        &self,
        ix: usize,
        is_selected: bool,
        clock_24h: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let item = &self.items[ix];
        let theme = cx.theme();
        let (dim, hover, fg, border) = (
            theme.muted_foreground,
            theme.accent,
            theme.foreground,
            theme.border,
        );
        let unread = item.unread;
        let base_name = item.base_author.as_ref();
        let author_line = item.author_line.clone();
        let avatar_key = item
            .actor
            .as_ref()
            .map_or(item.channel.as_str(), UserId::as_str);
        let fallback = Message::default();
        let avatar = if item.kind == ActivityKind::Reaction {
            if let Some(actor) = item.actor.as_ref() {
                user_chip(&self.fixtures, actor, 36.)
            } else {
                author_avatar(&self.fixtures, &fallback, avatar_key, base_name, 36.)
            }
        } else {
            author_avatar(
                &self.fixtures,
                item.message.as_ref().unwrap_or(&fallback),
                avatar_key,
                base_name,
                36.,
            )
        };
        let body = item.body();
        let reaction_pills = (item.kind == ActivityKind::Reaction)
            .then_some(item.message.as_ref())
            .flatten()
            .and_then(|msg| {
                crate::actions::reaction_chips(
                    &format!("activity-{ix}"),
                    &msg.reactions,
                    &self.fixtures,
                    None,
                    cx,
                )
            });
        let row_id = item.id.clone();
        let group = SharedString::from(format!("activity-group-{ix}"));
        let ring = cx.theme().ring;
        let body_el: AnyElement = if item.kind == ActivityKind::Reaction {
            let text = item.reaction_body.clone().unwrap_or_else(|| {
                item_reaction_body(item.reaction.as_deref(), body, &self.fixtures)
            });
            match reaction_image(item.reaction.as_deref(), &text, &self.fixtures) {
                Some((art, rest)) => h_flex()
                    .min_w_0()
                    .gap_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("Reacted")
                    .child(art.element(px(16.)))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(rest.trim_start().to_owned())),
                    )
                    .into_any_element(),
                None => div()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .line_clamp(2)
                    .overflow_hidden()
                    .child(text)
                    .into_any_element(),
            }
        } else {
            v_flex()
                .min_w_0()
                .line_clamp(2)
                // Inline link chips split the paragraph, so cap the height as well.
                .max_h(px(40.))
                .overflow_hidden()
                .children(snippet_lines(body).enumerate().map(|(n, line)| {
                    render_preview(
                        &memoized_preview(line, &self.fixtures, cx),
                        fg,
                        format!("activity-{ix}-{n}"),
                        cx,
                    )
                }))
                .into_any_element()
        };
        h_flex()
            .id(("activity-row", ix))
            .group(group.clone())
            .items_start()
            .gap_3()
            .px_4()
            .py_2()
            // Slack separates the items with hairlines.
            .border_b_1()
            .border_color(border)
            .when(is_selected, |row| {
                row.bg(hover).border_l_2().border_color(ring)
            })
            .cursor_pointer()
            .hover(|row| row.bg(hover))
            .child(avatar)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_baseline()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(if unread {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .child(author_line),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(dim)
                                    .child(item.stamp(clock_24h)),
                            ),
                    )
                    // Slack shows a semibold reaction summary for reactions, or the message's
                    // first two lines with line breaks kept for other rows.
                    .child(body_el)
                    .child(context_line(item, dim))
                    .children(reaction_pills),
            )
            .child(self.row_edge(ix, unread, row_id.clone(), cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_by_id(&row_id, cx);
            }))
    }

    /// The row's right edge: the unread pill (or dot) and the hover action bar.
    fn row_edge(
        &self,
        ix: usize,
        unread: bool,
        row_id: ItemId,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (badge_bg, badge_fg) = crate::theme::mention_badge(cx);
        // Slack counts an unread item as at least one; read items never show the unread pill.
        let item = &self.items[ix];
        let count = unread_badge_count(unread, item.count);
        v_flex()
            .flex_none()
            .items_end()
            .gap_1()
            .child(div().mt_1().when(count > 0, |pill| {
                pill.min_w(px(18.))
                    .h(px(18.))
                    .px_1()
                    .rounded_full()
                    .bg(badge_bg)
                    .text_color(badge_fg)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(count.to_string())
            }))
            .child(
                div()
                    .opacity(0.)
                    .group_hover(SharedString::from(format!("activity-group-{ix}")), |el| {
                        el.opacity(1.)
                    })
                    .child(
                        Button::new(("activity-read", ix))
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(if unread {
                                IconName::Check
                            } else {
                                IconName::Dot
                            })
                            .tooltip(if unread {
                                "Mark as read"
                            } else {
                                "Mark as unread"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_read_by_id(&row_id, cx);
                            })),
                    ),
            )
    }

    fn tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, accent, border) = (
            theme.foreground,
            theme.muted_foreground,
            theme.accent,
            theme.border,
        );
        let (badge_bg, _) = crate::theme::mention_badge(cx);
        let has_unreads = self.unread_count > 0;
        let this_for_add = cx.entity().downgrade();
        let add_btn = Button::new("activity-add-view")
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::Plus)
            .tooltip("Add new view")
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, cx| {
                let Some(feed) = this_for_add.upgrade() else {
                    return menu;
                };
                let (default_labels, sidebar_labels) = {
                    let guard = feed.read(cx);
                    let s = add_view_suggestions(&guard.sections, &guard.added_views);
                    let label_of = |view: AddedView| {
                        let label = view.label(&guard.sections).to_owned();
                        (view, label)
                    };
                    (
                        s.defaults.into_iter().map(&label_of).collect::<Vec<_>>(),
                        s.sidebar.into_iter().map(&label_of).collect::<Vec<_>>(),
                    )
                };
                if default_labels.is_empty() && sidebar_labels.is_empty() {
                    return menu.label("All suggested views added");
                }
                if !default_labels.is_empty() {
                    menu = menu.label("Default suggestions");
                    for (view, label) in &default_labels {
                        let target = this_for_add.clone();
                        let picked = view.clone();
                        menu = menu.item(
                            PopupMenuItem::new(label.clone())
                                .icon(view.icon())
                                .on_click(move |_, _, cx| {
                                    if let Some(feed) = target.upgrade() {
                                        feed.update(cx, |this, cx| {
                                            this.add_view(picked.clone(), cx);
                                        });
                                    }
                                }),
                        );
                    }
                }
                if !sidebar_labels.is_empty() {
                    if !default_labels.is_empty() {
                        menu = menu.separator();
                    }
                    menu = menu.label("Suggestions from your sidebar");
                    for (view, label) in sidebar_labels {
                        let target = this_for_add.clone();
                        let icon = view.icon();
                        menu = menu.item(PopupMenuItem::new(label).icon(icon).on_click(
                            move |_, _, cx| {
                                if let Some(feed) = target.upgrade() {
                                    feed.update(cx, |this, cx| {
                                        this.add_view(view.clone(), cx);
                                    });
                                }
                            },
                        ));
                    }
                }
                menu
            });

        let mut bar = h_flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px_2()
            .border_b_1()
            .border_color(border);

        for fixed in FixedTab::ALL {
            let tab = ActivityTab::Fixed(fixed);
            let active = self.active_tab.matches(&tab);
            bar = bar.child(
                h_flex()
                    .id(SharedString::from(format!(
                        "activity-tab-{}",
                        fixed.label()
                    )))
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if active { fg } else { dim })
                    .border_b_2()
                    .border_color(if active { accent } else { border })
                    .hover(|el| el.text_color(fg))
                    .children(fixed.icon().map(|icon| Icon::new(icon).size(px(14.))))
                    .child(fixed.label())
                    .when(fixed == FixedTab::All && has_unreads, |el| {
                        el.child(div().size(px(6.)).rounded_full().bg(badge_bg))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_tab(ActivityTab::Fixed(fixed), cx);
                    })),
            );
        }

        for view in &self.added_views {
            let tab = ActivityTab::Added(view.clone());
            let active = self.active_tab.matches(&tab);
            let label = view.label(&self.sections).to_owned();
            let leading: AnyElement = if let AddedView::Section { id, .. } = view
                && let Some(shortcode) = self.sections.section_emoji(id)
                && emoji::resolve(shortcode, &self.fixtures).is_known()
            {
                emoji::emoji_element(shortcode, &self.fixtures, px(14.))
            } else {
                Icon::new(view.icon()).size(px(14.)).into_any_element()
            };
            let select_view = view.clone();
            let remove_view = view.clone();
            let this_for_remove = cx.entity().downgrade();
            bar = bar.child(
                h_flex()
                    .id(view.tab_id())
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if active { fg } else { dim })
                    .border_b_2()
                    .border_color(if active { accent } else { border })
                    .hover(|el| el.text_color(fg))
                    .child(leading)
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_tab(ActivityTab::Added(select_view.clone()), cx);
                    }))
                    .context_menu(move |menu, _, _| {
                        let target = this_for_remove.clone();
                        let view = remove_view.clone();
                        menu.item(PopupMenuItem::new("Remove view").on_click(move |_, _, cx| {
                            if let Some(feed) = target.upgrade() {
                                feed.update(cx, |this, cx| this.remove_view(&view, cx));
                            }
                        }))
                    }),
            );
        }

        bar.child(div().pl_1().child(add_btn))
    }

    /// The toolbar row under the tabs: the Unreads toggle and Slack's filter button opening
    /// the "Filter by" popover.
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, border, accent) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.accent,
        );
        let unreads_on = self.unreads_only;
        let filter_on = self.filters.is_active();
        let popover = self.filter_popover_open.then(|| self.filter_popover(cx));
        h_flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .child(
                h_flex()
                    .id("activity-unreads")
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .border_1()
                    .border_color(if unreads_on { fg } else { border })
                    .text_color(if unreads_on { fg } else { dim })
                    .when(unreads_on, |chip| chip.bg(accent.opacity(0.35)))
                    .child(Icon::new(IconName::Inbox).size(px(14.)))
                    .child("Unreads")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_unreads(cx);
                    })),
            )
            .child(
                div()
                    .relative()
                    .child(
                        h_flex()
                            .id("activity-filter-btn")
                            .items_center()
                            .gap_1()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .border_1()
                            .border_color(if filter_on { fg } else { border })
                            .text_color(if filter_on { fg } else { dim })
                            .when(filter_on, |chip| chip.bg(accent.opacity(0.35)))
                            .hover(|chip| chip.text_color(fg))
                            .child(Icon::new(IconName::ListFilter).size(px(14.)))
                            .child(Icon::new(IconName::ChevronDown).size(px(12.)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.filter_popover_open = !this.filter_popover_open;
                                cx.notify();
                            })),
                    )
                    .children(popover.map(|panel| {
                        div().absolute().top(relative(1.)).left_0().mt_1().child(
                            deferred(
                                anchored()
                                    .snap_to_window_with_margin(Edges::all(px(8.)))
                                    .child(panel),
                            )
                            .with_priority(1),
                        )
                    })),
            )
    }

    /// Slack's "Filter by" popover: kind checkboxes (DMs, Mentions, Threads, Reactions, Apps)
    /// and an "Additional Filters" section with VIP.
    fn filter_popover(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, dim, border, popover_bg, hover, link) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.popover,
            theme.accent,
            theme.link,
        );
        let filters = self.filters;
        type Flag = fn(&mut FilterBy) -> &mut bool;
        let kind_rows: [(&'static str, &'static str, bool, Flag); 5] = [
            ("activity-filter-dms", "DMs", filters.dms, |f| &mut f.dms),
            (
                "activity-filter-mentions",
                "Mentions",
                filters.mentions,
                |f| &mut f.mentions,
            ),
            ("activity-filter-threads", "Threads", filters.threads, |f| {
                &mut f.threads
            }),
            (
                "activity-filter-reactions",
                "Reactions",
                filters.reactions,
                |f| &mut f.reactions,
            ),
            ("activity-filter-apps", "Apps", filters.apps, |f| {
                &mut f.apps
            }),
        ];
        let checkbox_row = |id: &'static str,
                            label: &'static str,
                            checked: bool,
                            field: Flag,
                            cx: &mut Context<Self>| {
            let this = cx.entity().downgrade();
            h_flex()
                .px_1p5()
                .py_1()
                .rounded_md()
                .hover(move |row| row.bg(hover))
                .child(Checkbox::new(id).label(label).checked(checked).on_click(
                    move |next, _, cx| {
                        if let Some(feed) = this.upgrade() {
                            feed.update(cx, |this, cx| {
                                let mut next_filters = this.filters;
                                *field(&mut next_filters) = *next;
                                this.set_filters(next_filters, cx);
                            });
                        }
                    },
                ))
        };

        let mut panel = v_flex()
            .id("activity-filter-popover")
            .w(px(220.))
            .p_2()
            .gap_0p5()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover_bg)
            .shadow_md()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px_1p5()
                    .pb_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg)
                            .child("Filter by"),
                    )
                    .when(filters.is_active(), |hdr| {
                        hdr.child(
                            div()
                                .id("activity-filter-clear")
                                .text_xs()
                                .text_color(link)
                                .cursor_pointer()
                                .hover(|el| el.underline())
                                .child("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_filters(FilterBy::default(), cx);
                                })),
                        )
                    }),
            );
        for (id, label, checked, field) in kind_rows {
            panel = panel.child(checkbox_row(id, label, checked, field, cx));
        }
        panel
            .child(div().my_1().h(px(1.)).bg(border))
            .child(
                div()
                    .px_1p5()
                    .pt_0p5()
                    .pb_0p5()
                    .text_xs()
                    .text_color(dim)
                    .child("Additional Filters"),
            )
            .child(checkbox_row(
                "activity-filter-vip",
                "VIP",
                filters.vip,
                |f| &mut f.vip,
                cx,
            ))
    }
}

impl Render for ActivityFeed {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, border) = (theme.foreground, theme.muted_foreground, theme.border);
        let clock_24h = crate::preferences::display_prefs(cx).clock_24h;
        let selected = self
            .selected
            .and_then(|pos| self.visible_cache.get(pos).copied());
        let empty = self.visible_cache.is_empty();
        let page = v_flex()
            .id("activity-page")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_2()
            // Like Slack's, the feed is one list: no day headers.
            .children(
                self.visible_cache
                    .iter()
                    .map(|&ix| self.row(ix, selected == Some(ix), clock_24h, cx)),
            );
        let page = match &self.load {
            Load::Loading if empty => page.child(
                v_flex()
                    .items_center()
                    .gap_2()
                    .p_6()
                    .text_color(dim)
                    .child("Loading…"),
            ),
            Load::Failed(text) => page.child(
                h_flex()
                    .id("activity-error")
                    .mx_4()
                    .my_2()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .text_color(dim)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("Could not load the activity feed: {text}")),
                    )
                    .child(
                        Button::new("activity-retry")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::RotateCw)
                            .tooltip("Try again")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.emit(ActivityEvent::Retry);
                                this.start_loading(cx);
                            })),
                    ),
            ),
            _ => page,
        };

        v_flex()
            .relative()
            .size_full()
            .text_color(fg)
            .text_sm()
            .child(
                h_flex()
                    .px_4()
                    .pt_4()
                    .pb_1()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .child("Activity"),
                    )
                    .child(
                        Button::new("activity-popout")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::ExternalLink)
                            .tooltip("Open Activity in new window")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ActivityEvent::PopOut))),
                    ),
            )
            .child(self.tabs(cx))
            .child(self.toolbar(cx))
            .child(page.when(empty && matches!(self.load, Load::Idle), |list| {
                list.child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .p_6()
                        .text_color(dim)
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .text_color(dim)
                                .size(px(28.)),
                        )
                        .child("You're all caught up"),
                )
            }))
            .when(self.filter_popover_open, |root| {
                root.child(
                    div()
                        .id("activity-filter-scrim")
                        .occlude()
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.filter_popover_open = false;
                                cx.notify();
                            }),
                        ),
                )
            })
    }
}

/// The context line under a row's body, Slack's wording per kind.
fn context_line(item: &Item, dim: Hsla) -> impl IntoElement {
    let row = h_flex().items_center().gap_1().text_xs().text_color(dim);
    match &item.context {
        RowContext::Mention { label, thread } => row.child(format!(
            "@ Mention in {label}{}",
            thread.then_some(" thread").unwrap_or_default()
        )),
        RowContext::Thread { label } => row.child(format!("Thread in {label}")),
        RowContext::Dm => row.child("Direct message"),
        RowContext::App => row.child("App"),
        RowContext::Channel { label } => row.child(label.clone()),
    }
}

/// Strip a leading or trailing triple-backtick code fence from one line; returns `None` when
/// nothing remains (blank lines and bare `` ``` `` fence lines).
fn clean_snippet_line(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix("```").unwrap_or(trimmed);
    let stripped = stripped.strip_suffix("```").unwrap_or(stripped).trim();
    (!stripped.is_empty()).then_some(stripped)
}

/// Slack's reaction row body: `"Reacted {emoji} to: {first line}"` with `"…"` only when the
/// reacted message has content beyond that first line.
fn reaction_body_with(
    emoji_shortcode: Option<&str>,
    message_body: &str,
    resolve_glyph: impl Fn(&str) -> Option<String>,
) -> String {
    let glyph = emoji_shortcode
        .filter(|name| !name.is_empty())
        .map(|name| resolve_glyph(name).unwrap_or_else(|| format!(":{name}:")));
    let mut lines = message_body.lines().filter_map(clean_snippet_line);
    let first = lines.next().unwrap_or("");
    let has_more = lines.next().is_some();
    match (glyph, first.is_empty()) {
        (Some(g), false) if has_more => format!("Reacted {g} to: {first}\u{2026}"),
        (Some(g), false) => format!("Reacted {g} to: {first}"),
        (Some(g), true) => format!("Reacted {g} to your message"),
        (None, false) if has_more => format!("Reacted to: {first}\u{2026}"),
        (None, false) => format!("Reacted to: {first}"),
        (None, true) => "Reacted to your message".to_owned(),
    }
}

#[cfg(test)]
fn reaction_body(emoji_shortcode: Option<&str>, message_body: &str) -> String {
    reaction_body_with(emoji_shortcode, message_body, emoji::display_glyph)
}

/// A reaction whose emoji is a workspace image: that image and the body after its `:name:`
/// (`" to: …"`), so the row draws the image where a glyph would be, as Slack does.
fn reaction_image<'a>(
    emoji_shortcode: Option<&str>,
    body: &'a str,
    fixtures: &Fixtures,
) -> Option<(emoji::EmojiArt, &'a str)> {
    let name = emoji_shortcode.filter(|name| !name.is_empty())?;
    let emoji::ResolvedEmoji::Image(image) = emoji::resolve(name, fixtures) else {
        return None;
    };
    let rest = (body.strip_prefix("Reacted :")?)
        .strip_prefix(name)?
        .strip_prefix(':')?;
    Some((emoji::EmojiArt::Image(image.source()), rest))
}

fn item_reaction_body(
    emoji_shortcode: Option<&str>,
    raw_body: &str,
    fixtures: &Fixtures,
) -> SharedString {
    let plain = plain_text(raw_body, fixtures);
    SharedString::from(reaction_body_with(emoji_shortcode, &plain, |name| {
        emoji::resolve(name, fixtures).glyph().map(str::to_owned)
    }))
}

/// Count of OTHER people in a thread besides `actor`, derived from any locally reachable thread
/// root (`message.root`, `message` itself when it carries `reply_users`/`reply_users_count`, or
/// the snapshot's `messages`/`threads`) without making any network call.
fn thread_other_participants(
    channel: &ChannelId,
    thread_ts: Option<&Ts>,
    actor: Option<&UserId>,
    message: Option<&Message>,
    fixtures: &Fixtures,
) -> u32 {
    let snapshot_root = thread_ts.and_then(|root_ts| {
        fixtures
            .messages
            .get(channel)
            .and_then(|history| history.iter().find(|m| m.ts == *root_ts))
    });
    let root = message
        .and_then(|m| m.root.as_deref())
        .or_else(|| message.filter(|m| !m.reply_users.is_empty() || m.reply_users_count.is_some()))
        .or(snapshot_root);
    let replies = thread_ts.and_then(|root_ts| {
        fixtures
            .threads
            .get(&(channel.clone(), root_ts.clone()))
            .map(Vec::as_slice)
    });

    let mut known: HashSet<&UserId> = HashSet::new();
    if let Some(root) = root {
        if let Some(user) = root.user.as_ref() {
            known.insert(user);
        }
        known.extend(root.reply_users.iter());
    }
    if let Some(replies) = replies {
        known.extend(replies.iter().filter_map(|reply| reply.user.as_ref()));
    }
    let known_others = known.iter().filter(|user| actor != Some(**user)).count() as u32;
    let count_others = root
        .and_then(|r| {
            let rc = r.reply_users_count?;
            let root_author_extra = r
                .user
                .as_ref()
                .is_some_and(|ru| !r.reply_users.contains(ru) && r.reply_users.len() as u32 == rc);
            let total = rc.saturating_add(u32::from(root_author_extra));
            Some(if actor.is_some() {
                total.saturating_sub(1)
            } else {
                total
            })
        })
        .unwrap_or(0);
    known_others.max(count_others)
}

/// Effective unread pill count for a row: at least 1 when unread, always 0 when read.
fn unread_badge_count(unread: bool, item_count: u32) -> u32 {
    if unread { item_count.max(1) } else { 0 }
}

/// The VIP colleagues the VIPs tab keeps rows by (`F-SHELL-061`): ids, handles or display
/// names, one per comma or line, `@` optional, any case. Parsed once when the preference
/// changes, not per row and frame.
#[derive(Default, PartialEq)]
struct Vips(HashSet<String>);

impl Vips {
    fn parse(list: &str) -> Self {
        Self(
            list.split([',', '\n'])
                .map(|entry| entry.trim().trim_start_matches('@').to_lowercase())
                .filter(|entry| !entry.is_empty())
                .collect(),
        )
    }

    /// Whether `user` is on the list, by id, handle or display name.
    fn includes(&self, user: &UserId, fixtures: &Fixtures) -> bool {
        let profile = fixtures.user(user);
        [
            Some(user.as_str()),
            profile.map(|profile| profile.name.as_str()),
            profile.map(|profile| profile.display_name()),
        ]
        .into_iter()
        .flatten()
        .any(|name| self.0.contains(&name.to_lowercase()))
    }
}

/// Fills `out` with the indices of rows admitted by `tab`, `unreads_only`, and `filters`,
/// in `items` order, reusing `out`'s allocation.
#[allow(clippy::too_many_arguments)]
fn visible_into(
    items: &[Item],
    tab: &ActivityTab,
    unreads_only: bool,
    filters: FilterBy,
    sections: &SectionIndex,
    vips: &Vips,
    fixtures: &Fixtures,
    out: &mut Vec<usize>,
) {
    out.clear();
    for (ix, item) in items.iter().enumerate() {
        if !tab.admits(item, sections) {
            continue;
        }
        if unreads_only && !item.unread {
            continue;
        }
        if !filters.admits_kind(item.kind) {
            continue;
        }
        if filters.vip
            && !item
                .actor_user()
                .is_some_and(|user| vips.includes(user, fixtures))
        {
            continue;
        }
        out.push(ix);
    }
}

/// The lines a row's snippet shows: the message's first two lines that carry text, its line
/// breaks kept as Slack keeps them (blank lines and code-fence markers carry none).
fn snippet_lines(body: &str) -> impl Iterator<Item = &str> {
    body.lines().filter_map(clean_snippet_line).take(2)
}

/// A conversation's sidebar label, or its id when the snapshot does not know it yet.
fn channel_label(fixtures: &Fixtures, channel: &ChannelId) -> String {
    fixtures
        .conversation(channel)
        .map(|conversation| fixtures.conversation_label(conversation))
        .unwrap_or_else(|| channel.to_string())
}

/// One of Slack's rows, ready to render.
fn from_remote(item: ActivityItem, fixtures: &Fixtures) -> Item {
    let label = channel_label(fixtures, &item.channel);
    let context = match item.kind {
        ActivityKind::Mention => RowContext::Mention {
            label,
            thread: item.thread_ts.is_some(),
        },
        ActivityKind::Thread => RowContext::Thread { label },
        ActivityKind::Reaction | ActivityKind::Channel | ActivityKind::Unknown => {
            RowContext::Channel { label }
        }
        ActivityKind::Dm => RowContext::Dm,
        ActivityKind::App => RowContext::App,
    };
    let reaction = item.reaction.as_ref().map(|reaction| reaction.name.clone());
    let entry = (!item.key.is_empty()).then(|| item.entry());
    let feed_ts = if item.feed_ts.as_str().is_empty() {
        item.ts.clone()
    } else {
        item.feed_ts
    };
    let mut row = Item {
        id: ItemId::new(
            entry.as_ref().map(|e| e.key.clone()),
            item.kind,
            item.channel.clone(),
            item.ts.clone(),
            item.thread_ts.clone(),
            item.actor.clone(),
            reaction.clone(),
        ),
        kind: item.kind,
        channel: item.channel,
        thread_ts: item.thread_ts,
        ts: item.ts,
        feed_ts,
        entry,
        actor: item.actor,
        actor_label: String::new(),
        base_author: SharedString::default(),
        author_line: SharedString::default(),
        extra_actors: 0,
        reaction,
        reaction_body: None,
        context,
        text: String::new(),
        unread: item.unread,
        count: item.count,
        message: item.message,
    };
    if row.kind == ActivityKind::Reaction {
        row.reaction_body = Some(item_reaction_body(
            row.reaction.as_deref(),
            row.body(),
            fixtures,
        ));
    } else if row.kind == ActivityKind::Thread {
        row.extra_actors = thread_other_participants(
            &row.channel,
            row.thread_ts.as_ref(),
            row.actor_user(),
            row.message.as_ref(),
            fixtures,
        );
    }
    row.refresh_author_lines(fixtures);
    row
}

/// Derives the fixture rows (see the module docs).
fn fixture_items(fixtures: &Fixtures) -> Vec<Item> {
    let me = &fixtures.self_user;
    let name = |message: &Message| {
        message
            .user
            .as_ref()
            .map(|user| fixtures.user_name(user).to_owned())
            .unwrap_or_default()
    };
    let mut items = Vec::new();
    let conversations = fixtures.channels.iter().chain(&fixtures.dms);

    let mut reactions = Vec::new();
    for conversation in conversations {
        let label = fixtures.conversation_label(conversation);
        let history = fixtures
            .messages
            .get(&conversation.id)
            .into_iter()
            .flatten();
        for message in history {
            let from_me = message.user.as_ref() == Some(me);
            if !from_me && mentions_user(message, me) {
                let unread = fixtures
                    .last_read(&conversation.id)
                    .is_none_or(|read| message.ts > *read);
                let mut row = Item {
                    id: ItemId::new(
                        None,
                        ActivityKind::Mention,
                        conversation.id.clone(),
                        message.ts.clone(),
                        None,
                        message.user.clone(),
                        None,
                    ),
                    kind: ActivityKind::Mention,
                    channel: conversation.id.clone(),
                    thread_ts: None,
                    ts: message.ts.clone(),
                    feed_ts: message.ts.clone(),
                    entry: None,
                    actor: message.user.clone(),
                    actor_label: name(message),
                    base_author: SharedString::default(),
                    author_line: SharedString::default(),
                    extra_actors: 0,
                    reaction: None,
                    reaction_body: None,
                    context: RowContext::Mention {
                        label: label.clone(),
                        thread: false,
                    },
                    text: fixtures.preview(message),
                    unread,
                    count: 0,
                    message: Some(message.clone()),
                };
                row.refresh_author_lines(fixtures);
                items.push(row);
            }
            let mut reactors: Vec<&UserId> = Vec::new();
            for user in message
                .reactions
                .iter()
                .flat_map(|reaction| reaction.users.iter())
                .filter(|user| **user != *me)
            {
                if !reactors.contains(&user) {
                    reactors.push(user);
                }
            }
            if from_me && !reactors.is_empty() {
                let newest = message
                    .reactions
                    .iter()
                    .rev()
                    .find(|reaction| reaction.users.iter().any(|u| *u != *me))
                    .map(|reaction| reaction.name.as_str())
                    .unwrap_or("");
                let first_reactor = reactors[0];
                let extra_actors = reactors.len().saturating_sub(1) as u32;
                let reaction_body = Some(item_reaction_body(Some(newest), &message.text, fixtures));
                let mut row = Item {
                    id: ItemId::new(
                        None,
                        ActivityKind::Reaction,
                        conversation.id.clone(),
                        message.ts.clone(),
                        None,
                        Some(first_reactor.clone()),
                        Some(newest.to_owned()),
                    ),
                    kind: ActivityKind::Reaction,
                    channel: conversation.id.clone(),
                    thread_ts: None,
                    ts: message.ts.clone(),
                    feed_ts: message.ts.clone(),
                    entry: None,
                    actor: Some(first_reactor.clone()),
                    actor_label: fixtures.user_name(first_reactor).to_owned(),
                    base_author: SharedString::default(),
                    author_line: SharedString::default(),
                    extra_actors,
                    reaction: Some(newest.to_owned()),
                    reaction_body,
                    context: RowContext::Channel {
                        label: label.clone(),
                    },
                    text: fixtures.preview(message),
                    unread: false,
                    count: 0,
                    message: Some(message.clone()),
                };
                row.refresh_author_lines(fixtures);
                reactions.push(row);
            }
        }
    }
    reactions.sort_by(|a, b| b.ts.cmp(&a.ts));
    for item in reactions.iter_mut().take(UNREAD_REACTIONS) {
        item.unread = true;
    }
    items.extend(reactions);

    for ((channel, root_ts), replies) in &fixtures.threads {
        let root = fixtures
            .messages
            .get(channel)
            .and_then(|history| history.iter().find(|message| message.ts == *root_ts));
        let involved = root.is_some_and(|root| root.user.as_ref() == Some(me))
            || replies.iter().any(|reply| reply.user.as_ref() == Some(me));
        let Some(latest) = replies.iter().max_by(|a, b| a.ts.cmp(&b.ts)) else {
            continue;
        };
        if !involved || latest.user.as_ref() == Some(me) {
            continue;
        }
        let label = channel_label(fixtures, channel);
        let extra_actors = thread_other_participants(
            channel,
            Some(root_ts),
            latest.user.as_ref(),
            Some(latest),
            fixtures,
        );
        let mut row = Item {
            id: ItemId::new(
                None,
                ActivityKind::Thread,
                channel.clone(),
                latest.ts.clone(),
                Some(root_ts.clone()),
                latest.user.clone(),
                None,
            ),
            kind: ActivityKind::Thread,
            channel: channel.clone(),
            thread_ts: Some(root_ts.clone()),
            ts: latest.ts.clone(),
            feed_ts: latest.ts.clone(),
            entry: None,
            actor: latest.user.clone(),
            actor_label: name(latest),
            base_author: SharedString::default(),
            author_line: SharedString::default(),
            extra_actors,
            reaction: None,
            reaction_body: None,
            context: RowContext::Thread { label },
            text: fixtures.preview(latest),
            unread: true,
            count: 0,
            message: Some(latest.clone()),
        };
        row.refresh_author_lines(fixtures);
        items.push(row);
    }
    items.sort_by(|a, b| b.ts.cmp(&a.ts));
    items.truncate(MAX_ITEMS);
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: ActivityKind, ts: &str, unread: bool) -> Item {
        Item {
            id: ItemId::new(
                None,
                kind,
                ChannelId::from("C1"),
                Ts::from(ts),
                None,
                None,
                None,
            ),
            kind,
            channel: ChannelId::from("C1"),
            thread_ts: None,
            ts: Ts::from(ts),
            feed_ts: Ts::from(ts),
            entry: None,
            actor: None,
            actor_label: String::new(),
            base_author: SharedString::default(),
            author_line: SharedString::default(),
            extra_actors: 0,
            reaction: None,
            reaction_body: None,
            context: RowContext::Dm,
            text: String::new(),
            unread,
            count: 0,
            message: None,
        }
    }

    /// 2026-11-19 and 2026-11-20, mid-day UTC (two calendar days in every local zone a
    /// test runner plausibly uses).
    const DAY_ONE: &str = "1795089600.000100";
    const DAY_ONE_LATER: &str = "1795093200.000200";
    const DAY_TWO: &str = "1795176000.000300";

    #[test]
    fn a_reaction_row_is_stamped_when_the_reaction_was_added() {
        let mut reaction = item(ActivityKind::Reaction, DAY_ONE, false);
        let added = crate::messages::now_secs() - 19 * 60;
        reaction.feed_ts = Ts::from(format!("{added}.000000").as_str());
        assert_eq!(reaction.stamp(false), "19 mins");
    }

    #[test]
    fn tab_view_model_defaults_add_menu_and_row_filtering() {
        // 1. Fixed tabs match Slack: All (no icon), DMs, Mentions, Threads (each with icon).
        let fixed: Vec<(&str, bool)> = FixedTab::ALL
            .into_iter()
            .map(|tab| (tab.label(), tab.icon().is_some()))
            .collect();
        assert_eq!(
            fixed,
            vec![
                ("All", false),
                ("DMs", true),
                ("Mentions", true),
                ("Threads", true),
            ]
        );

        // 2. "+" menu suggestions from a snapshot with custom sections, Starred, and built-ins.
        let c_eng = ChannelId::from("C_ENG");
        let c_star = ChannelId::from("C_STAR");
        let c_design = ChannelId::from("C_DESIGN");
        let c_other = ChannelId::from("C_OTHER");
        let sections = SectionIndex::from_sections(&[
            ChannelSection {
                id: "L_STARS".into(),
                name: String::new(),
                kind: SectionKind::Stars,
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![c_star.clone()],
            },
            ChannelSection {
                id: "L_ENG".into(),
                name: "Engineering".into(),
                kind: SectionKind::Standard,
                emoji: "wrench".into(),
                next_id: None,
                channel_ids: vec![c_eng.clone(), c_star.clone()],
            },
            ChannelSection {
                id: "L_DESIGN".into(),
                name: "Design".into(),
                kind: SectionKind::Standard,
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![c_design.clone()],
            },
            ChannelSection {
                id: "L_CH".into(),
                name: "Channels".into(),
                kind: SectionKind::Channels,
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![c_other.clone()],
            },
            ChannelSection {
                id: "L_DM".into(),
                name: "Direct messages".into(),
                kind: SectionKind::DirectMessages,
                emoji: String::new(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_APPS".into(),
                name: "Apps".into(),
                kind: SectionKind::RecentApps,
                emoji: String::new(),
                next_id: None,
                channel_ids: Vec::new(),
            },
        ]);

        let eng_view = AddedView::Section {
            id: "L_ENG".into(),
            name: "Engineering".into(),
        };
        let design_view = AddedView::Section {
            id: "L_DESIGN".into(),
            name: "Design".into(),
        };

        let initial_menu = add_view_suggestions(&sections, &[]);
        assert_eq!(
            initial_menu,
            AddViewSuggestions {
                defaults: vec![AddedView::Unreads, AddedView::Reactions],
                sidebar: vec![AddedView::Starred, eng_view.clone(), design_view.clone()],
            }
        );

        // Adding views hides them from the "+" menu (including renamed section fallback).
        let added = vec![
            AddedView::Unreads,
            AddedView::Starred,
            AddedView::Section {
                id: "L_ENG".into(),
                name: "Old Eng Name".into(),
            },
        ];
        assert_eq!(
            add_view_suggestions(&sections, &added),
            AddViewSuggestions {
                defaults: vec![AddedView::Reactions],
                sidebar: vec![design_view],
            }
        );
        // Live snapshot name wins over stale persisted fallback name.
        assert_eq!(added[2].label(&sections), "Engineering");
        // Persistence round-trip and forward-compatible per-item decoding (skips unknown kinds).
        let encoded = serde_json::to_string(&added).unwrap();
        let decode_cases: &[(&str, &str, Option<Vec<AddedView>>)] = &[
            ("valid round-trip", encoded.as_str(), Some(added.clone())),
            (
                "unknown kind skipped while keeping surviving views",
                r#"[{"kind":"unreads"},{"kind":"future_view","extra":42},{"kind":"section","id":"L_ENG","name":"Eng"}]"#,
                Some(vec![
                    AddedView::Unreads,
                    AddedView::Section {
                        id: "L_ENG".into(),
                        name: "Eng".into(),
                    },
                ]),
            ),
            (
                "malformed entry missing required field skipped",
                r#"[{"kind":"section"},{"kind":"reactions"}]"#,
                Some(vec![AddedView::Reactions]),
            ),
            ("non-array JSON returns None", r#"{"kind":"unreads"}"#, None),
            ("corrupt JSON returns None", "not-json", None),
        ];
        for (case, raw, expected) in decode_cases {
            let mut local = HashMap::new();
            local.insert(
                crate::bridge::ACTIVITY_VIEWS.name().to_owned(),
                (*raw).to_owned(),
            );
            assert_eq!(
                crate::bridge::ACTIVITY_VIEWS.read(&local),
                *expected,
                "decode case: {case}"
            );
        }

        // 3. Table of views over a fixed feed covering every kind, unread state, and section.
        let with_channel = |kind, ts, unread, ch: &ChannelId| {
            let mut row = item(kind, ts, unread);
            row.channel = ch.clone();
            row
        };
        let items = vec![
            with_channel(ActivityKind::Mention, DAY_ONE, true, &c_eng), // 0: eng, unread
            with_channel(ActivityKind::Dm, DAY_ONE_LATER, false, &c_other), // 1: other, read
            with_channel(ActivityKind::App, DAY_TWO, true, &c_other),   // 2: other, unread
            with_channel(ActivityKind::Thread, DAY_TWO, false, &c_star), // 3: starred + eng, read
            with_channel(ActivityKind::Reaction, DAY_TWO, false, &c_design), // 4: design, read
            with_channel(ActivityKind::Channel, DAY_TWO, false, &c_other), // 5: other, read
        ];
        let fixtures = crate::fixtures::load();
        let vips = Vips::default();
        let cases: &[(&str, ActivityTab, bool, &[usize])] = &[
            (
                "All",
                ActivityTab::Fixed(FixedTab::All),
                false,
                &[0, 1, 2, 3, 4, 5],
            ),
            ("DMs", ActivityTab::Fixed(FixedTab::Dms), false, &[1, 2]),
            (
                "Mentions",
                ActivityTab::Fixed(FixedTab::Mentions),
                false,
                &[0],
            ),
            (
                "Threads",
                ActivityTab::Fixed(FixedTab::Threads),
                false,
                &[3],
            ),
            (
                "Unreads view",
                ActivityTab::Added(AddedView::Unreads),
                false,
                &[0, 2],
            ),
            (
                "Reactions view",
                ActivityTab::Added(AddedView::Reactions),
                false,
                &[4],
            ),
            (
                "Engineering section view",
                ActivityTab::Added(eng_view),
                false,
                &[0, 3],
            ),
            (
                "Starred view",
                ActivityTab::Added(AddedView::Starred),
                false,
                &[3],
            ),
            (
                "All + toolbar Unreads toggle",
                ActivityTab::Fixed(FixedTab::All),
                true,
                &[0, 2],
            ),
            (
                "DMs + toolbar Unreads toggle",
                ActivityTab::Fixed(FixedTab::Dms),
                true,
                &[2],
            ),
        ];
        let mut out = Vec::new();
        for (case, tab, unreads_only, expected) in cases {
            visible_into(
                &items,
                tab,
                *unreads_only,
                FilterBy::default(),
                &sections,
                &vips,
                &fixtures,
                &mut out,
            );
            assert_eq!(out.as_slice(), *expected, "case: {case}");
        }
    }

    #[test]
    fn filter_popover_narrows_active_tab_by_kinds_and_vip() {
        let fixtures = crate::fixtures::load();
        let me = fixtures.self_user.clone();
        let bob = UserId::from("U0BOB");
        let cara = UserId::from("U0CARA");
        let c_eng = ChannelId::from("C_ENG");
        let c_other = ChannelId::from("C_OTHER");
        let sections = SectionIndex::from_sections(&[ChannelSection {
            id: "L_ENG".into(),
            name: "Engineering".into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![c_eng.clone()],
        }]);
        let vips = Vips::parse("@bob");

        let make = |kind, channel: &ChannelId, actor: &UserId, msg_user: &UserId, unread| {
            let mut row = item(kind, DAY_ONE, unread);
            row.channel = channel.clone();
            row.actor = Some(actor.clone());
            row.message = Some(Message {
                ts: Ts::from(DAY_ONE),
                user: Some(msg_user.clone()),
                ..Default::default()
            });
            row
        };
        let items = vec![
            make(ActivityKind::Dm, &c_other, &bob, &bob, true), // 0: DM, VIP (bob)
            make(ActivityKind::App, &c_other, &cara, &cara, false), // 1: App, non-VIP
            make(ActivityKind::Mention, &c_eng, &bob, &bob, true), // 2: Mention, eng, VIP
            make(ActivityKind::Thread, &c_eng, &cara, &cara, false), // 3: Thread, eng, non-VIP
            // 4: Reaction where VIP (bob) reacted to self's message -> VIP matches reactor.
            make(ActivityKind::Reaction, &c_eng, &bob, &me, true),
            // 5: Reaction where non-VIP (cara) reacted to VIP's (bob's) message -> NOT VIP.
            make(ActivityKind::Reaction, &c_other, &cara, &bob, false),
            make(ActivityKind::Channel, &c_other, &bob, &bob, false), // 6: Channel, VIP
        ];

        let eng_tab = ActivityTab::Added(AddedView::Section {
            id: "L_ENG".into(),
            name: "Engineering".into(),
        });
        let cases: &[(&str, ActivityTab, bool, FilterBy, &[usize])] = &[
            (
                "empty FilterBy does not narrow All",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy::default(),
                &[0, 1, 2, 3, 4, 5, 6],
            ),
            (
                "DMs kind narrows All to Dm only",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    dms: true,
                    ..Default::default()
                },
                &[0],
            ),
            (
                "Apps kind narrows All to App only",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    apps: true,
                    ..Default::default()
                },
                &[1],
            ),
            (
                "Apps kind narrows DMs tab to App only",
                ActivityTab::Fixed(FixedTab::Dms),
                false,
                FilterBy {
                    apps: true,
                    ..Default::default()
                },
                &[1],
            ),
            (
                "Mentions kind on DMs tab yields empty intersection",
                ActivityTab::Fixed(FixedTab::Dms),
                false,
                FilterBy {
                    mentions: true,
                    ..Default::default()
                },
                &[],
            ),
            (
                "Mentions + Reactions kinds combine as union",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    mentions: true,
                    reactions: true,
                    ..Default::default()
                },
                &[2, 4, 5],
            ),
            (
                "Threads kind narrows a section view",
                eng_tab.clone(),
                false,
                FilterBy {
                    threads: true,
                    ..Default::default()
                },
                &[3],
            ),
            (
                "VIP alone keeps VIP actors (and evaluates reactions by reactor)",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    vip: true,
                    ..Default::default()
                },
                &[0, 2, 4, 6],
            ),
            (
                "VIP + Reactions narrows to VIP-reacted rows only",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    reactions: true,
                    vip: true,
                    ..Default::default()
                },
                &[4],
            ),
            (
                "VIP + section view + Unreads toggle",
                eng_tab,
                true,
                FilterBy {
                    mentions: true,
                    vip: true,
                    ..Default::default()
                },
                &[2],
            ),
        ];

        let mut out = Vec::new();
        for (case, tab, unreads_only, filters, expected) in cases {
            visible_into(
                &items,
                tab,
                *unreads_only,
                *filters,
                &sections,
                &vips,
                &fixtures,
                &mut out,
            );
            assert_eq!(out.as_slice(), *expected, "case: {case}");
        }
    }

    /// A reaction with a workspace emoji draws that emoji's image where a glyph would be, followed
    /// by the rest of the body; standard and unknown emoji stay text.
    #[test]
    fn a_custom_emoji_reaction_draws_its_image() {
        let fixtures = crate::fixtures::load();
        for (emoji, body, rest) in [
            (
                "shipit",
                "Reacted :shipit: to: ship it",
                Some(" to: ship it"),
            ),
            ("thumbsup", "Reacted \u{1F44D} to: hi", None),
            ("not_an_emoji", "Reacted :not_an_emoji: to: x", None),
        ] {
            let parts = reaction_image(Some(emoji), body, &fixtures);
            assert_eq!(parts.map(|(_, rest)| rest), rest, "{emoji}");
        }
    }

    #[test]
    fn reaction_row_body_formats_single_line_and_multiline_messages() {
        let thumbs = emoji::display_glyph("thumbsup").expect("thumbsup glyph");
        let tada = emoji::display_glyph("tada").expect("tada glyph");
        let eyes = emoji::display_glyph("eyes").expect("eyes glyph");

        let cases: &[(&str, Option<&str>, &str, String)] = &[
            (
                "single-line message has no ellipsis",
                Some("thumbsup"),
                "Shipped v2 to prod",
                format!("Reacted {thumbs} to: Shipped v2 to prod"),
            ),
            (
                "single-line message with trailing blank lines has no ellipsis",
                Some("thumbsup"),
                "Shipped v2 to prod\n\n  \n",
                format!("Reacted {thumbs} to: Shipped v2 to prod"),
            ),
            (
                "multi-line message keeps first line with ellipsis",
                Some("tada"),
                "First line\nSecond line\nThird line",
                format!("Reacted {tada} to: First line\u{2026}"),
            ),
            (
                "leading blanks and code fences are skipped before first line",
                Some("eyes"),
                "\n```\nlet x = 1;\n```\nafter",
                format!("Reacted {eyes} to: let x = 1;\u{2026}"),
            ),
            (
                "leading code fence attached to code is stripped",
                Some("eyes"),
                "```let x = 1;\nsecond",
                format!("Reacted {eyes} to: let x = 1;\u{2026}"),
            ),
            (
                "leading and trailing code fences on one line are stripped",
                Some("thumbsup"),
                "```let x = 1;```",
                format!("Reacted {thumbs} to: let x = 1;"),
            ),
            (
                "trailing code fence attached to code is stripped",
                Some("thumbsup"),
                "```\nlet x = 1;```",
                format!("Reacted {thumbs} to: let x = 1;"),
            ),
            (
                "custom or unknown shortcode falls back to :name:",
                Some("partyparrot"),
                "Nice work",
                "Reacted :partyparrot: to: Nice work".to_owned(),
            ),
            (
                "empty message falls back cleanly",
                Some("thumbsup"),
                "   \n  ",
                format!("Reacted {thumbs} to your message"),
            ),
            (
                "missing shortcode omits extra space",
                None,
                "Hello\nWorld",
                "Reacted to: Hello\u{2026}".to_owned(),
            ),
        ];
        for (case, shortcode, body, expected) in cases {
            assert_eq!(reaction_body(*shortcode, body), *expected, "case: {case}");
        }

        // Thread "+N" count from locally reachable thread root data.
        let mut fixtures = crate::fixtures::load();
        let ch = ChannelId::from("C_THREAD");
        let root_ts = Ts::from(DAY_ONE);
        let u1 = UserId::from("U1");
        let u2 = UserId::from("U2");
        let u3 = UserId::from("U3");
        fixtures.messages.insert(
            ch.clone(),
            vec![Message {
                ts: root_ts.clone(),
                user: Some(u1.clone()),
                reply_users: vec![u2.clone(), u3.clone()],
                reply_users_count: Some(2),
                ..Default::default()
            }],
        );
        // Root author u1 + repliers u2, u3 -> 2 other participants besides latest replier u3.
        assert_eq!(
            thread_other_participants(&ch, Some(&root_ts), Some(&u3), None, &fixtures),
            2
        );
        // Large thread where Slack caps reply_users at 5 but reply_users_count is 8.
        let broadcast_reply = Message {
            ts: Ts::from(DAY_TWO),
            user: Some(u3.clone()),
            root: Some(Box::new(Message {
                ts: root_ts.clone(),
                user: Some(u1.clone()),
                reply_users: vec![u2.clone(), u3.clone()],
                reply_users_count: Some(8),
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(
            thread_other_participants(
                &ChannelId::from("C_UNKNOWN"),
                Some(&root_ts),
                Some(&u3),
                Some(&broadcast_reply),
                &fixtures
            ),
            7
        );
        // Plain live reply with no local root metadata yields 0 (no "+0").
        let bare_reply = Message {
            ts: Ts::from(DAY_TWO),
            user: Some(u3.clone()),
            ..Default::default()
        };
        assert_eq!(
            thread_other_participants(
                &ChannelId::from("C_UNKNOWN"),
                Some(&root_ts),
                Some(&u3),
                Some(&bare_reply),
                &fixtures
            ),
            0
        );
    }

    /// The VIP filter's list names colleagues by id, handle or display name in any case, `@`
    /// optional, one per comma or line; blank entries name nobody.
    #[test]
    fn vips_match_ids_handles_and_display_names_in_any_case() {
        let mut fixtures = crate::fixtures::load();
        fixtures.users_mut().push(slackless_core::types::User {
            id: UserId::from("U0GRACE"),
            name: "grace".to_owned(),
            profile: slackless_core::types::Profile {
                display_name: Some("Grace Hopper".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        let vips = Vips::parse("@SAM, u0bob\n grace hopper ,, @");
        for (user, listed) in [
            ("U0ME", true),
            ("U0BOB", true),
            ("U0GRACE", true),
            ("U0CARA", false),
            ("U0NOBODY", false),
        ] {
            assert_eq!(
                vips.includes(&UserId::from(user), &fixtures),
                listed,
                "{user}"
            );
        }
        assert!(!Vips::parse(" , ").includes(&UserId::from("U0ME"), &fixtures));
    }

    #[test]
    fn a_snippet_keeps_its_first_two_lines_of_text() {
        let cases: &[(&str, &str, &[&str])] = &[
            ("single line", "one line", &["one line"]),
            (
                "skips blank lines and keeps two",
                "Intro\n\n• first\n• second",
                &["Intro", "• first"],
            ),
            (
                "skips bare code fences",
                "```\nlet x = 1;\n```\nafter",
                &["let x = 1;", "after"],
            ),
            (
                "strips leading and trailing fences attached to code",
                "```let x = 1;\nsecond```",
                &["let x = 1;", "second"],
            ),
            (
                "strips wrapping fences on one line",
                "```let x```",
                &["let x"],
            ),
            (
                "blank and bare fences only yield empty",
                "\n```\n  \n```",
                &[],
            ),
        ];
        for (case, body, expected) in cases {
            let got: Vec<&str> = snippet_lines(body).collect();
            assert_eq!(got.as_slice(), *expected, "case: {case}");
        }
    }

    #[test]
    fn vips_handle_non_ascii_and_unread_badge_clears_when_read() {
        let mut fixtures = crate::fixtures::load();
        fixtures.users_mut().push(slackless_core::types::User {
            id: UserId::from("U0ASA"),
            name: "asa".to_owned(),
            profile: slackless_core::types::Profile {
                display_name: Some("Åsa Lind".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        let vips = Vips::parse("åsa lind");
        assert!(vips.includes(&UserId::from("U0ASA"), &fixtures));
        assert_eq!(unread_badge_count(true, 0), 1);
        assert_eq!(unread_badge_count(true, 3), 3);
        assert_eq!(unread_badge_count(false, 3), 0);
        assert_eq!(unread_badge_count(false, 1), 0);
    }

    #[gpui::test]
    fn live_activity_reactions_popout_dedup_sorting_and_selection_invariants(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        let me = fixtures.self_user.clone();
        let alice = UserId::from("U0TEST_ALICE");
        let bob = UserId::from("U0TEST_BOB");
        fixtures.users_mut().push(slackless_core::types::User {
            id: alice.clone(),
            name: "alice_test".to_owned(),
            real_name: Some("Alice".to_owned()),
            profile: slackless_core::types::Profile {
                display_name: Some("Alice".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });
        fixtures.users_mut().push(slackless_core::types::User {
            id: bob.clone(),
            name: "bob_test".to_owned(),
            real_name: Some("Bob".to_owned()),
            profile: slackless_core::types::Profile {
                display_name: Some("Bob".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        });

        let feed = cx.update(|cx| ActivityFeed::new(Arc::new(fixtures), cx));
        let marked = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, bool)>::new()));
        let marked_sub = marked.clone();
        let views_changed = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let views_sub = views_changed.clone();
        cx.update(|cx| {
            cx.subscribe(&feed, move |_, event, _| match event {
                ActivityEvent::Mark { entries, read } => {
                    for e in entries {
                        marked_sub.borrow_mut().push((e.key.clone(), *read));
                    }
                }
                ActivityEvent::ViewsChanged => {
                    views_sub.set(views_sub.get() + 1);
                }
                _ => {}
            })
            .detach();
        });

        let c1 = ChannelId::from("C0GEN");
        let remote = SlackFeed {
            items: vec![
                // Older message reacted to recently -> feed_ts is newest, so it must sort first.
                ActivityItem {
                    kind: ActivityKind::Reaction,
                    unread: true,
                    feed_ts: Ts::from("1795176500.000100"),
                    key: "react-alice".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    ts: Ts::from(DAY_ONE),
                    actor: Some(alice.clone()),
                    reaction: Some(slackless_core::api::ActivityReaction {
                        name: "thumbsup".into(),
                        user: Some(alice.clone()),
                    }),
                    count: 1,
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE),
                        user: Some(me.clone()),
                        text: "my ship announcement".into(),
                        ..Default::default()
                    }),
                },
                // Second reaction on the EXACT same (channel, ts, thread_ts) by a different actor.
                ActivityItem {
                    kind: ActivityKind::Reaction,
                    unread: true,
                    feed_ts: Ts::from("1795176400.000100"),
                    key: "react-bob".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    ts: Ts::from(DAY_ONE),
                    actor: Some(bob.clone()),
                    reaction: Some(slackless_core::api::ActivityReaction {
                        name: "tada".into(),
                        user: Some(bob.clone()),
                    }),
                    count: 1,
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE),
                        user: Some(me.clone()),
                        text: "my ship announcement".into(),
                        ..Default::default()
                    }),
                },
                // Mention with older feed_ts than the fresh reaction above.
                ActivityItem {
                    kind: ActivityKind::Mention,
                    unread: false,
                    feed_ts: Ts::from(DAY_ONE_LATER),
                    key: "mention-bob".into(),
                    channel: c1.clone(),
                    thread_ts: None,
                    ts: Ts::from(DAY_ONE_LATER),
                    actor: Some(bob.clone()),
                    reaction: None,
                    count: 0,
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE_LATER),
                        user: Some(bob.clone()),
                        text: "ping <@U0ME>".into(),
                        ..Default::default()
                    }),
                },
            ],
            next_cursor: None,
        };

        feed.update(cx, |f, cx| {
            f.show_remote(remote, cx);
            // Sorted by feed_ts descending (fresh reaction on old message first).
            assert_eq!(f.items[0].entry.as_ref().unwrap().key, "react-alice");
            assert_eq!(f.items[1].entry.as_ref().unwrap().key, "react-bob");
            assert_eq!(f.items[2].entry.as_ref().unwrap().key, "mention-bob");

            // Reaction row names the reactor ("Alice"), NOT self ("Sam"), carries channel
            // context, and precomputes both author_line and reaction_body on Item.
            assert_eq!(f.items[0].author_line, "Alice");
            assert_eq!(f.items[1].author_line, "Bob");
            assert_eq!(f.unread_count(), 2);
            assert!(matches!(f.items[0].context, RowContext::Channel { .. }));
            let thumbs = emoji::display_glyph("thumbsup").unwrap();
            assert_eq!(
                f.items[0].reaction_body.as_deref(),
                Some(format!("Reacted {thumbs} to: my ship announcement").as_str())
            );

            // Adding a Reactions view selects it, filters to reactions, and emits ViewsChanged.
            f.add_view(AddedView::Reactions, cx);
            assert_eq!(f.visible_cache, vec![0, 1]);
            // Re-adding an existing view does not duplicate it.
            f.add_view(AddedView::Reactions, cx);
            assert_eq!(f.added_views(), &[AddedView::Reactions]);

            // UI state methods (`select_tab`, `toggle_unreads`, `set_filters`) share one refresh:
            // each rebuilds `visible_cache` and resets `selected` to `None`.
            f.set_vip_users("alice".into(), cx);
            enum UiAction {
                Tab(ActivityTab),
                ToggleUnreads,
                Filters(FilterBy),
            }
            let ui_cases: &[(&str, UiAction, &[usize])] = &[
                (
                    "select Mentions tab",
                    UiAction::Tab(ActivityTab::Fixed(FixedTab::Mentions)),
                    &[2],
                ),
                (
                    "select added Reactions view",
                    UiAction::Tab(ActivityTab::Added(AddedView::Reactions)),
                    &[0, 1],
                ),
                (
                    "select All tab",
                    UiAction::Tab(ActivityTab::Fixed(FixedTab::All)),
                    &[0, 1, 2],
                ),
                ("toggle Unreads on", UiAction::ToggleUnreads, &[0, 1]),
                (
                    "set VIP filter (evaluates reaction by reactor Alice, not self)",
                    UiAction::Filters(FilterBy {
                        vip: true,
                        ..Default::default()
                    }),
                    &[0],
                ),
                (
                    "Clear filters restores unreads-filtered list",
                    UiAction::Filters(FilterBy::default()),
                    &[0, 1],
                ),
                ("toggle Unreads off", UiAction::ToggleUnreads, &[0, 1, 2]),
            ];
            for (case, action, expected) in ui_cases {
                f.selected = Some(0);
                match action {
                    UiAction::Tab(tab) => f.select_tab(tab.clone(), cx),
                    UiAction::ToggleUnreads => f.toggle_unreads(cx),
                    UiAction::Filters(filters) => f.set_filters(*filters, cx),
                }
                assert_eq!(f.visible_cache.as_slice(), *expected, "ui case: {case}");
                assert_eq!(f.selected, None, "ui case resets selection: {case}");
            }

            // Popout snapshot includes hydrated live message text, not empty `item.text`.
            let popout = f.snapshot_for_popout(cx);
            assert_eq!(popout[0].title, "Alice");
            assert_eq!(popout[0].body, ":thumbsup: my ship announcement");
            assert_eq!(popout[2].body, "ping <@U0ME>");

            // Duplicate (channel, ts, thread_ts) items resolve to their exact row by entry.key,
            // cached unread_count stays in sync, and `clamp_selection` clamps directly (no `step`).
            f.toggle_unreads(cx);
            assert_eq!(f.visible_cache, vec![0, 1]);
            f.selected = Some(1);
            let bob_id = f.items[1].id.clone();
            f.toggle_read_by_id(&bob_id, cx);
            assert!(f.items[0].unread, "alice reaction must stay unread");
            assert!(!f.items[1].unread, "bob reaction must toggle to read");
            assert_eq!(f.unread_count(), 1);
            assert_eq!(unread_badge_count(f.items[1].unread, f.items[1].count), 0);
            assert_eq!(
                f.selected,
                Some(0),
                "clamp_selection must pull Some(1) down to Some(0) without step()"
            );
            // Shrinking to empty via `set_vip_users` exercises `clamp_selection` -> None directly.
            f.set_filters(
                FilterBy {
                    vip: true,
                    ..Default::default()
                },
                cx,
            );
            assert_eq!(f.visible_cache, vec![0]);
            f.selected = Some(0);
            f.set_vip_users("nobody".into(), cx);
            assert!(f.visible_cache.is_empty());
            assert_eq!(
                f.selected, None,
                "clamp_selection must clear selection to None when list becomes empty"
            );
            f.set_filters(FilterBy::default(), cx);
            f.toggle_unreads(cx);

            // `show_remote` preserves selection by ItemId across reordering, and clears to None
            // when the selected item disappears.
            assert_eq!(f.visible_cache, vec![0, 1, 2]);
            f.selected = Some(1); // react-bob
            let newer = ActivityItem {
                kind: ActivityKind::Mention,
                unread: true,
                feed_ts: Ts::from("1795176600.000100"),
                key: "mention-newest".into(),
                channel: c1.clone(),
                thread_ts: None,
                ts: Ts::from("1795176600.000100"),
                actor: Some(alice.clone()),
                reaction: None,
                count: 1,
                message: Some(Message {
                    ts: Ts::from("1795176600.000100"),
                    user: Some(alice.clone()),
                    text: "brand new".into(),
                    ..Default::default()
                }),
            };
            let bob_item = ActivityItem {
                kind: ActivityKind::Reaction,
                unread: false,
                feed_ts: Ts::from("1795176400.000100"),
                key: "react-bob".into(),
                channel: c1.clone(),
                thread_ts: None,
                ts: Ts::from(DAY_ONE),
                actor: Some(bob.clone()),
                reaction: Some(slackless_core::api::ActivityReaction {
                    name: "tada".into(),
                    user: Some(bob.clone()),
                }),
                count: 1,
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(me.clone()),
                    text: "my ship announcement".into(),
                    ..Default::default()
                }),
            };
            let alice_item = ActivityItem {
                kind: ActivityKind::Reaction,
                unread: true,
                feed_ts: Ts::from("1795176500.000100"),
                key: "react-alice".into(),
                channel: c1.clone(),
                thread_ts: None,
                ts: Ts::from(DAY_ONE),
                actor: Some(alice.clone()),
                reaction: Some(slackless_core::api::ActivityReaction {
                    name: "thumbsup".into(),
                    user: Some(alice.clone()),
                }),
                count: 1,
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(me.clone()),
                    text: "my ship announcement".into(),
                    ..Default::default()
                }),
            };
            f.show_remote(
                SlackFeed {
                    items: vec![newer.clone(), alice_item.clone(), bob_item],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.unread_count(), 2);
            assert_eq!(
                f.selected,
                Some(2),
                "selection must follow react-bob from pos 1 to pos 2 when a newer item arrives"
            );
            f.show_remote(
                SlackFeed {
                    items: vec![newer, alice_item],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(
                f.selected, None,
                "selection must become None when the selected item disappears from the feed"
            );

            // Retry (`start_loading`) clears Load::Failed even when items are non-empty.
            f.show_error("timeout", cx);
            assert!(matches!(f.load, Load::Failed(_)));
            f.start_loading(cx);
            assert!(matches!(f.load, Load::Idle));
        });

        // Deleted / renamed sections on `set_fixtures`: unknown (empty) sections keep saved
        // views intact; known sections drop deleted ones (falling back to All if active),
        // adopt renamed names, and emit ViewsChanged iff views were dropped or renamed.
        // Run outside the outer `feed.update` so GPUI dispatches `ViewsChanged` after each update.
        let mk_section = |id: &str, name: &str| ChannelSection {
            id: id.into(),
            name: name.into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![c1.clone()],
        };
        let make_fx = |sections: Vec<ChannelSection>| {
            let mut fx = crate::fixtures::load();
            fx.sample = false;
            fx.sections = sections;
            Arc::new(fx)
        };
        feed.update(cx, |f, cx| {
            f.set_fixtures(
                make_fx(vec![
                    mk_section("L_ENG", "Engineering"),
                    mk_section("L_TMP", "Temp"),
                ]),
                cx,
            );
            f.add_view(
                AddedView::Section {
                    id: "L_ENG".into(),
                    name: "Engineering".into(),
                },
                cx,
            );
            f.add_view(
                AddedView::Section {
                    id: "L_TMP".into(),
                    name: "Temp".into(),
                },
                cx,
            );
        });
        struct SectionCase<'a> {
            name: &'a str,
            sections: Vec<ChannelSection>,
            views: &'a [AddedView],
            tab: ActivityTab,
            delta: usize,
        }
        let section_cases = [
            SectionCase {
                name: "empty sections (placeholder/unknown) never drops saved sections",
                sections: vec![],
                views: &[
                    AddedView::Reactions,
                    AddedView::Section {
                        id: "L_ENG".into(),
                        name: "Engineering".into(),
                    },
                    AddedView::Section {
                        id: "L_TMP".into(),
                        name: "Temp".into(),
                    },
                ],
                tab: ActivityTab::Added(AddedView::Section {
                    id: "L_TMP".into(),
                    name: "Temp".into(),
                }),
                delta: 0,
            },
            SectionCase {
                name: "known sections drop deleted active tab (-> All), adopt rename, emit",
                sections: vec![mk_section("L_ENG", "Core Eng")],
                views: &[
                    AddedView::Reactions,
                    AddedView::Section {
                        id: "L_ENG".into(),
                        name: "Core Eng".into(),
                    },
                ],
                tab: ActivityTab::Fixed(FixedTab::All),
                delta: 1,
            },
            SectionCase {
                name: "unchanged known sections emit no ViewsChanged",
                sections: vec![mk_section("L_ENG", "Core Eng")],
                views: &[
                    AddedView::Reactions,
                    AddedView::Section {
                        id: "L_ENG".into(),
                        name: "Core Eng".into(),
                    },
                ],
                tab: ActivityTab::Fixed(FixedTab::All),
                delta: 0,
            },
            SectionCase {
                name: "renaming an existing section adopts new name and emits ViewsChanged",
                sections: vec![mk_section("L_ENG", "Platform")],
                views: &[
                    AddedView::Reactions,
                    AddedView::Section {
                        id: "L_ENG".into(),
                        name: "Platform".into(),
                    },
                ],
                tab: ActivityTab::Fixed(FixedTab::All),
                delta: 1,
            },
        ];
        for case in &section_cases {
            let before = views_changed.get();
            feed.update(cx, |f, cx| {
                f.set_fixtures(make_fx(case.sections.clone()), cx);
                assert_eq!(f.added_views(), case.views, "section case: {}", case.name);
                assert_eq!(f.active_tab, case.tab, "section tab case: {}", case.name);
            });
            assert_eq!(
                views_changed.get() - before,
                case.delta,
                "section ViewsChanged delta: {}",
                case.name
            );
        }

        assert_eq!(
            *marked.borrow(),
            vec![("react-bob".to_owned(), true)],
            "Mark event must carry bob's exact entry key"
        );
        // 1 (Reactions) + 2 (L_ENG, L_TMP) + 1 (drop L_TMP + rename L_ENG) + 1 (rename -> Platform).
        assert_eq!(
            views_changed.get(),
            5,
            "ViewsChanged fires once per add, drop, or rename and never on no-op refreshes"
        );
    }
}
