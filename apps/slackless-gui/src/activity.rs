//! The Activity page (the rail's Activity destination): Slack's own Activity inbox
//! (`activity.feed`, hydrated through `messages.list`), rendered full-width beside the rail
//! like the official app - a title, the All / DMs / Mentions / Threads tabs plus any
//! user-added views (Unreads, Reactions, sidebar sections, Starred) and a "+" menu, the
//! Unreads toggle and "Filter by" popover (Notifications from, DMs, Mentions + sub-filters,
//! Threads, Channels, Reactions, Invitations, Apps, Reminders, VIP),
//! and Detailed (multi-line, rose unread pills) or Dense (single-line, unread dots) rows with a
//! hover action bar, newest first, chosen from the Dense / Detailed toggle in the title bar.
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
//! `ActivityEvent::Open { channel, thread_ts, ts }` (opens the conversation/thread at `ts`),
//! `ActivityEvent::Mark { entries, read }` (the read toggles),
//! `ActivityEvent::Archive { entries }` (bulk "Clear Selected"), `ActivityEvent::Retry`,
//! `ActivityEvent::LoadMore { cursor }` (scroll-driven older-page fetch),
//! `ActivityEvent::ToggleSetting`, `ActivityEvent::OpenNotificationSettings`, and
//! `ActivityEvent::ViewsChanged` (persisted per workspace).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui_kit::assets::IconName;
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    Anchor, AnyElement, App, AppContext as _, Context, Div, Edges, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    ListAlignment, ListOffset, ListState, MouseButton, ParentElement as _, Pixels, Render,
    ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    WeakEntity, Window, anchored, deferred, div, list, px, relative,
};
use slackless_core::api::{
    ActivityEntry, ActivityFeed as SlackFeed, ActivityFeedFilter, ActivityItem, ActivityKind,
};
use slackless_core::types::rich_text::{BroadcastRange, ListStyle};
use slackless_core::types::{
    Block, ChannelId, ChannelSection, ConversationKind, Message, RichTextContainer,
    RichTextElement, SectionKind, Ts, User, UserId,
};

use crate::avatars::{author_avatar, user_chip};
use crate::emoji;
use crate::fixtures::Fixtures;
use crate::messages::{
    activity_stamp, local_utc_offset, memoized_preview, now_secs, plain_text, render_preview,
};
use crate::sidebar::mentions_user;

/// Cap on retained rows across paged fetches (bounded memory; ~20 Slack pages of 50 items).
const MAX_ITEMS: usize = 1_000;

/// Fixed single-line row height (in px) in [`ActivityDensity::Dense`] mode.
const DENSE_ROW_HEIGHT: f32 = 34.;

/// Remaining scroll distance (in px, ~3-4 rows) at which the next older page is requested.
const NEAR_END_PX: f32 = 280.;

/// Overdraw past the virtualized list's viewport edges so the last item is measured before
/// entering the `NEAR_END_PX` trigger zone.
const LIST_OVERDRAW: f32 = NEAR_END_PX + 40.;

/// Keyboard navigation (`step`) requests the next older page once selection enters the last N rows.
const NEAR_END_ROWS: usize = 3;

/// Maximum automatic continuation pages fetched per tab/filter session when the visible list does
/// not overflow the viewport (sparse filtered views like Mentions or VIP).
const MAX_AUTO_FILL_PAGES: u8 = 3;

/// Reaction items marked unread in fixture mode (the newest ones).
const UNREAD_REACTIONS: usize = 2;

/// Default name prefilled in the "Save this view" dialog (matching Slack).
const CUSTOM_VIEW_NAME_DEFAULT: &str = "New view";

/// Character limit enforced by the "Save this view" dialog name field (matching Slack).
const CUSTOM_VIEW_NAME_MAX_CHARS: usize = 80;

/// Title of the custom view creation dialog (matching Slack).
const CUSTOM_VIEW_DIALOG_TITLE: &str = "Save this view";

/// Subtitle of the custom view creation dialog (matching Slack).
const CUSTOM_VIEW_DIALOG_SUBTITLE: &str =
    "Name it something you'll remember - your future self will thank you";

/// Placeholder for the "In" ("Specific channel or section") filter search input (matching Slack).
const IN_PICKER_PLACEHOLDER: &str = "Ex. #project-unicorn";

/// Max height (in px) of the scrollable list inside the "In" filter picker popover.
const IN_PICKER_MAX_HEIGHT: f32 = 240.;

/// Overdraw (in px) past the "In" picker popover's viewport edges so scrolling stays smooth
/// while building only O(visible) rows.
const IN_PICKER_LIST_OVERDRAW: f32 = 100.;

/// Where a live fetch stands; the rows stay visible across refreshes, so the states only
/// matter before the first page lands.
#[derive(Default)]
enum Load {
    #[default]
    Idle,
    Loading,
    Failed(String),
}

/// Where an older-page continuation fetch (`next_cursor`) stands.
#[derive(Default)]
enum MoreLoad {
    #[default]
    Idle,
    Loading,
    Failed(String),
}

/// Row layout density on the Activity page, matching Slack's `ActivityFilterLayoutToggle`
/// (`Detailed` = multi-line card rows; `Dense` = single-line inbox rows).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActivityDensity {
    #[default]
    Detailed,
    Dense,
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
    Custom {
        /// Intentionally required (no `#[serde(default)]`) so malformed entries missing `id` or
        /// `name` are rejected and skipped by `decode_added_views`.
        id: String,
        name: String,
        #[serde(default)]
        filters: FilterBy,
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
            (AddedView::Section { id: a, .. }, AddedView::Section { id: b, .. })
            | (AddedView::Custom { id: a, .. }, AddedView::Custom { id: b, .. }) => a == b,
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
            AddedView::Custom { name, .. } => name.as_str(),
        }
    }

    fn icon(&self) -> IconName {
        match self {
            AddedView::Unreads => IconName::Inbox,
            AddedView::Reactions => IconName::FaceSlightlySmiling,
            AddedView::Starred => IconName::Star,
            AddedView::Section { .. } => IconName::Folder,
            AddedView::Custom { .. } => IconName::SlidersHorizontal,
        }
    }

    fn tab_id(&self) -> SharedString {
        match self {
            AddedView::Unreads => SharedString::from("activity-tab-unreads"),
            AddedView::Reactions => SharedString::from("activity-tab-reactions"),
            AddedView::Starred => SharedString::from("activity-tab-starred"),
            AddedView::Section { id, .. } => SharedString::from(format!("activity-tab-sec-{id}")),
            AddedView::Custom { id, .. } => SharedString::from(format!("activity-tab-custom-{id}")),
        }
    }

    fn admits(&self, item: &Item, sections: &SectionIndex) -> bool {
        match self {
            AddedView::Unreads => item.unread,
            AddedView::Reactions => item.kind == ActivityKind::Reaction,
            AddedView::Starred => sections.contains_starred(&item.channel),
            AddedView::Section { id, .. } => sections.contains_section(id, &item.channel),
            AddedView::Custom { .. } => true,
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

    fn label<'a>(&'a self, sections: &'a SectionIndex) -> &'a str {
        match self {
            ActivityTab::Fixed(tab) => tab.label(),
            ActivityTab::Added(view) => view.label(sections),
        }
    }
}

/// Menu actions in the toolbar's "Select options" chevron popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BulkSelectAction {
    All,
    Reads,
    Unreads,
    Custom,
}

/// Who notifications may originate from in the "Filter by" popover's "Notifications from" dropdown.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NotificationsFrom {
    #[default]
    Everyone,
    PeopleOnly,
    AppsOnly,
}

impl NotificationsFrom {
    const ALL: [Self; 3] = [Self::Everyone, Self::PeopleOnly, Self::AppsOnly];

    fn label(self) -> &'static str {
        match self {
            Self::Everyone => "People, apps, and agents",
            Self::PeopleOnly => "People only",
            Self::AppsOnly => "Apps and agents only",
        }
    }

    fn option_id(self) -> &'static str {
        match self {
            Self::Everyone => "activity-filter-notifications-from-everyone",
            Self::PeopleOnly => "activity-filter-notifications-from-people",
            Self::AppsOnly => "activity-filter-notifications-from-apps",
        }
    }
}

/// Specific channel or sidebar section chosen in "Additional Filters" -> "Specific channel or
/// section" (`channel_ids` / `channel_section_ids` on `activity.feed`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum SpecificTarget {
    Channel { id: ChannelId },
    Section { id: String },
}

/// Checked kinds, mention sub-filters, sender-origin filter, and additional filters (VIP,
/// Cleared items, Specific channel or section) from the toolbar's "Filter by" popover.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct FilterBy {
    pub dms: bool,
    pub at_user: bool,
    pub at_channel: bool,
    pub at_user_group: bool,
    pub keyword: bool,
    pub threads: bool,
    pub channels: bool,
    pub reactions: bool,
    pub invitations: bool,
    pub apps: bool,
    pub reminders: bool,
    pub vip: bool,
    pub cleared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specific_target: Option<SpecificTarget>,
    pub notifications_from: NotificationsFrom,
}

impl FilterBy {
    #[cfg(test)]
    fn with_all_mentions(mut self) -> Self {
        self.set_mentions(true);
        self
    }

    fn set_mentions(&mut self, checked: bool) {
        self.at_user = checked;
        self.at_channel = checked;
        self.at_user_group = checked;
        self.keyword = checked;
    }

    fn all_mentions(&self) -> bool {
        self.at_user && self.at_channel && self.at_user_group && self.keyword
    }

    fn any_mentions(&self) -> bool {
        self.at_user || self.at_channel || self.at_user_group || self.keyword
    }

    fn partial_mentions(&self) -> bool {
        self.any_mentions() && !self.all_mentions()
    }

    fn mention_count(&self) -> usize {
        usize::from(self.at_user)
            + usize::from(self.at_channel)
            + usize::from(self.at_user_group)
            + usize::from(self.keyword)
    }

    fn has_kind_filter(&self) -> bool {
        self.dms
            || self.any_mentions()
            || self.threads
            || self.channels
            || self.reactions
            || self.invitations
            || self.apps
            || self.reminders
    }

    fn is_active(&self) -> bool {
        self.has_kind_filter()
            || self.vip
            || self.cleared
            || self.specific_target.is_some()
            || self.notifications_from != NotificationsFrom::Everyone
    }

    /// Server-side `activity.feed` filter params corresponding to this `FilterBy` state.
    pub(crate) fn feed_filter(&self) -> ActivityFeedFilter {
        let mut filter = ActivityFeedFilter {
            archive_only: self.cleared,
            ..ActivityFeedFilter::default()
        };
        match &self.specific_target {
            Some(SpecificTarget::Channel { id }) => filter.channel_ids.push(id.clone()),
            Some(SpecificTarget::Section { id }) => filter.channel_section_ids.push(id.clone()),
            None => {}
        }
        filter
    }

    fn admits_kind(&self, kind: ActivityKind) -> bool {
        if !self.has_kind_filter() {
            return true;
        }
        match kind {
            ActivityKind::Dm => self.dms,
            ActivityKind::Mention => self.any_mentions(),
            ActivityKind::Thread => self.threads,
            ActivityKind::Channel => self.channels,
            ActivityKind::Reaction => self.reactions,
            ActivityKind::Invitation => self.invitations,
            ActivityKind::App => self.apps,
            ActivityKind::Reminder => self.reminders,
            ActivityKind::Unknown => false,
        }
    }

    /// Whether a `Mention` row with `entry_kind` (from `item.entry.as_ref().map(|e| e.kind.as_str())`)
    /// is admitted by the mention sub-filters. Rows without an entry (`None`) count as `at_user`.
    /// When all four sub-filters are checked (parent Mentions checked), every mention is admitted.
    fn admits_mention_subtype(&self, entry_kind: Option<&str>) -> bool {
        if !self.has_kind_filter() || self.all_mentions() {
            return true;
        }
        match entry_kind {
            None | Some("at_user" | "unjoined_channel_mention") => self.at_user,
            Some("at_channel" | "at_everyone") => self.at_channel,
            Some("at_user_group") => self.at_user_group,
            Some("keyword") => self.keyword,
            Some(_) => false,
        }
    }

    fn admits_notifications_from(&self, item: &Item) -> bool {
        let is_app_or_agent = item.kind == ActivityKind::App || item.is_app_author;
        match self.notifications_from {
            NotificationsFrom::Everyone => true,
            NotificationsFrom::PeopleOnly => !is_app_or_agent,
            NotificationsFrom::AppsOnly => is_app_or_agent,
        }
    }

    fn admits_item(&self, item: &Item) -> bool {
        if !self.admits_kind(item.kind) {
            return false;
        }
        if item.kind == ActivityKind::Mention
            && !self.admits_mention_subtype(item.entry.as_ref().map(|e| e.kind.as_str()))
        {
            return false;
        }
        self.admits_notifications_from(item)
    }
}

/// Effective filter state produced by folding `tab`'s built-in filter criteria with `filters`.
/// Shared by `active_filter_count`, "Create Custom View" enablement, and saving a custom view.
fn effective_filters(tab: &ActivityTab, filters: &FilterBy) -> FilterBy {
    let mut eff = filters.clone();
    match tab {
        ActivityTab::Fixed(FixedTab::All)
        | ActivityTab::Added(
            AddedView::Unreads
            | AddedView::Starred
            | AddedView::Section { .. }
            | AddedView::Custom { .. },
        ) => {}
        ActivityTab::Fixed(FixedTab::Dms) => {
            if !filters.has_kind_filter() {
                eff.dms = true;
                eff.apps = true;
            }
        }
        ActivityTab::Fixed(FixedTab::Mentions) => {
            if !filters.any_mentions() {
                eff.set_mentions(true);
            }
        }
        ActivityTab::Fixed(FixedTab::Threads) => {
            eff.threads = true;
        }
        ActivityTab::Added(AddedView::Reactions) => {
            eff.reactions = true;
        }
    }
    eff
}

/// Default effective filter state for `tab`: built-in tab criteria for fixed/preset tabs, or the
/// saved filter set for a custom view tab.
fn tab_default_filters(tab: &ActivityTab) -> FilterBy {
    match tab {
        ActivityTab::Added(AddedView::Custom { filters, .. }) => filters.clone(),
        _ => effective_filters(tab, &FilterBy::default()),
    }
}

/// Whether the "Filter by" popover's "Create Custom View" button should be enabled: true only when
/// the current effective filter state differs from the active tab's default state.
fn can_create_custom_view(tab: &ActivityTab, filters: &FilterBy) -> bool {
    effective_filters(tab, filters) != tab_default_filters(tab)
}

/// Clamp a custom view name to a single line of at most [`CUSTOM_VIEW_NAME_MAX_CHARS`] characters.
fn clamp_custom_view_name(raw: &str) -> String {
    let single_line = if raw.contains(['\n', '\r']) {
        std::borrow::Cow::Owned(raw.replace(['\r', '\n'], " "))
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    single_line
        .chars()
        .take(CUSTOM_VIEW_NAME_MAX_CHARS)
        .collect()
}

/// Number of active filter criteria shown as `(N)` on Slack's "Filter by" button (`ActivityFilterByMenu`
/// `eE` + `+QVm` `z` / `ActivityFilterBar` `ey` in Slack's web client):
/// - `Mentions` expands to Slack's 4 mention sub-filters (`at_user`, `at_channel`, `at_user_group`,
///   `keyword`), yielding `(4)` on the Mentions tab (or the count of checked sub-filters when
///   narrowed to a subset);
/// - `Threads` is 1 filter (`(1)`); `DMs` covers DMs + Apps (`(2)`); `Reactions` is 1 (`(1)`);
/// - `All`, `Unreads` (top-level toggle), `Starred`, and sidebar sections contribute 0 base
///   filters;
/// - Any additional checkboxes toggled in the "Filter by" popover (`dms`, mention sub-filters,
///   `threads`, `channels`, `reactions`, `invitations`, `apps`, `reminders`, `vip`, `cleared`)
///   union with the active tab's built-in filters; `specific_target.is_some()` adds 1, and
///   `notifications_from != Everyone` adds 1.
fn active_filter_count(tab: &ActivityTab, filters: &FilterBy) -> usize {
    let eff = effective_filters(tab, filters);
    usize::from(eff.dms)
        + eff.mention_count()
        + usize::from(eff.threads)
        + usize::from(eff.channels)
        + usize::from(eff.reactions)
        + usize::from(eff.invitations)
        + usize::from(eff.apps)
        + usize::from(eff.reminders)
        + usize::from(eff.vip)
        + usize::from(eff.cleared)
        + usize::from(eff.specific_target.is_some())
        + usize::from(eff.notifications_from != NotificationsFrom::Everyone)
}

/// Precomputed `"@<display name>"` label for the `at_user` mention sub-filter.
fn self_mention_label(fixtures: &Fixtures) -> SharedString {
    let name = fixtures
        .user(&fixtures.self_user)
        .map(User::display_name)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            let fallback = fixtures.user_name(&fixtures.self_user);
            (!fallback.is_empty()).then_some(fallback)
        })
        .unwrap_or("you");
    SharedString::from(format!("@{name}"))
}

/// Sidebar section entry offered in the "In" ("Specific channel or section") filter picker.
struct PickerSection {
    id: String,
    name: String,
    is_starred: bool,
}

/// Precomputed sidebar-section lookup derived when the workspace snapshot changes, so rendering
/// and filtering never walk sections or conversations per frame.
#[derive(Default)]
struct SectionIndex {
    /// Custom (`Standard`) sections and `"Starred"` (`Stars`) in snapshot display order.
    suggestions: Vec<AddedView>,
    /// Filterable sections (`Starred` when backed by a section id, plus custom `Standard` sections)
    /// in snapshot display order.
    picker_sections: Vec<PickerSection>,
    /// First non-empty `SectionKind::Stars` section id, if present.
    starred_section_id: Option<String>,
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
                    if index.starred_section_id.is_none() && !section.id.is_empty() {
                        index.starred_section_id = Some(section.id.clone());
                        index.picker_sections.push(PickerSection {
                            id: section.id.clone(),
                            name: "Starred".to_owned(),
                            is_starred: true,
                        });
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
                    index.picker_sections.push(PickerSection {
                        id: section.id.clone(),
                        name: section.name.clone(),
                        is_starred: false,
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

    fn is_starred_section(&self, section_id: &str) -> bool {
        self.starred_section_id.as_deref() == Some(section_id)
    }

    fn section_name<'a>(&'a self, section_id: &str, fallback: &'a str) -> &'a str {
        if self.is_starred_section(section_id) {
            return "Starred";
        }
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
    /// "Invitation to # channel" (or "Invitation").
    Invitation { label: String },
    /// "Reminder in # channel" (or "Reminder").
    Reminder { label: String },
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
    /// Precomputed accessible name for the row's bulk-select checkbox (`"Select {author_line}"`).
    select_label: SharedString,
    /// Additional reactors (reaction rows) or other participants (thread rows), rendered as
    /// `" +N"` after the author name when non-zero.
    extra_actors: u32,
    /// True when the named author is an AI-agent app (`User::is_agent`) and no `"+N"` rollup hides
    /// the badge (Slack's `ToggledAppBadge` / `ThreadAppBadge` / `ReactionAppBadge`).
    is_agent: bool,
    /// True when the row's actor profile is an agent, bot, or app user (independent of `"+N"`
    /// rollup badge visibility), used by the "Notifications from" sender-origin filter.
    is_app_author: bool,
    /// Thread root's hydrated `reply_users` (kept on `Item` so snapshot refreshes can recompute
    /// `extra_actors` without refetching).
    reply_users: Vec<UserId>,
    /// The reaction shortcode, for reaction rows and popout snapshots.
    reaction: Option<String>,
    /// Precomputed semibold body for reaction rows (`"Reacted 👍 to: …"`).
    reaction_body: Option<SharedString>,
    /// Precomputed 1–2 line snippet for non-reaction rows (ending with `"…"` when lines beyond 2
    /// were dropped), so `render` never splits or scans bodies per frame.
    snippet_lines: Vec<SharedString>,
    /// Precomputed single-line snippet for [`ActivityDensity::Dense`] non-reaction rows.
    dense_snippet: SharedString,
    context: RowContext,
    /// The body, as mrkdwn.
    text: String,
    unread: bool,
    /// True for rows loaded in page one (or fixture rows); only these contribute to the
    /// rail/dock unread badge so scrolling deeper into older pages never inflates the badge.
    from_page_one: bool,
    /// The unread pill's count (0 renders a dot).
    count: u32,
    /// The message the row points at: the avatar/name source, the live body, and reaction pills.
    message: Option<Message>,
}

/// One precomputed entry in the rendered Activity list: either a local-day header or a row index
/// into `ActivityFeed::items`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum VisibleEntry {
    DayHeader(SharedString),
    Row(usize),
}

/// Stable list-entry identity used to diff `ListState` across rebuilds so insertions above the
/// viewport (e.g. a continuation row sorting above the anchor, or a page-one refresh prepending
/// a new row) splice only the changed slots and keep the anchored row in place.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum VisibleKey {
    DayHeader(SharedString),
    KeyedRow(String),
    UnkeyedRow(ItemId),
    Footer,
}

impl VisibleKey {
    fn for_item(item: &Item) -> Self {
        match &item.id.0.entry_key {
            Some(key) => Self::KeyedRow(key.clone()),
            None => Self::UnkeyedRow(item.id.clone()),
        }
    }
}

/// Computes ascending `(old_range, replacement_count)` splices that transform `old_keys` into
/// `new_keys` while keeping the longest common subsequence of keys outside every splice range.
/// GPUI's `ListState::splice` shifts any scroll anchor past `old_range.end` without resetting its
/// item or pixel offset, so preserved rows stay anchored across insertions above the viewport.
fn compute_list_splices(
    old_keys: &[VisibleKey],
    new_keys: &[VisibleKey],
) -> Vec<(Range<usize>, usize)> {
    if old_keys == new_keys {
        return Vec::new();
    }
    let mut old_index: HashMap<&VisibleKey, usize> = HashMap::with_capacity(old_keys.len());
    for (ix, key) in old_keys.iter().enumerate() {
        old_index.entry(key).or_insert(ix);
    }
    let matches: Vec<(usize, usize)> = new_keys
        .iter()
        .enumerate()
        .filter_map(|(new_ix, key)| old_index.get(key).map(|&old_ix| (new_ix, old_ix)))
        .collect();

    // Patience-sorting LIS over `old_ix` gives the largest set of preserved entries in O(N log N).
    let mut tails_val: Vec<usize> = Vec::with_capacity(matches.len());
    let mut tails_idx: Vec<usize> = Vec::with_capacity(matches.len());
    let mut prev: Vec<Option<usize>> = vec![None; matches.len()];
    for (m_ix, &(_, old_ix)) in matches.iter().enumerate() {
        let pos = tails_val.partition_point(|&v| v < old_ix);
        if pos > 0 {
            prev[m_ix] = Some(tails_idx[pos - 1]);
        }
        if pos == tails_val.len() {
            tails_val.push(old_ix);
            tails_idx.push(m_ix);
        } else {
            tails_val[pos] = old_ix;
            tails_idx[pos] = m_ix;
        }
    }
    let mut anchors: Vec<(usize, usize)> = Vec::with_capacity(tails_idx.len());
    if let Some(&last) = tails_idx.last() {
        let mut cur = Some(last);
        while let Some(idx) = cur {
            anchors.push(matches[idx]);
            cur = prev[idx];
        }
        anchors.reverse();
    }

    let mut splices = Vec::new();
    let mut old_pos = 0;
    let mut new_pos = 0;
    for (anchor_new, anchor_old) in anchors
        .into_iter()
        .chain(std::iter::once((new_keys.len(), old_keys.len())))
    {
        let del = anchor_old - old_pos;
        let ins = anchor_new - new_pos;
        if del > 0 || ins > 0 {
            splices.push((new_pos..new_pos + del, ins));
        }
        old_pos = anchor_old + 1;
        new_pos = anchor_new + 1;
    }
    splices
}

/// Stable per-row identity so rows sharing `(channel, ts, thread_ts)` (e.g. multiple reactions
/// on the same message, or a mention + thread reply) never collide on click or mark-read.
/// Reference-counted so cloning into row click handlers during `render` allocates nothing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ItemId(Arc<ItemIdData>);

#[derive(Debug, PartialEq, Eq, Hash)]
struct ItemIdData {
    entry_key: Option<String>,
    kind: ActivityKind,
    channel: ChannelId,
    ts: Ts,
    feed_ts: Ts,
    thread_ts: Option<Ts>,
    actor: Option<UserId>,
    reaction: Option<String>,
}

impl ItemId {
    #[allow(clippy::too_many_arguments)]
    fn new(
        entry_key: Option<String>,
        kind: ActivityKind,
        channel: ChannelId,
        ts: Ts,
        feed_ts: Ts,
        thread_ts: Option<Ts>,
        actor: Option<UserId>,
        reaction: Option<String>,
    ) -> Self {
        Self(Arc::new(ItemIdData {
            entry_key,
            kind,
            channel,
            ts,
            feed_ts,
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
    /// An app message without a user or username goes by its bot's name, as message rows do.
    fn bot_name(&self, fixtures: &Fixtures) -> Option<String> {
        let message = self.message.as_ref()?;
        let inline = message.bot_profile.as_ref().map(|bot| bot.name.clone());
        inline
            .filter(|name| !name.is_empty())
            .or_else(|| Some(fixtures.bot_profile(message.bot_id.as_ref()?)?.name))
            .filter(|name| !name.is_empty())
    }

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
        } else if let Some(bot) = self.bot_name(fixtures) {
            SharedString::from(bot)
        } else {
            SharedString::from(self.actor_label.clone())
        };
        self.author_line = if self.extra_actors > 0 && !base.is_empty() {
            SharedString::from(format!("{base} +{}", self.extra_actors))
        } else {
            base.clone()
        };
        self.select_label = if self.author_line.is_empty() {
            SharedString::from("Select item")
        } else {
            SharedString::from(format!("Select {}", self.author_line))
        };
        let actor_profile = self.actor_user().and_then(|id| fixtures.user(id));
        self.is_app_author =
            actor_profile.is_some_and(|u| u.is_agent() || u.is_bot || u.is_app_user);
        // Slack's `ThreadAppBadge` / `ReactionAppBadge` hides the AGENT badge when "+N" is shown.
        self.is_agent = self.extra_actors == 0 && actor_profile.is_some_and(User::is_agent);
        self.base_author = base;
    }

    /// Compute message-derived fields (snippet lines, reaction `"+N"`) once when a row is
    /// constructed in `from_remote` / `fixture_items`, then apply snapshot-dependent fields
    /// (channel label, author line, agent flag, thread `"+N"`, and reaction body).
    fn init_message_derived(&mut self, fixtures: &Fixtures) {
        if self.kind == ActivityKind::Reaction {
            self.snippet_lines.clear();
            self.dense_snippet = SharedString::default();
            self.extra_actors = reaction_other_actors(
                self.message.as_ref(),
                self.actor.as_ref(),
                &fixtures.self_user,
            );
        } else {
            let source = message_snippet_source(self.message.as_ref(), &self.text);
            self.reaction_body = None;
            self.snippet_lines = snippet_preview_lines(&source);
            self.dense_snippet = dense_snippet_text(&self.snippet_lines);
        }
        self.refresh_snapshot_derived(fixtures);
    }

    /// Recompute snapshot-dependent fields (channel label, author line, agent flag, thread `"+N"`,
    /// and reaction body for reaction rows) without re-walking non-reaction rich text, snippet
    /// allocations, or reaction `"+N"`.
    fn refresh_snapshot_derived(&mut self, fixtures: &Fixtures) {
        match &mut self.context {
            RowContext::Mention { label, .. } | RowContext::Thread { label } => {
                *label = context_destination_label(fixtures, &self.channel);
            }
            RowContext::Channel { label } => {
                *label = channel_label(fixtures, &self.channel);
            }
            RowContext::Invitation { label } | RowContext::Reminder { label } => {
                *label = if self.channel.as_str().is_empty() {
                    String::new()
                } else {
                    context_destination_label(fixtures, &self.channel)
                };
            }
            RowContext::Dm | RowContext::App => {}
        }
        if self.kind == ActivityKind::Thread {
            self.extra_actors = thread_other_participants(
                &self.reply_users,
                &self.channel,
                self.thread_ts.as_ref(),
                self.actor_user(),
                self.message.as_ref(),
                fixtures,
            );
        } else if self.kind == ActivityKind::Reaction {
            let source = message_snippet_source(self.message.as_ref(), &self.text);
            self.reaction_body = Some(item_reaction_body(
                self.reaction.as_deref(),
                &source,
                fixtures,
            ));
        }
        self.refresh_author_lines(fixtures);
    }

    /// The body text rendered for the row (live rows store it on `message.text`, fixture rows
    /// on `text`).
    fn body(&self) -> &str {
        self.message
            .as_ref()
            .filter(|message| !message.text.is_empty())
            .map_or(self.text.as_str(), |message| message.text.as_str())
    }

    /// When the activity happened, as the row's stamp: Slack's `YMk5` `rK` full-month rule
    /// (`"Just now"`, `"N mins"`, clock, `"Yesterday"`, weekday, `"December 9th"`,
    /// `"December 9th, 2025"`).
    fn stamp(&self, clock_24h: bool) -> String {
        activity_row_stamp(&self.feed_ts, clock_24h)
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

/// Per-field pending optimistic overrides for `"What to show in Activity"` toggles while
/// `users.prefs.set` / `users.prefs.setNotifications` writes are in flight, so interleaved
/// `SidebarChanged` snapshots cannot flicker an adjacent checkbox back to its pre-toggle value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PendingActivitySettings {
    show_dms: Option<bool>,
    show_all_new_posts_channels: Option<bool>,
    show_reminders: Option<bool>,
}

impl PendingActivitySettings {
    fn reconcile(
        &mut self,
        incoming: slackless_core::ActivitySettings,
    ) -> slackless_core::ActivitySettings {
        let resolve = |pending: &mut Option<bool>, inc: bool| match *pending {
            Some(want) if want == inc => {
                *pending = None;
                inc
            }
            Some(want) => want,
            None => inc,
        };
        slackless_core::ActivitySettings {
            show_dms: resolve(&mut self.show_dms, incoming.show_dms),
            show_all_new_posts_channels: resolve(
                &mut self.show_all_new_posts_channels,
                incoming.show_all_new_posts_channels,
            ),
            show_reminders: resolve(&mut self.show_reminders, incoming.show_reminders),
        }
    }
}

/// Which `"What to show in Activity"` checkbox was toggled from the title-bar `⋮` Settings menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivitySettingToggle {
    Dms(bool),
    AllNewPostsChannels(bool),
    Reminders(bool),
}

pub enum ActivityEvent {
    /// A row was clicked: open its conversation (or thread for thread rows) at `ts`.
    Open {
        channel: ChannelId,
        thread_ts: Option<Ts>,
        ts: Ts,
    },
    /// A row's read state was toggled; live mode forwards this to the core.
    Mark {
        entries: Vec<ActivityEntry>,
        read: bool,
    },
    /// Selected rows were cleared/archived in bulk; live mode calls `activity.archive`.
    Archive { entries: Vec<ActivityEntry> },
    /// The error state's Retry: fetch page one again.
    Retry,
    /// A server-side filter changed (`cleared` / `specific_target`): refetch page one.
    Refresh,
    /// Scrolled near the end of the feed: fetch the next older page using `cursor`.
    LoadMore { cursor: String },
    /// User toggled one of the "What to show in Activity" checkboxes in the title-bar Settings menu.
    ToggleSetting(ActivitySettingToggle),
    /// User clicked "See all notification settings" in the title-bar Settings menu.
    OpenNotificationSettings,
    /// User added or removed a view tab; root persists `added_views()` per workspace.
    ViewsChanged,
    /// User chose "Save for later" from a row's More actions menu (`P2-1`).
    SaveForLater {
        channel: ChannelId,
        ts: Ts,
        author: String,
        text: String,
    },
    /// User chose "Copy link" from a row's More actions menu (`P2-1`).
    CopyLink {
        channel: ChannelId,
        thread_ts: Option<Ts>,
        ts: Ts,
    },
    /// User chose "Open in new window" from a row's More actions menu (`P2-1`).
    OpenInNewWindow { channel: ChannelId },
}

/// RAII guard tracking open Pop-out Activity windows so workspace snapshots keep the feed fresh
/// while an Activity popout is open even when the main window is on another page.
pub struct ActivityPopoutGuard {
    active_popouts: Arc<AtomicUsize>,
}

impl Drop for ActivityPopoutGuard {
    fn drop(&mut self) {
        self.active_popouts.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct ActivityFeed {
    /// Focus handle tracked on the Activity page root so Escape intercepts cover the feed and its
    /// descendant popovers/buttons without swallowing Escape from unrelated inputs.
    focus: FocusHandle,
    /// Open Pop-out Activity windows observing this feed.
    active_popouts: Arc<AtomicUsize>,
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
    /// Precomputed list entries (interleaved local-day headers and row indices), rebuilt in
    /// `rebuild_visible` so `render` never allocates or groups days per frame.
    visible_entries: Vec<VisibleEntry>,
    /// Stable keys mirroring `list`'s slots (`visible_entries` + optional footer) for minimal
    /// anchor-preserving splices across rebuilds.
    visible_keys: Vec<VisibleKey>,
    /// Maps each visible row position (`0..visible_cache.len()`) to its child index inside
    /// `visible_entries`, so `step` scrolls directly to the selected row past day headers.
    visible_row_child_indices: Vec<usize>,
    /// Set when a workspace snapshot arrives while Activity is hidden; flushed lazily on
    /// `set_fixtures` (when shown) or `render`, avoiding per-snapshot CPU work offscreen.
    fixtures_dirty: bool,
    /// Local calendar day index when `visible_entries` was last built; the 60s tick refreshes day
    /// headers if midnight passes while the view is open.
    cached_now_day: i64,
    active_tab: ActivityTab,
    added_views: Vec<AddedView>,
    /// Row layout: Detailed (multi-line) or Dense (single-line), toggled from the title bar.
    density: ActivityDensity,
    unreads_only: bool,
    filters: FilterBy,
    /// Saved filter state from before entering an [`AddedView::Custom`] tab, restored when
    /// leaving custom views for a fixed or non-custom added tab (or when the active custom tab is
    /// removed / reconciled away).
    pre_custom_filters: Option<FilterBy>,
    filter_popover_open: bool,
    notifications_from_menu_open: bool,
    mentions_subfilters_open: bool,
    /// Whether the "In" ("Specific channel or section") filter picker popover is open.
    in_picker_open: bool,
    /// Search input for the "In" picker (placeholder `Ex. #project-unicorn`, created lazily).
    in_picker_input: Option<Entity<InputState>>,
    /// Subscription observing `in_picker_input` edits and Enter submission.
    _in_picker_subscription: Option<Subscription>,
    /// Raw query in the "In" filter picker.
    in_picker_query: String,
    /// Precomputed normalized query (trimmed, leading `#` stripped, lowercased) for "In" picker.
    in_picker_needle: String,
    /// Virtualized list state backing the open "In" channel/section filter picker popover.
    in_picker_list: ListState,
    /// Memoized flattened rows currently backing `in_picker_list` while `in_picker_open` is true.
    in_picker_cache: Option<InPickerCache>,
    #[cfg(test)]
    in_picker_row_builds: std::cell::Cell<usize>,
    /// Precomputed `"@<display name>"` label for the `at_user` mention sub-filter.
    self_mention_label: SharedString,
    add_menu_open: bool,
    select_menu_open: bool,
    /// Whether the title-bar `⋮` Settings ("What to show in Activity") popover is open.
    settings_menu_open: bool,
    /// Current "What to show in Activity" preferences (hydrated from `userBoot.prefs` in live mode).
    settings: slackless_core::ActivitySettings,
    /// In-flight optimistic overrides for `settings` until the matching snapshot lands.
    pending_settings: PendingActivitySettings,
    /// Whether bulk-select mode is active (row checkboxes, bulk toolbar actions, selection banner).
    bulk_mode: bool,
    /// When set via the banner's "Select everything in <Tab>" link, newly landed rows from
    /// `show_remote` / `append_remote` that pass the active view are auto-selected while bulk
    /// mode remains active.
    select_all_in_view: bool,
    /// Bulk-selected item identities (`Arc`-backed `ItemId`s so lookup and cloning allocate nothing).
    bulk_selected: HashSet<ItemId>,
    /// Whether the inline toolbar search filter field is open.
    search_open: bool,
    /// Inline search filter input state (created lazily when opened, since `ActivityFeed::new`
    /// has no `&mut Window`).
    search_input: Option<Entity<InputState>>,
    /// Subscription observing `search_input` edits.
    _search_subscription: Option<Subscription>,
    /// Raw search query as typed by the user (preserved across tab switches).
    search_query: String,
    /// Precomputed trimmed/lowercased search query used inside `rebuild_visible`.
    search_needle: String,
    /// Whether the "Save this view" custom-view creation dialog is open.
    custom_view_dialog_open: bool,
    /// Single-line name input for the "Save this view" dialog (created lazily when opened).
    custom_view_name_input: Option<Entity<InputState>>,
    /// Subscription observing `custom_view_name_input` edits and Enter submission.
    _custom_view_name_subscription: Option<Subscription>,
    /// Current text of the "Save this view" name field (clamped to `CUSTOM_VIEW_NAME_MAX_CHARS`).
    custom_view_name: String,
    /// Monotonic counter paired with epoch seconds for unique `AddedView::Custom` ids within this
    /// workspace's `added_views`.
    next_custom_view_seq: u64,
    vips: Vips,
    load: Load,
    /// Virtualized list state for the feed (`activity-page`), keeping layout O(visible) up to
    /// `MAX_ITEMS`, preserving scroll position across tail appends, and driving keyboard reveal
    /// and near-end paging.
    list: ListState,
    /// Cursor for the next older `activity.feed` page (`None` when exhausted or in fixture mode).
    next_cursor: Option<String>,
    /// In-flight / error state for older-page fetches (stops duplicate or looping requests).
    more_load: MoreLoad,
    /// Cursor currently in flight; matched against incoming continuation responses and inserted
    /// into `followed_cursors` once its page lands.
    in_flight_cursor: Option<String>,
    /// Cursors already followed in this paging session (loop guard if Slack repeats a cursor).
    followed_cursors: HashSet<String>,
    /// True once at least one continuation page has been appended since the last page-one load.
    has_appended_pages: bool,
    /// Logical scroll top at which the last continuation was requested or landed, preventing the
    /// first post-append render (before prepaint refreshes item bounds) or minute-tick redraws
    /// from firing another page before the user scrolls further.
    last_load_scroll_top: Option<ListOffset>,
    /// Automatic continuation pages already requested in the current tab/filter session for a
    /// non-overflowing list (capped at `MAX_AUTO_FILL_PAGES`).
    auto_fill_pages: u8,
    /// Viewport height at which the current visible list was observed to already overflow, so
    /// `on_children_prepainted` skips scheduling an auto-fill check on every subsequent frame
    /// until items/filters change or the viewport grows taller.
    auto_fill_overflow_height: Option<Pixels>,
    /// Keyboard-selected visible row index (`Up` / `Down` / `Enter` in Activity).
    selected: Option<usize>,
}

impl EventEmitter<ActivityEvent> for ActivityFeed {}

impl Focusable for ActivityFeed {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ActivityFeed {
    pub fn new(fixtures: Arc<Fixtures>, cx: &mut App) -> Entity<ActivityFeed> {
        cx.new(|cx| {
            let focus = cx.focus_handle();
            let sections = SectionIndex::from_sections(&fixtures.sections);
            let self_mention = self_mention_label(&fixtures);
            let items = if fixtures.sample {
                fixture_items(&fixtures)
            } else {
                Vec::new()
            };
            let list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW));
            let activity_settings = fixtures.activity_settings;
            let mut feed = ActivityFeed {
                focus,
                active_popouts: Arc::new(AtomicUsize::new(0)),
                _tick: cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(60))
                            .await;
                        if this
                            .update(cx, |feed: &mut Self, cx| {
                                let today = LocalCivil::now().day_index;
                                if today != feed.cached_now_day {
                                    feed.rebuild_visible(false);
                                }
                                cx.notify();
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }),
                fixtures,
                sections,
                items,
                unread_count: 0,
                visible_cache: Vec::new(),
                visible_entries: Vec::new(),
                visible_keys: Vec::new(),
                visible_row_child_indices: Vec::new(),
                fixtures_dirty: false,
                cached_now_day: LocalCivil::now().day_index,
                active_tab: ActivityTab::Fixed(FixedTab::All),
                added_views: Vec::new(),
                density: ActivityDensity::Detailed,
                unreads_only: false,
                filters: FilterBy::default(),
                pre_custom_filters: None,
                filter_popover_open: false,
                notifications_from_menu_open: false,
                mentions_subfilters_open: false,
                in_picker_open: false,
                in_picker_input: None,
                _in_picker_subscription: None,
                in_picker_query: String::new(),
                in_picker_needle: String::new(),
                in_picker_list: ListState::new(0, ListAlignment::Top, px(IN_PICKER_LIST_OVERDRAW)),
                in_picker_cache: None,
                #[cfg(test)]
                in_picker_row_builds: std::cell::Cell::new(0),
                self_mention_label: self_mention,
                add_menu_open: false,
                select_menu_open: false,
                settings_menu_open: false,
                settings: activity_settings,
                pending_settings: PendingActivitySettings::default(),
                bulk_mode: false,
                select_all_in_view: false,
                bulk_selected: HashSet::new(),
                search_open: false,
                search_input: None,
                _search_subscription: None,
                search_query: String::new(),
                search_needle: String::new(),
                custom_view_dialog_open: false,
                custom_view_name_input: None,
                _custom_view_name_subscription: None,
                custom_view_name: String::new(),
                next_custom_view_seq: 0,
                vips: Vips::default(),
                load: Load::Idle,
                list,
                next_cursor: None,
                more_load: MoreLoad::Idle,
                in_flight_cursor: None,
                followed_cursors: HashSet::new(),
                has_appended_pages: false,
                last_load_scroll_top: None,
                auto_fill_pages: 0,
                auto_fill_overflow_height: None,
                selected: None,
            };
            feed.recompute_unread_count();
            feed.rebuild_visible(true);
            feed
        })
    }

    fn recompute_unread_count(&mut self) {
        if self.feed_filter() != ActivityFeedFilter::default() {
            return;
        }
        self.unread_count = self
            .items
            .iter()
            .filter(|item| item.from_page_one && item.unread)
            .count() as u32;
    }

    /// Drop `Section` views whose section no longer exists once the snapshot's sections are known,
    /// adopt renamed section names, and fall back to `All` if the active tab disappeared. Returns
    /// `(views_changed, server_filter_changed)` so callers can persist `added_views` and refetch
    /// page one if leaving a deleted custom view changed `feed_filter()`.
    fn reconcile_section_views(&mut self) -> (bool, bool) {
        let mut changed = false;
        let mut server_filter_changed = false;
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
                let leaving_custom = matches!(active, AddedView::Custom { .. });
                self.active_tab = ActivityTab::Fixed(FixedTab::All);
                if leaving_custom {
                    let prev_feed = self.filters.feed_filter();
                    self.filters = self.pre_custom_filters.take().unwrap_or_default();
                    self.notifications_from_menu_open = false;
                    self.in_picker_open = false;
                    server_filter_changed = prev_feed != self.filters.feed_filter();
                }
            }
            ActivityTab::Added(AddedView::Section { id, name }) => {
                let resolved = self.sections.section_name(id, name);
                if !resolved.is_empty() && resolved != name.as_str() {
                    *name = resolved.to_owned();
                }
            }
            _ => {}
        }
        (changed, server_filter_changed)
    }

    /// Server-side `activity.feed` filter derived from the current `FilterBy` state.
    pub fn feed_filter(&self) -> ActivityFeedFilter {
        self.filters.feed_filter()
    }

    /// Invalidate stale rows and continuation paging state and ask the host app to refetch page
    /// one for the updated server-side filter.
    fn on_server_filter_changed(&mut self, cx: &mut Context<Self>) {
        self.next_cursor = None;
        self.in_flight_cursor = None;
        self.followed_cursors.clear();
        self.more_load = MoreLoad::Idle;
        self.has_appended_pages = false;
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        if !self.fixtures.sample {
            self.items.clear();
            self.selected = None;
            self.load = Load::Loading;
            self.rebuild_visible(true);
        }
        cx.emit(ActivityEvent::Refresh);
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
        let (views_changed, server_filter_changed) = self.reconcile_section_views();
        if server_filter_changed {
            self.on_server_filter_changed(cx);
        }
        self.rebuild_visible(false);
        self.clamp_selection();
        if views_changed {
            cx.emit(ActivityEvent::ViewsChanged);
        }
        cx.notify();
    }

    /// Rebuild `visible_cache`, reset keyboard selection for the new view, and re-render.
    fn refresh_visible(&mut self, reset_scroll: bool, cx: &mut Context<Self>) {
        self.selected = None;
        self.rebuild_visible(reset_scroll);
        cx.notify();
    }

    /// Close the innermost open toolbar/tab/title-bar popover (first the nested "Notifications
    /// from" dropdown, then "Filter by", "In" picker, "+" add-view menu, "Select options", or the
    /// `⋮` Settings menu). Returns `true` when a popover was open and dismissed (used by Escape
    /// handling).
    pub fn dismiss_popover(&mut self, cx: &mut Context<Self>) -> bool {
        if self.notifications_from_menu_open {
            self.notifications_from_menu_open = false;
            cx.notify();
            return true;
        }
        if !self.filter_popover_open
            && !self.in_picker_open
            && !self.add_menu_open
            && !self.select_menu_open
            && !self.settings_menu_open
        {
            return false;
        }
        self.filter_popover_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.add_menu_open = false;
        self.select_menu_open = false;
        self.settings_menu_open = false;
        cx.notify();
        true
    }

    /// Close every open toolbar/tab popover at once (used by the close X button, outer scrim,
    /// and re-entering Activity from navigation).
    pub(crate) fn close_all_popovers(&mut self, cx: &mut Context<Self>) {
        if !self.notifications_from_menu_open
            && !self.filter_popover_open
            && !self.in_picker_open
            && !self.add_menu_open
            && !self.select_menu_open
            && !self.settings_menu_open
        {
            return;
        }
        self.notifications_from_menu_open = false;
        self.filter_popover_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.add_menu_open = false;
        self.select_menu_open = false;
        self.settings_menu_open = false;
        cx.notify();
    }

    fn is_search_focused(&self, window: &Window, cx: &App) -> bool {
        self.search_input
            .as_ref()
            .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Handle `Escape` inside Activity:
    /// 1. When the "Save this view" dialog is open, close it first (before popovers).
    /// 2. When the "In" ("Specific channel or section") picker popover is open, close it.
    /// 3. When the inline search field is open and focused, close it and clear the query.
    /// 4. Otherwise dismiss any open popover ("Filter by", "+", "Select options", or Settings).
    /// 5. Otherwise close the inline search field if open.
    /// 6. Otherwise exit bulk-select mode and clear the bulk selection.
    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.custom_view_dialog_open {
            self.close_custom_view_dialog(window, cx);
            return true;
        }
        if self.in_picker_open {
            self.close_in_picker(window, cx);
            return true;
        }
        if self.search_open && self.is_search_focused(window, cx) {
            self.close_search(window, cx);
            return true;
        }
        if self.dismiss_popover(cx) {
            return true;
        }
        if self.search_open {
            self.close_search(window, cx);
            return true;
        }
        if self.bulk_mode {
            self.clear_bulk_selection();
            cx.notify();
            return true;
        }
        false
    }

    fn clear_bulk_selection(&mut self) {
        self.bulk_mode = false;
        self.select_all_in_view = false;
        self.bulk_selected.clear();
        self.select_menu_open = false;
    }

    fn selected_visible_count(&self) -> usize {
        if self.bulk_selected.is_empty() {
            return 0;
        }
        self.visible_cache
            .iter()
            .filter(|&&ix| self.bulk_selected.contains(&self.items[ix].id))
            .count()
    }

    fn all_visible_selected(&self) -> bool {
        !self.visible_cache.is_empty()
            && !self.bulk_selected.is_empty()
            && self
                .visible_cache
                .iter()
                .all(|&ix| self.bulk_selected.contains(&self.items[ix].id))
    }

    fn extend_bulk_selection_to_visible(&mut self) {
        for &ix in &self.visible_cache {
            self.bulk_selected.insert(self.items[ix].id.clone());
        }
    }

    /// Apply a "Select options" menu choice (`Select all`, `Select reads`, `Select unreads`,
    /// `Custom select`) against currently visible rows and enter bulk-select mode.
    fn apply_bulk_select(&mut self, action: BulkSelectAction, cx: &mut Context<Self>) {
        self.select_menu_open = false;
        self.filter_popover_open = false;
        self.notifications_from_menu_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.add_menu_open = false;
        self.settings_menu_open = false;
        self.bulk_mode = true;
        self.select_all_in_view = false;
        self.bulk_selected.clear();
        match action {
            BulkSelectAction::All => {
                self.extend_bulk_selection_to_visible();
            }
            BulkSelectAction::Reads => {
                for &ix in &self.visible_cache {
                    if !self.items[ix].unread {
                        self.bulk_selected.insert(self.items[ix].id.clone());
                    }
                }
            }
            BulkSelectAction::Unreads => {
                for &ix in &self.visible_cache {
                    if self.items[ix].unread {
                        self.bulk_selected.insert(self.items[ix].id.clone());
                    }
                }
            }
            BulkSelectAction::Custom => {}
        }
        cx.notify();
    }

    /// Toggle the toolbar's "Select all" checkbox: selects every visible row and enters bulk mode,
    /// or clears selection and leaves bulk mode when everything visible is already selected.
    fn toggle_select_all(&mut self, cx: &mut Context<Self>) {
        self.select_menu_open = false;
        if !self.bulk_mode && self.visible_cache.is_empty() {
            return;
        }
        if self.bulk_mode && (self.all_visible_selected() || self.visible_cache.is_empty()) {
            self.clear_bulk_selection();
            cx.notify();
        } else {
            self.apply_bulk_select(BulkSelectAction::All, cx);
        }
    }

    /// Banner link "Select everything in <Tab>": select every loaded row passing the active tab,
    /// filters, and search query, and keep newly landed pages in this view auto-selected while
    /// bulk mode lasts.
    fn select_everything_in_view(&mut self, cx: &mut Context<Self>) {
        self.apply_bulk_select(BulkSelectAction::All, cx);
        self.select_all_in_view = true;
        cx.notify();
    }

    fn toggle_bulk_select_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        if self.bulk_selected.remove(target) {
            self.select_all_in_view = false;
        } else {
            self.bulk_selected.insert(target.clone());
        }
        cx.notify();
    }

    /// Bulk toolbar action "Mark Selected as Read": flip selected unread rows to read locally,
    /// adjust `unread_count` for `from_page_one` rows, emit one `ActivityEvent::Mark { read: true }`
    /// with their handles, clear selection, and leave bulk mode.
    fn mark_selected_as_read(&mut self, cx: &mut Context<Self>) {
        let mut entries = Vec::new();
        let mut changed = false;
        for item in &mut self.items {
            if !self.bulk_selected.contains(&item.id) || !item.unread {
                continue;
            }
            item.unread = false;
            changed = true;
            if item.from_page_one && !self.filters.cleared {
                self.unread_count = self.unread_count.saturating_sub(1);
            }
            if let Some(entry) = item.entry.clone() {
                entries.push(entry);
            }
        }
        self.clear_bulk_selection();
        if !entries.is_empty() {
            cx.emit(ActivityEvent::Mark {
                entries,
                read: true,
            });
        }
        if changed {
            self.rebuild_visible(false);
            self.clamp_selection();
        }
        cx.notify();
    }

    /// Bulk toolbar action "Clear Selected": remove selected rows locally, adjust `unread_count`
    /// for removed unread `from_page_one` rows, emit one `ActivityEvent::Archive` with their
    /// handles, clear selection, and leave bulk mode.
    fn clear_selected(&mut self, cx: &mut Context<Self>) {
        let selected = std::mem::take(&mut self.bulk_selected);
        let mut entries = Vec::new();
        let mut removed_any = false;
        let mut unread_removed: u32 = 0;
        self.items.retain(|item| {
            if selected.contains(&item.id) {
                removed_any = true;
                if item.unread && item.from_page_one {
                    unread_removed = unread_removed.saturating_add(1);
                }
                if let Some(entry) = item.entry.clone() {
                    entries.push(entry);
                }
                false
            } else {
                true
            }
        });
        if !self.filters.cleared {
            self.unread_count = self.unread_count.saturating_sub(unread_removed);
        }
        self.bulk_mode = false;
        self.select_all_in_view = false;
        self.select_menu_open = false;
        if !entries.is_empty() {
            cx.emit(ActivityEvent::Archive { entries });
        }
        if removed_any {
            self.rebuild_visible(false);
            self.clamp_selection();
            if self.items.is_empty() && self.next_cursor.is_some() {
                self.request_next_page(cx);
            }
        }
        cx.notify();
    }

    fn ensure_search_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(existing) = &self.search_input {
            return existing.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Type to filter"));
        let sub = cx.subscribe(
            &input,
            |this: &mut ActivityFeed, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.set_search_query(input.read(cx).value().to_string(), cx);
                }
            },
        );
        self.search_input = Some(input.clone());
        self._search_subscription = Some(sub);
        input
    }

    /// Open the toolbar's inline search filter field and focus it.
    fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_popover_open = false;
        self.notifications_from_menu_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.add_menu_open = false;
        self.select_menu_open = false;
        self.settings_menu_open = false;
        self.search_open = true;
        let input = self.ensure_search_input(window, cx);
        input.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Update the live search filter query (exits bulk mode and rebuilds visible rows).
    fn set_search_query(&mut self, query: String, cx: &mut Context<Self>) {
        if self.search_query == query {
            return;
        }
        self.search_needle = query.trim().to_lowercase();
        self.search_query = query;
        self.clear_bulk_selection();
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        self.refresh_visible(true, cx);
    }

    /// Clear the inline search filter text while keeping the field open and focused.
    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = self.search_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
            input.read(cx).focus_handle(cx).focus(window, cx);
        }
        self.set_search_query(String::new(), cx);
    }

    /// Close the inline search filter field, clear the query, and restore the Search button.
    fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search_open {
            return;
        }
        self.search_open = false;
        if let Some(input) = self.search_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        if !self.search_query.is_empty() {
            self.set_search_query(String::new(), cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn ensure_in_picker_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(existing) = &self.in_picker_input {
            return existing.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(IN_PICKER_PLACEHOLDER));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut ActivityFeed, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let raw = input.read(cx).value().to_string();
                    if this.in_picker_query != raw {
                        this.in_picker_needle = normalize_in_picker_query(&raw);
                        this.in_picker_query = raw;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter {
                    secondary: false, ..
                } => {
                    this.select_first_in_picker_match(window, cx);
                }
                _ => {}
            },
        );
        self.in_picker_input = Some(input.clone());
        self._in_picker_subscription = Some(sub);
        input
    }

    fn reset_in_picker_list(&mut self) {
        self.in_picker_cache = None;
        self.in_picker_list.reset(0);
    }

    fn sync_in_picker_list(&mut self) {
        let up_to_date = self.in_picker_cache.as_ref().is_some_and(|cache| {
            cache.needle == self.in_picker_needle
                && cache.fixtures.shares_data(&self.fixtures)
                && cache.rows.len() == self.in_picker_list.item_count()
        });
        if !up_to_date {
            let options =
                matching_in_picker_options(&self.in_picker_needle, &self.sections, &self.fixtures);
            let (rows, list_height) = build_in_picker_rows(options);
            self.in_picker_list.reset(rows.len());
            self.in_picker_cache = Some(InPickerCache {
                needle: self.in_picker_needle.clone(),
                fixtures: self.fixtures.clone(),
                rows,
                list_height,
            });
        }
    }

    /// Open the "In" ("Specific channel or section") filter chip and focus its search input.
    fn open_in_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_popover_open = false;
        self.notifications_from_menu_open = false;
        self.add_menu_open = false;
        self.select_menu_open = false;
        self.settings_menu_open = false;
        self.in_picker_open = true;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.reset_in_picker_list();
        let input = self.ensure_in_picker_input(window, cx);
        input.update(cx, |state, cx| {
            state.set_value(String::new(), window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn toggle_in_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.in_picker_open {
            self.close_in_picker(window, cx);
        } else {
            self.open_in_picker(window, cx);
        }
    }

    fn close_in_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.in_picker_open {
            return;
        }
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.reset_in_picker_list();
        if let Some(input) = self.in_picker_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn select_specific_target(
        &mut self,
        target: SpecificTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.reset_in_picker_list();
        if let Some(input) = self.in_picker_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        let mut next = self.filters.clone();
        next.specific_target = Some(target);
        self.set_filters(next, cx);
        self.focus.focus(window, cx);
    }

    fn select_first_in_picker_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let options =
            matching_in_picker_options(&self.in_picker_needle, &self.sections, &self.fixtures);
        if let Some(first) = options.into_iter().next() {
            self.select_specific_target(first.into_target(), window, cx);
        }
    }

    fn clear_specific_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.reset_in_picker_list();
        if let Some(input) = self.in_picker_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        if self.filters.specific_target.is_some() {
            let mut next = self.filters.clone();
            next.specific_target = None;
            self.set_filters(next, cx);
        } else {
            cx.notify();
        }
        self.focus.focus(window, cx);
    }

    /// Empty-state "Show all activity" action: resets filters, unreads toggle, search query,
    /// and returns to the All tab, refetching page one if a server-side filter was active.
    fn show_all_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prev_feed = self.filters.feed_filter();
        self.filter_popover_open = false;
        self.notifications_from_menu_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        if let Some(input) = self.in_picker_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        self.search_open = false;
        self.search_query.clear();
        self.search_needle.clear();
        if let Some(input) = self.search_input.clone() {
            input.update(cx, |state, cx| {
                state.set_value(String::new(), window, cx);
            });
        }
        self.unreads_only = false;
        self.active_tab = ActivityTab::Fixed(FixedTab::All);
        self.pre_custom_filters = None;
        self.filters = FilterBy::default();
        self.clear_bulk_selection();
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        if prev_feed != self.filters.feed_filter() {
            self.on_server_filter_changed(cx);
        }
        self.refresh_visible(true, cx);
        self.focus.focus(window, cx);
    }

    fn ensure_custom_view_name_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(existing) = &self.custom_view_name_input {
            return existing.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(CUSTOM_VIEW_NAME_DEFAULT));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut ActivityFeed, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let raw = input.read(cx).value().to_string();
                    let clamped = clamp_custom_view_name(&raw);
                    if clamped != raw {
                        let clamped_for_input = clamped.clone();
                        input.update(cx, |state, cx| {
                            // Single-line `InputState::set_value` leaves the caret at the end.
                            state.set_value(clamped_for_input, window, cx);
                        });
                    }
                    if this.custom_view_name != clamped {
                        this.custom_view_name = clamped;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter {
                    secondary: false, ..
                } => {
                    this.save_custom_view(window, cx);
                }
                _ => {}
            },
        );
        self.custom_view_name_input = Some(input.clone());
        self._custom_view_name_subscription = Some(sub);
        input
    }

    /// Open the "Save this view" dialog prefilled with `"New view"`, selected and focused.
    /// Keeps `filter_popover_open` untouched when opened from the "Filter by" popover so Escape
    /// closes the dialog first (before the popover), while Save closes both.
    fn open_custom_view_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.notifications_from_menu_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.add_menu_open = false;
        self.select_menu_open = false;
        self.settings_menu_open = false;
        self.custom_view_dialog_open = true;
        self.custom_view_name = CUSTOM_VIEW_NAME_DEFAULT.to_owned();
        let input = self.ensure_custom_view_name_input(window, cx);
        input.update(cx, |state, cx| {
            state.set_value(CUSTOM_VIEW_NAME_DEFAULT, window, cx);
            state.select_all(window, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    /// Close the "Save this view" dialog without creating a custom view.
    fn close_custom_view_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.custom_view_dialog_open {
            return;
        }
        self.custom_view_dialog_open = false;
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Generate an id unique within this workspace's `added_views` for a new [`AddedView::Custom`].
    fn next_custom_view_id(&mut self) -> String {
        let now = now_secs();
        loop {
            self.next_custom_view_seq += 1;
            let candidate = format!("{now}-{}", self.next_custom_view_seq);
            let exists = self
                .added_views
                .iter()
                .any(|view| matches!(view, AddedView::Custom { id, .. } if id == &candidate));
            if !exists {
                return candidate;
            }
        }
    }

    /// Save the current filter combination as a new custom view tab if the trimmed name is
    /// non-empty, select it, emit [`ActivityEvent::ViewsChanged`], and close the dialog and
    /// "Filter by" popover.
    fn save_custom_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.custom_view_dialog_open {
            return;
        }
        let raw = self
            .custom_view_name_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_else(|| self.custom_view_name.clone());
        let name = clamp_custom_view_name(raw.trim());
        if name.is_empty() {
            return;
        }
        let id = self.next_custom_view_id();
        let filters = effective_filters(&self.active_tab, &self.filters);
        let view = AddedView::Custom { id, name, filters };
        self.custom_view_dialog_open = false;
        self.filter_popover_open = false;
        self.notifications_from_menu_open = false;
        self.in_picker_open = false;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        // When promoting ad-hoc filters from a non-custom tab into a new custom view, leaving the
        // new custom tab later returns to `FilterBy::default()` rather than re-imposing them.
        if !matches!(
            self.active_tab,
            ActivityTab::Added(AddedView::Custom { .. })
        ) {
            self.pre_custom_filters = Some(FilterBy::default());
        }
        self.focus.focus(window, cx);
        self.add_view(view, cx);
    }

    /// Update `self.filters` across tab transitions involving [`AddedView::Custom`]:
    /// - Entering a Custom tab saves the outgoing non-custom `self.filters` in `pre_custom_filters`
    ///   (unless already set, e.g. by `save_custom_view`) and applies the Custom tab's filters.
    /// - Leaving Custom tab(s) for a fixed or non-custom added tab restores `pre_custom_filters`.
    /// - Switching between fixed / non-custom added tabs keeps `self.filters` unchanged.
    ///
    /// Returns `true` when the server-side [`ActivityFeedFilter`] changed and page one must be
    /// refetched.
    fn apply_tab_filter_transition(&mut self, next_tab: &ActivityTab) -> bool {
        let prev_feed = self.filters.feed_filter();
        let was_custom = matches!(
            self.active_tab,
            ActivityTab::Added(AddedView::Custom { .. })
        );
        match next_tab {
            ActivityTab::Added(AddedView::Custom { filters, .. }) => {
                if !was_custom && self.pre_custom_filters.is_none() {
                    self.pre_custom_filters = Some(self.filters.clone());
                }
                self.filters = filters.clone();
                self.notifications_from_menu_open = false;
                self.in_picker_open = false;
            }
            _ => {
                if was_custom {
                    self.filters = self.pre_custom_filters.take().unwrap_or_default();
                    self.notifications_from_menu_open = false;
                    self.in_picker_open = false;
                }
            }
        }
        prev_feed != self.filters.feed_filter()
    }

    /// Switch the active tab (fixed or user-added view) and refresh visible rows.
    ///
    /// Filter rule: selecting a [`AddedView::Custom`] tab applies its saved [`FilterBy`] state so
    /// the toolbar `Filter (N)` badge and visible rows match the saved view; leaving custom tab(s)
    /// restores the pre-custom filter state; switching between fixed/non-custom added tabs keeps
    /// `self.filters` unchanged.
    pub(crate) fn select_tab(&mut self, tab: ActivityTab, cx: &mut Context<Self>) {
        let same_custom_filters = match &tab {
            ActivityTab::Added(AddedView::Custom { filters, .. }) => *filters == self.filters,
            _ => true,
        };
        if self.active_tab.matches(&tab) && same_custom_filters {
            if self.add_menu_open || self.settings_menu_open {
                self.add_menu_open = false;
                self.settings_menu_open = false;
                cx.notify();
            }
            return;
        }
        let server_changed = self.apply_tab_filter_transition(&tab);
        self.active_tab = tab;
        self.add_menu_open = false;
        self.settings_menu_open = false;
        self.clear_bulk_selection();
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        if server_changed {
            self.on_server_filter_changed(cx);
        }
        self.refresh_visible(true, cx);
    }

    /// Toggle the toolbar's Unreads filter and refresh visible rows.
    pub(crate) fn toggle_unreads(&mut self, cx: &mut Context<Self>) {
        self.unreads_only = !self.unreads_only;
        self.clear_bulk_selection();
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        self.refresh_visible(true, cx);
    }

    /// Replace the "Filter by" popover state and refresh visible rows (refetching page one
    /// whenever the server-side `feed_filter()` changes).
    pub(crate) fn set_filters(&mut self, filters: FilterBy, cx: &mut Context<Self>) {
        let prev_feed = self.filters.feed_filter();
        let next_feed = filters.feed_filter();
        self.filters = filters;
        self.notifications_from_menu_open = false;
        if self.filters.specific_target.is_none() {
            self.in_picker_open = false;
            self.in_picker_query.clear();
            self.in_picker_needle.clear();
        }
        self.clear_bulk_selection();
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        if prev_feed != next_feed {
            self.on_server_filter_changed(cx);
        }
        self.refresh_visible(true, cx);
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
        let next_tab = ActivityTab::Added(view);
        let server_changed = self.apply_tab_filter_transition(&next_tab);
        self.active_tab = next_tab;
        self.add_menu_open = false;
        self.settings_menu_open = false;
        self.clear_bulk_selection();
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        if server_changed {
            self.on_server_filter_changed(cx);
        }
        self.refresh_visible(true, cx);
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
        let reset_scroll =
            matches!(&self.active_tab, ActivityTab::Added(active) if active.same_view(view));
        if reset_scroll {
            let next_tab = ActivityTab::Fixed(FixedTab::All);
            let server_changed = self.apply_tab_filter_transition(&next_tab);
            self.active_tab = next_tab;
            self.clear_bulk_selection();
            self.last_load_scroll_top = None;
            self.auto_fill_pages = 0;
            if server_changed {
                self.on_server_filter_changed(cx);
            }
        }
        self.refresh_visible(reset_scroll, cx);
        cx.emit(ActivityEvent::ViewsChanged);
    }

    /// Update the configured VIP list used by the "Filter by" VIP toggle (`F-SHELL-061`).
    pub fn set_vip_users(&mut self, vip_users: String, cx: &mut Context<Self>) {
        let vips = Vips::parse(&vip_users);
        if self.vips != vips {
            self.vips = vips;
            self.auto_fill_pages = 0;
            self.rebuild_visible(false);
            self.clamp_selection();
            cx.notify();
        }
    }

    fn list_has_footer(&self) -> bool {
        !self.visible_entries.is_empty()
            && matches!(self.more_load, MoreLoad::Loading | MoreLoad::Failed(_))
    }

    fn list_item_count(&self) -> usize {
        self.visible_entries.len() + usize::from(self.list_has_footer())
    }

    /// Sync the virtualized `ListState` footer entry after `more_load` transitions without
    /// changing `visible_entries`.
    fn sync_list_footer(&mut self) {
        let old_count = self.list.item_count();
        let new_count = self.list_item_count();
        if old_count != new_count {
            let base = self.visible_entries.len().min(old_count);
            self.list.splice(base..old_count, new_count - base);
        } else if self.list_has_footer() {
            let footer_ix = self.visible_entries.len();
            self.list.remeasure_items(footer_ix..footer_ix + 1);
        }
        self.visible_keys.truncate(self.visible_entries.len());
        if self.list_has_footer() {
            self.visible_keys.push(VisibleKey::Footer);
        }
    }

    fn build_visible_keys(&self) -> Vec<VisibleKey> {
        let mut keys = Vec::with_capacity(self.list_item_count());
        for entry in &self.visible_entries {
            match entry {
                VisibleEntry::DayHeader(label) => keys.push(VisibleKey::DayHeader(label.clone())),
                VisibleEntry::Row(ix) => keys.push(VisibleKey::for_item(&self.items[*ix])),
            }
        }
        if self.list_has_footer() {
            keys.push(VisibleKey::Footer);
        }
        keys
    }

    fn rebuild_visible(&mut self, reset_scroll: bool) {
        self.auto_fill_overflow_height = None;
        let old_keys = if reset_scroll {
            Vec::new()
        } else {
            std::mem::take(&mut self.visible_keys)
        };
        visible_into(
            &self.items,
            &self.active_tab,
            self.unreads_only,
            &self.filters,
            &self.search_needle,
            &self.sections,
            &self.vips,
            &self.fixtures,
            &mut self.visible_cache,
        );
        let now = LocalCivil::now();
        self.cached_now_day = now.day_index;
        build_visible_entries_at(
            &self.items,
            &self.visible_cache,
            &now,
            &mut self.visible_entries,
            &mut self.visible_row_child_indices,
        );
        let new_keys = self.build_visible_keys();
        let new_list_count = new_keys.len();
        if reset_scroll || old_keys.len() != self.list.item_count() {
            self.list.reset(new_list_count);
        } else {
            for (range, count) in compute_list_splices(&old_keys, &new_keys) {
                self.list.splice(range, count);
            }
        }
        self.visible_keys = new_keys;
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

    /// True when any Activity popover or the "Save this view" modal dialog is open.
    fn has_open_overlay(&self) -> bool {
        self.filter_popover_open
            || self.notifications_from_menu_open
            || self.in_picker_open
            || self.add_menu_open
            || self.select_menu_open
            || self.settings_menu_open
            || self.custom_view_dialog_open
    }

    /// Move keyboard selection up or down across visible Activity items (`F-SHELL-276`).
    pub fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.has_open_overlay() {
            return;
        }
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
        let scroll_ix = self
            .visible_row_child_indices
            .get(next)
            .copied()
            .unwrap_or(next);
        self.list.scroll_to_reveal_item(scroll_ix);
        if forward && next.saturating_add(NEAR_END_ROWS) >= self.visible_cache.len() {
            self.request_next_page(cx);
        }
        cx.notify();
    }

    /// Open the currently keyboard-selected Activity item (`Enter`).
    pub fn open_selected(&mut self, cx: &mut Context<Self>) {
        if self.has_open_overlay() {
            return;
        }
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

    /// Clear keyboard/split-pane row selection highlight (called when closing the Activity split
    /// pane).
    pub(crate) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.selected.take().is_some() {
            cx.notify();
        }
    }

    /// Register an open Pop-out Activity window; dropping the guard decrements the count.
    /// Flushes any deferred snapshot immediately so the popout's first snapshot is fresh.
    pub fn register_popout(&mut self, cx: &mut Context<Self>) -> ActivityPopoutGuard {
        self.active_popouts.fetch_add(1, Ordering::AcqRel);
        if self.fixtures_dirty {
            self.apply_fixtures_refresh(cx);
        }
        ActivityPopoutGuard {
            active_popouts: Arc::clone(&self.active_popouts),
        }
    }

    /// True while at least one Pop-out Activity window is observing this feed.
    pub fn has_open_popout(&self) -> bool {
        self.active_popouts.load(Ordering::Acquire) > 0
    }

    /// Record a workspace snapshot while Activity is hidden: avoids walking up to `MAX_ITEMS`
    /// rows and rebuilding the visible list offscreen; the refresh runs lazily when Activity is
    /// next shown (`set_fixtures` / `render`). Sample mode still refreshes immediately so fixture
    /// unread counts stay current.
    pub fn defer_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let same_data = self.fixtures.shares_data(&fixtures);
        self.fixtures = fixtures;
        if self.fixtures.sample {
            self.apply_fixtures_refresh(cx);
            return;
        }
        if !same_data {
            self.fixtures_dirty = true;
        }
    }

    /// Snapshot refresh while Activity is visible (or on opening Activity): flushes any deferred
    /// snapshot changes, refreshing section membership, channel labels, author/agent lines,
    /// thread participant fallbacks, and reaction bodies without re-walking non-reaction rich text.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let same_data = self.fixtures.shares_data(&fixtures);
        self.fixtures = fixtures;
        if same_data && !self.fixtures_dirty && !self.fixtures.sample {
            return;
        }
        self.apply_fixtures_refresh(cx);
    }

    fn apply_fixtures_refresh(&mut self, cx: &mut Context<Self>) {
        self.fixtures_dirty = false;
        self.sections = SectionIndex::from_sections(&self.fixtures.sections);
        self.self_mention_label = self_mention_label(&self.fixtures);
        let (views_changed, server_filter_changed) = self.reconcile_section_views();
        if server_filter_changed {
            self.on_server_filter_changed(cx);
        }
        if self.fixtures.sample {
            self.items = fixture_items(&self.fixtures);
            self.recompute_unread_count();
        } else {
            self.settings = self
                .pending_settings
                .reconcile(self.fixtures.activity_settings);
            for item in &mut self.items {
                item.refresh_snapshot_derived(&self.fixtures);
            }
        }
        self.rebuild_visible(false);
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
        self.fixtures_dirty = false;
        self.sections = SectionIndex::from_sections(&self.fixtures.sections);
        self.active_tab = ActivityTab::Fixed(FixedTab::All);
        self.added_views.clear();
        self.unreads_only = false;
        self.filters = FilterBy::default();
        self.pre_custom_filters = None;
        self.filter_popover_open = false;
        self.notifications_from_menu_open = false;
        self.mentions_subfilters_open = false;
        self.in_picker_open = false;
        self.in_picker_input = None;
        self._in_picker_subscription = None;
        self.in_picker_query.clear();
        self.in_picker_needle.clear();
        self.reset_in_picker_list();
        self.self_mention_label = self_mention_label(&self.fixtures);
        self.add_menu_open = false;
        self.settings_menu_open = false;
        self.pending_settings = PendingActivitySettings::default();
        self.settings = self.fixtures.activity_settings;
        self.clear_bulk_selection();
        self.search_open = false;
        self.search_input = None;
        self._search_subscription = None;
        self.search_query.clear();
        self.search_needle.clear();
        self.custom_view_dialog_open = false;
        self.custom_view_name_input = None;
        self._custom_view_name_subscription = None;
        self.custom_view_name.clear();
        self.load = Load::Idle;
        self.more_load = MoreLoad::Idle;
        self.next_cursor = None;
        self.in_flight_cursor = None;
        self.followed_cursors.clear();
        self.has_appended_pages = false;
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        self.selected = None;
        if self.fixtures.sample {
            self.items = fixture_items(&self.fixtures);
        } else {
            self.items.clear();
        }
        self.recompute_unread_count();
        self.rebuild_visible(true);
        cx.notify();
    }

    /// Restore a previously known unread badge count right after [`Self::clear_for_workspace`]
    /// so switching to another workspace does not flash the rail/dock badge down to `0` while
    /// the incoming workspace's live activity feed is still fetching.
    pub fn restore_unread_count(&mut self, count: usize, cx: &mut Context<Self>) {
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        if self.unread_count != count {
            self.unread_count = count;
            cx.notify();
        }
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

    fn selected_item_id(&self) -> Option<ItemId> {
        self.selected
            .and_then(|pos| self.visible_cache.get(pos).copied())
            .and_then(|ix| self.items.get(ix))
            .map(|item| item.id.clone())
    }

    fn restore_selected(&mut self, selected_id: Option<ItemId>) {
        self.selected = selected_id.and_then(|target| {
            self.visible_cache
                .iter()
                .position(|&ix| self.items[ix].id.matches(&target))
        });
    }

    /// Whether the virtualized list is scrolled close enough to its bottom edge to load the next
    /// older page. Returns `false` before layout, while sitting at the top, when the last entry
    /// has not yet been measured into the viewport/overdraw window, or while still parked at the
    /// exact scroll top where the previous page was requested/landed.
    fn is_near_end(&self) -> bool {
        let Some(last_ix) = self.visible_entries.len().checked_sub(1) else {
            return false;
        };
        let scroll_top = self.list.logical_scroll_top();
        let scrolled_from_top = scroll_top.item_ix > 0 || scroll_top.offset_in_item > px(0.);
        if !scrolled_from_top || self.last_load_scroll_top == Some(scroll_top) {
            return false;
        }
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return false;
        }
        self.list
            .bounds_for_item(last_ix)
            .is_some_and(|bounds| bounds.bottom() - viewport.bottom() <= px(NEAR_END_PX))
    }

    /// Whether an explicit downward wheel gesture should trigger the next older page: true on a
    /// short or empty filtered list, or whenever the last entry is already measured within
    /// `NEAR_END_PX` of the viewport bottom (even if parked at `last_load_scroll_top`).
    fn is_at_or_near_bottom_for_wheel(&self) -> bool {
        let Some(last_ix) = self.visible_entries.len().checked_sub(1) else {
            return true;
        };
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return false;
        }
        self.list
            .bounds_for_item(last_ix)
            .is_some_and(|bounds| bounds.bottom() - viewport.bottom() <= px(NEAR_END_PX))
    }

    /// True when the active tab/filter has already loaded page one (`!items.is_empty()`), yet the
    /// visible rows fit completely inside the viewport without overflowing (so scroll-driven
    /// paging alone could never fire).
    fn does_not_overflow(&self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let Some(last_ix) = self.visible_entries.len().checked_sub(1) else {
            return true;
        };
        let viewport = self.list.viewport_bounds();
        if viewport.size.height <= px(0.) {
            return false;
        }
        self.list.max_offset_for_scrollbar().y <= px(0.)
            && self
                .list
                .bounds_for_item(last_ix)
                .is_some_and(|bounds| bounds.bottom() <= viewport.bottom())
    }

    /// Automatically request up to `MAX_AUTO_FILL_PAGES` continuation pages per tab/filter
    /// session when the visible list does not overflow the viewport.
    fn maybe_auto_fill(&mut self, cx: &mut Context<Self>) -> bool {
        if self.auto_fill_pages >= MAX_AUTO_FILL_PAGES
            || !matches!(self.load, Load::Idle)
            || !matches!(self.more_load, MoreLoad::Idle)
            || self.next_cursor.is_none()
        {
            return false;
        }
        if !self.does_not_overflow() {
            let viewport = self.list.viewport_bounds();
            if viewport.size.height > px(0.)
                && !self.visible_entries.is_empty()
                && (self.list.max_offset_for_scrollbar().y > px(0.)
                    || self
                        .visible_entries
                        .len()
                        .checked_sub(1)
                        .and_then(|last_ix| self.list.bounds_for_item(last_ix))
                        .is_some_and(|bounds| bounds.bottom() > viewport.bottom()))
            {
                self.auto_fill_overflow_height = Some(viewport.size.height);
            }
            return false;
        }
        if self.request_next_page(cx) {
            self.auto_fill_pages = self.auto_fill_pages.saturating_add(1);
            return true;
        }
        false
    }

    /// Request the next older page once if a cursor exists and no continuation is in flight or
    /// waiting on a manual retry. Returns `true` when a `LoadMore` event was emitted.
    fn request_next_page(&mut self, cx: &mut Context<Self>) -> bool {
        if !matches!(self.more_load, MoreLoad::Idle) {
            return false;
        }
        let Some(cursor) = self.next_cursor.clone() else {
            return false;
        };
        if cursor.is_empty() {
            self.next_cursor = None;
            return false;
        }
        self.more_load = MoreLoad::Loading;
        self.in_flight_cursor = Some(cursor.clone());
        self.last_load_scroll_top = Some(self.list.logical_scroll_top());
        self.sync_list_footer();
        cx.emit(ActivityEvent::LoadMore { cursor });
        true
    }

    /// Slack's page one landed ([`slackless_core::Event::ActivityView`] with `cursor: None`);
    /// replaces rows (deduped consistently with continuations) and resets cursor paging.
    pub fn show_remote(&mut self, feed: SlackFeed, cx: &mut Context<Self>) {
        let selected_id = self.selected_item_id();
        let was_paged = self.has_appended_pages;
        self.more_load = MoreLoad::Idle;
        self.in_flight_cursor = None;
        self.followed_cursors.clear();
        self.has_appended_pages = false;
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        self.next_cursor = feed.next_cursor.filter(|c| !c.is_empty());
        let incoming = feed
            .items
            .into_iter()
            .map(|item| from_remote(item, true, &self.fixtures));
        self.items = dedupe_items(&[], incoming);
        // Sort newest-first by feed timestamp, matching Slack's `ReSP Y` (tie-breaking by key,
        // then message ts).
        self.items.sort_by(compare_activity_order);
        if self.items.len() >= MAX_ITEMS {
            self.items.truncate(MAX_ITEMS);
            self.next_cursor = None;
        }
        self.recompute_unread_count();
        self.load = Load::Idle;
        self.rebuild_visible(was_paged);
        if self.bulk_mode && self.select_all_in_view {
            self.extend_bulk_selection_to_visible();
        }
        self.restore_selected(selected_id);
        cx.notify();
    }

    /// An older page of Slack's feed landed ([`slackless_core::Event::ActivityView`] with
    /// `cursor: Some(cursor)`): ignores stale answers whose `cursor` no longer matches
    /// `in_flight_cursor`, appends deduped rows in feed order while preserving selection and
    /// scroll position, and leaves page-one unread counts untouched.
    pub fn append_remote(&mut self, cursor: &str, feed: SlackFeed, cx: &mut Context<Self>) {
        if self.in_flight_cursor.as_deref() != Some(cursor) {
            return;
        }
        if let Some(in_flight) = self.in_flight_cursor.take() {
            self.followed_cursors.insert(in_flight);
        }
        self.more_load = MoreLoad::Idle;
        self.last_load_scroll_top = Some(self.list.logical_scroll_top());
        self.next_cursor = feed
            .next_cursor
            .filter(|c| !c.is_empty() && !self.followed_cursors.contains(c));

        let selected_id = self.selected_item_id();
        let incoming = dedupe_items(
            &self.items,
            feed.items
                .into_iter()
                .map(|raw| from_remote(raw, false, &self.fixtures)),
        );

        if !incoming.is_empty() {
            self.items.extend(incoming);
            self.has_appended_pages = true;
            self.items.sort_by(compare_activity_order);
            if self.items.len() >= MAX_ITEMS {
                self.items.truncate(MAX_ITEMS);
                self.next_cursor = None;
            }
            self.recompute_unread_count();
            self.rebuild_visible(false);
            if self.bulk_mode && self.select_all_in_view {
                self.extend_bulk_selection_to_visible();
            }
            self.restore_selected(selected_id);
        } else {
            self.sync_list_footer();
        }
        cx.notify();
    }

    /// A live page-one fetch failed; the rows stay and the error shows until Retry.
    pub fn show_error(&mut self, text: &str, cx: &mut Context<Self>) {
        self.load = Load::Failed(text.to_owned());
        cx.notify();
    }

    /// A continuation fetch failed; ignores stale errors whose `cursor` no longer matches
    /// `in_flight_cursor`, otherwise keeps existing rows and `next_cursor` so the footer Retry
    /// can try again without auto-looping on every render.
    pub fn show_more_error(&mut self, cursor: &str, text: &str, cx: &mut Context<Self>) {
        if self.in_flight_cursor.as_deref() != Some(cursor) {
            return;
        }
        self.in_flight_cursor = None;
        self.more_load = MoreLoad::Failed(text.to_owned());
        self.sync_list_footer();
        cx.notify();
    }

    /// Like [`Self::show_remote`], but ignores stale responses whose server-side `filter` no
    /// longer matches the view's active [`Self::feed_filter`].
    pub fn show_remote_for_filter(
        &mut self,
        filter: &ActivityFeedFilter,
        feed: SlackFeed,
        cx: &mut Context<Self>,
    ) {
        if *filter != self.feed_filter() {
            return;
        }
        self.show_remote(feed, cx);
    }

    /// Like [`Self::show_error`], but ignores stale errors whose server-side `filter` no longer
    /// matches the view's active [`Self::feed_filter`].
    pub fn show_error_for_filter(
        &mut self,
        filter: &ActivityFeedFilter,
        err: &str,
        cx: &mut Context<Self>,
    ) {
        if *filter != self.feed_filter() {
            return;
        }
        self.show_error(err, cx);
    }

    /// Like [`Self::append_remote`], but ignores stale continuation pages whose server-side
    /// `filter` no longer matches the view's active [`Self::feed_filter`].
    pub fn append_remote_for_filter(
        &mut self,
        filter: &ActivityFeedFilter,
        cursor: &str,
        feed: SlackFeed,
        cx: &mut Context<Self>,
    ) {
        if *filter != self.feed_filter() {
            return;
        }
        self.append_remote(cursor, feed, cx);
    }

    /// Like [`Self::show_more_error`], but ignores stale continuation errors whose server-side
    /// `filter` no longer matches the view's active [`Self::feed_filter`].
    pub fn show_more_error_for_filter(
        &mut self,
        filter: &ActivityFeedFilter,
        cursor: &str,
        err: &str,
        cx: &mut Context<Self>,
    ) {
        if *filter != self.feed_filter() {
            return;
        }
        self.show_more_error(cursor, err, cx);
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

    fn clear_item_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        if let Some(ix) = self.item_index(target) {
            self.clear_item(ix, cx);
        }
    }

    fn save_item_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        let Some(ix) = self.item_index(target) else {
            return;
        };
        let item = &self.items[ix];
        if item.channel.as_str().is_empty() || item.ts.as_str().is_empty() {
            return;
        }
        let text = item
            .message
            .as_ref()
            .map(|m| self.fixtures.preview(m))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| item.body().to_owned());
        cx.emit(ActivityEvent::SaveForLater {
            channel: item.channel.clone(),
            ts: item.ts.clone(),
            author: item.base_author.to_string(),
            text,
        });
    }

    fn copy_link_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        let Some(ix) = self.item_index(target) else {
            return;
        };
        let item = &self.items[ix];
        if item.channel.as_str().is_empty() || item.ts.as_str().is_empty() {
            return;
        }
        cx.emit(ActivityEvent::CopyLink {
            channel: item.channel.clone(),
            thread_ts: item.thread_ts.clone(),
            ts: item.ts.clone(),
        });
    }

    fn open_in_new_window_by_id(&mut self, target: &ItemId, cx: &mut Context<Self>) {
        let Some(ix) = self.item_index(target) else {
            return;
        };
        let item = &self.items[ix];
        if item.channel.as_str().is_empty() {
            return;
        }
        cx.emit(ActivityEvent::OpenInNewWindow {
            channel: item.channel.clone(),
        });
    }

    /// Roll back an optimistic `"What to show in Activity"` checkbox toggle when Slack rejects
    /// the pref write (`Event::ActivitySettingFailed`), snapping that setting back to the last
    /// confirmed snapshot value while preserving any other in-flight toggles (`P2-2`).
    pub fn clear_pending_setting(&mut self, pref: &str, cx: &mut Context<Self>) {
        let cleared = match pref {
            "activity_dms_opt_out" => self.pending_settings.show_dms.take().is_some(),
            "global_channels_in_activity" => self
                .pending_settings
                .show_all_new_posts_channels
                .take()
                .is_some(),
            "global_reminders_in_activity" => self.pending_settings.show_reminders.take().is_some(),
            _ => false,
        };
        if !cleared {
            return;
        }
        self.settings = slackless_core::ActivitySettings {
            show_dms: self
                .pending_settings
                .show_dms
                .unwrap_or(self.fixtures.activity_settings.show_dms),
            show_all_new_posts_channels: self
                .pending_settings
                .show_all_new_posts_channels
                .unwrap_or(self.fixtures.activity_settings.show_all_new_posts_channels),
            show_reminders: self
                .pending_settings
                .show_reminders
                .unwrap_or(self.fixtures.activity_settings.show_reminders),
        };
        cx.notify();
    }

    /// Roll back all optimistic `"What to show in Activity"` checkbox toggles (e.g. on
    /// `Event::AuthExpired`), snapping every toggle back to the last confirmed snapshot so
    /// checkboxes never stay stuck pending.
    pub fn clear_all_pending_settings(&mut self, cx: &mut Context<Self>) {
        if self.pending_settings == PendingActivitySettings::default() {
            return;
        }
        self.pending_settings = PendingActivitySettings::default();
        self.settings = self.fixtures.activity_settings;
        cx.notify();
    }

    fn clear_item(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.items.len() {
            return;
        }
        let item = self.items.remove(ix);
        self.bulk_selected.remove(&item.id);
        if item.unread && item.from_page_one && !self.filters.cleared {
            self.unread_count = self.unread_count.saturating_sub(1);
        }
        if let Some(entry) = item.entry {
            cx.emit(ActivityEvent::Archive {
                entries: vec![entry],
            });
        }
        self.rebuild_visible(false);
        self.clamp_selection();
        if self.items.is_empty() && self.next_cursor.is_some() {
            self.request_next_page(cx);
        }
        cx.notify();
    }

    fn toggle_read(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get_mut(ix) else {
            return;
        };
        item.unread = !item.unread;
        let now_unread = item.unread;
        let from_page_one = item.from_page_one;
        let read = !now_unread;
        let entry = item.entry.clone();
        if from_page_one && !self.filters.cleared {
            if now_unread {
                self.unread_count = self.unread_count.saturating_add(1);
            } else {
                self.unread_count = self.unread_count.saturating_sub(1);
            }
        }
        if let Some(entry) = entry {
            cx.emit(ActivityEvent::Mark {
                entries: vec![entry],
                read,
            });
        }
        self.rebuild_visible(false);
        self.clamp_selection();
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn toggle_read_for_test(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.toggle_read(ix, cx);
    }

    #[cfg(test)]
    pub(crate) fn paging_state_for_test(&self) -> (usize, Option<&str>, bool, bool) {
        (
            self.items.len(),
            self.next_cursor.as_deref(),
            matches!(self.load, Load::Failed(_)),
            matches!(self.more_load, MoreLoad::Failed(_)),
        )
    }

    #[cfg(test)]
    pub(crate) fn request_next_page_for_test(&mut self, cx: &mut Context<Self>) -> bool {
        self.request_next_page(cx)
    }

    #[cfg(test)]
    pub(crate) fn set_filter_popover_open_for_test(&mut self, open: bool, cx: &mut Context<Self>) {
        self.filter_popover_open = open;
        if !open {
            self.notifications_from_menu_open = false;
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_popover_open_for_test(&self) -> bool {
        self.filter_popover_open
            || self.notifications_from_menu_open
            || self.in_picker_open
            || self.add_menu_open
            || self.select_menu_open
            || self.settings_menu_open
    }

    #[cfg(test)]
    pub(crate) fn is_settings_menu_open_for_test(&self) -> bool {
        self.settings_menu_open
    }

    #[cfg(test)]
    pub(crate) fn activity_settings_for_test(&self) -> slackless_core::ActivitySettings {
        self.settings
    }

    #[cfg(test)]
    pub(crate) fn is_bulk_mode_for_test(&self) -> bool {
        self.bulk_mode
    }

    #[cfg(test)]
    pub(crate) fn is_search_open_for_test(&self) -> bool {
        self.search_open
    }

    #[cfg(test)]
    pub(crate) fn density_for_test(&self) -> ActivityDensity {
        self.density
    }

    /// Switch between Detailed (multi-line) and Dense (single-line) rows, invalidating cached
    /// `ListState` heights so the virtualized list remeasures every entry at the new density.
    fn set_density(&mut self, density: ActivityDensity, cx: &mut Context<Self>) {
        if self.density == density {
            return;
        }
        self.density = density;
        self.last_load_scroll_top = None;
        self.auto_fill_pages = 0;
        let count = self.list.item_count();
        if count > 0 {
            self.list.remeasure_items(0..count);
        }
        cx.notify();
    }

    fn retry_next_page(&mut self, cx: &mut Context<Self>) -> bool {
        self.more_load = MoreLoad::Idle;
        let started = self.request_next_page(cx);
        if !started {
            self.sync_list_footer();
        }
        cx.notify();
        started
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(item) = self.items.get_mut(ix) else {
            return;
        };
        let was_unread = item.unread;
        let from_page_one = item.from_page_one;
        item.unread = false;
        let channel = item.channel.clone();
        let thread_ts = item.thread_ts.clone();
        let ts = item.ts.clone();
        let entry = if was_unread { item.entry.clone() } else { None };
        if was_unread && from_page_one && !self.filters.cleared {
            self.unread_count = self.unread_count.saturating_sub(1);
        }
        if let Some(entry) = entry {
            cx.emit(ActivityEvent::Mark {
                entries: vec![entry],
                read: true,
            });
        }
        if !channel.as_str().is_empty() {
            cx.emit(ActivityEvent::Open {
                channel,
                thread_ts,
                ts,
            });
        }
        self.rebuild_visible(false);
        self.selected = self.visible_cache.iter().position(|&visible| visible == ix);
        self.clamp_selection();
        cx.notify();
    }

    /// Render one virtualized list entry (`visible_entries` day header/row or trailing paging
    /// footer) read-only during `List::prepaint`.
    fn render_list_entry(
        &self,
        entry_ix: usize,
        selected: Option<usize>,
        clock_24h: bool,
        feed: WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let (fg, dim, border) = (theme.foreground, theme.muted_foreground, theme.border);
        if let Some(entry) = self.visible_entries.get(entry_ix) {
            return match entry {
                VisibleEntry::DayHeader(label) => {
                    day_header_row(entry_ix, label.clone(), fg, border).into_any_element()
                }
                VisibleEntry::Row(ix) => match self.density {
                    ActivityDensity::Detailed => self
                        .row(*ix, selected == Some(*ix), clock_24h, feed, cx)
                        .into_any_element(),
                    ActivityDensity::Dense => self
                        .dense_row(*ix, selected == Some(*ix), clock_24h, feed, cx)
                        .into_any_element(),
                },
            };
        }
        self.more_load_footer(dim, border, feed)
            .unwrap_or_else(|| div().into_any_element())
    }

    fn more_load_footer(
        &self,
        dim: Hsla,
        border: Hsla,
        feed: WeakEntity<Self>,
    ) -> Option<AnyElement> {
        match &self.more_load {
            MoreLoad::Loading => Some(
                v_flex()
                    .id("activity-loading-more")
                    .w_full()
                    .items_center()
                    .py_3()
                    .text_xs()
                    .text_color(dim)
                    .child("Loading older…")
                    .into_any_element(),
            ),
            MoreLoad::Failed(text) => Some(
                v_flex()
                    .w_full()
                    .px_4()
                    .py_2()
                    .child(
                        h_flex()
                            .id("activity-more-error")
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
                                    .child(format!("Could not load older activity: {text}")),
                            )
                            .child(
                                Button::new("activity-more-retry")
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::RotateCw)
                                    .tooltip("Try again")
                                    .on_click(move |_, _, cx| {
                                        if let Some(entity) = feed.upgrade() {
                                            entity.update(cx, |this, cx| {
                                                this.retry_next_page(cx);
                                            });
                                        }
                                    }),
                            ),
                    )
                    .into_any_element(),
            ),
            MoreLoad::Idle => None,
        }
    }

    fn row_avatar(&self, item: &Item, size: f32) -> Div {
        let base_name = item.base_author.as_ref();
        let avatar_key = item
            .actor
            .as_ref()
            .map_or(item.channel.as_str(), UserId::as_str);
        let fallback = Message::default();
        if item.kind == ActivityKind::Reaction {
            if let Some(actor) = item.actor.as_ref() {
                user_chip(&self.fixtures, actor, size)
            } else {
                author_avatar(&self.fixtures, &fallback, avatar_key, base_name, size)
            }
        } else {
            author_avatar(
                &self.fixtures,
                item.message.as_ref().unwrap_or(&fallback),
                avatar_key,
                base_name,
                size,
            )
        }
    }

    fn bulk_select_checkbox(
        &self,
        ix: usize,
        row_id: ItemId,
        bulk_checked: bool,
        select_label: SharedString,
        feed: WeakEntity<Self>,
        align_top: bool,
    ) -> impl IntoElement + use<> {
        h_flex()
            .id(("activity-row-select-wrap", ix))
            .flex_none()
            .items_center()
            .when(align_top, |wrap| wrap.pt_2())
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(|_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                Checkbox::new(("activity-row-select", ix))
                    .debug_selector(move || format!("activity-row-select-{ix}"))
                    .accessibility_label(select_label)
                    .checked(bulk_checked)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        if let Some(entity) = feed.upgrade() {
                            entity.update(cx, |this, cx| {
                                this.toggle_bulk_select_by_id(&row_id, cx);
                            });
                        }
                    }),
            )
    }

    fn read_toggle_button(
        &self,
        ix: usize,
        unread: bool,
        row_id: ItemId,
        feed: WeakEntity<Self>,
    ) -> impl IntoElement + use<> {
        let label = if unread {
            "Mark as read"
        } else {
            "Mark as unread"
        };
        Button::new(("activity-read", ix))
            .debug_selector(move || format!("activity-read-{ix}"))
            .ghost()
            .with_size(Size::XSmall)
            .icon(if unread {
                IconName::Check
            } else {
                IconName::Dot
            })
            .accessibility_label(label)
            .tooltip(label)
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if let Some(entity) = feed.upgrade() {
                    entity.update(cx, |this, cx| this.toggle_read_by_id(&row_id, cx));
                }
            })
    }

    fn clear_item_button(
        &self,
        ix: usize,
        row_id: ItemId,
        feed: WeakEntity<Self>,
    ) -> impl IntoElement + use<> {
        Button::new(("activity-clear", ix))
            .debug_selector(move || format!("activity-clear-{ix}"))
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::Trash)
            .accessibility_label("Clear")
            .tooltip("Clear")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                if let Some(entity) = feed.upgrade() {
                    entity.update(cx, |this, cx| this.clear_item_by_id(&row_id, cx));
                }
            })
    }

    fn more_actions_button(
        &self,
        ix: usize,
        unread: bool,
        row_id: ItemId,
        feed: WeakEntity<Self>,
    ) -> impl IntoElement + use<> {
        let read_label = if unread {
            "Mark as read"
        } else {
            "Mark as unread"
        };
        let read_icon = if unread {
            IconName::Check
        } else {
            IconName::Dot
        };
        Button::new(("activity-more", ix))
            .debug_selector(move || format!("activity-more-{ix}"))
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::EllipsisVertical)
            .accessibility_label("More actions")
            .tooltip("More actions")
            .on_click(|_, _, cx| cx.stop_propagation())
            .dropdown_menu(move |menu, _, _| {
                let (f_save, id_save) = (feed.clone(), row_id.clone());
                let (f_copy, id_copy) = (feed.clone(), row_id.clone());
                let (f_win, id_win) = (feed.clone(), row_id.clone());
                let (f_read, id_read) = (feed.clone(), row_id.clone());
                let (f_clear, id_clear) = (feed.clone(), row_id.clone());
                menu.item(
                    PopupMenuItem::new("Save for later")
                        .icon(IconName::Bookmark)
                        .on_click(move |_, _, cx| {
                            if let Some(entity) = f_save.upgrade() {
                                entity.update(cx, |this, cx| this.save_item_by_id(&id_save, cx));
                            }
                        }),
                )
                .item(
                    PopupMenuItem::new("Copy link")
                        .icon(IconName::Link)
                        .on_click(move |_, _, cx| {
                            if let Some(entity) = f_copy.upgrade() {
                                entity.update(cx, |this, cx| this.copy_link_by_id(&id_copy, cx));
                            }
                        }),
                )
                .item(
                    PopupMenuItem::new("Open in new window")
                        .icon(IconName::ExternalLink)
                        .on_click(move |_, _, cx| {
                            if let Some(entity) = f_win.upgrade() {
                                entity.update(cx, |this, cx| {
                                    this.open_in_new_window_by_id(&id_win, cx)
                                });
                            }
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(read_label)
                        .icon(read_icon)
                        .on_click(move |_, _, cx| {
                            if let Some(entity) = f_read.upgrade() {
                                entity.update(cx, |this, cx| this.toggle_read_by_id(&id_read, cx));
                            }
                        }),
                )
                .item(PopupMenuItem::new("Clear").icon(IconName::Trash).on_click(
                    move |_, _, cx| {
                        if let Some(entity) = f_clear.upgrade() {
                            entity.update(cx, |this, cx| this.clear_item_by_id(&id_clear, cx));
                        }
                    },
                ))
            })
    }

    /// Row `ix` of the feed in [`ActivityDensity::Detailed`] mode; `is_selected` draws the
    /// keyboard selection.
    fn row(
        &self,
        ix: usize,
        is_selected: bool,
        clock_24h: bool,
        feed: WeakEntity<Self>,
        cx: &App,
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
        let author_line = item.author_line.clone();
        let avatar = self.row_avatar(item, 36.);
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
                    .line_clamp(1)
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(text)
                    .into_any_element(),
            }
        } else {
            let line_count = item.snippet_lines.len();
            let clamp = snippet_line_clamp(line_count);
            v_flex()
                .min_w_0()
                // Inline link chips split the paragraph, so cap the height as well.
                .max_h(px(40.))
                .overflow_hidden()
                .children(item.snippet_lines.iter().enumerate().map(|(n, line)| {
                    render_preview(
                        &memoized_preview(line.as_ref(), &self.fixtures, cx),
                        fg,
                        format!("activity-{ix}-{n}"),
                        cx,
                    )
                    .line_clamp(clamp)
                    .text_ellipsis()
                }))
                .into_any_element()
        };
        let is_agent = item.is_agent;
        let bulk_mode = self.bulk_mode;
        let bulk_checked = bulk_mode && self.bulk_selected.contains(&item.id);
        let select_label = item.select_label.clone();
        h_flex()
            .id(("activity-row", ix))
            .debug_selector(move || format!("activity-row-{ix}"))
            .w_full()
            .group(group.clone())
            .items_start()
            .gap_3()
            .px_4()
            .py_2()
            // Slack separates the items with hairlines.
            .border_b_1()
            .border_color(border)
            .when(is_selected, |row| row.bg(theme.warning.opacity(0.16)))
            .when(bulk_checked && !is_selected, |row| {
                row.bg(hover.opacity(0.45))
            })
            .cursor_pointer()
            .hover(|row| row.bg(hover))
            .when(bulk_mode, |row| {
                row.child(self.bulk_select_checkbox(
                    ix,
                    row_id.clone(),
                    bulk_checked,
                    select_label,
                    feed.clone(),
                    true,
                ))
            })
            .child(avatar)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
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
                            .when(is_agent, |hdr| hdr.child(agent_badge(cx)))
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
                    .child(context_line(item, dim, fg))
                    .children(reaction_pills),
            )
            .child(self.row_edge(ix, unread, row_id.clone(), feed.clone(), cx))
            .on_click(move |_, _, cx| {
                if let Some(entity) = feed.upgrade() {
                    entity.update(cx, |this, cx| this.open_by_id(&row_id, cx));
                }
            })
    }

    /// Row `ix` of the feed in [`ActivityDensity::Dense`] (single-line inbox) mode: fixed tight
    /// height with unread dot, compact avatar + kind glyph, author name, single-line ellipsized
    /// snippet, relative timestamp, and hover read-toggle action.
    fn dense_row(
        &self,
        ix: usize,
        is_selected: bool,
        clock_24h: bool,
        feed: WeakEntity<Self>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let item = &self.items[ix];
        let theme = cx.theme();
        let (dim, hover, fg, border) = (
            theme.muted_foreground,
            theme.accent,
            theme.foreground,
            theme.border,
        );
        let (badge_bg, _) = crate::theme::mention_badge(cx);
        let unread = item.unread;
        let has_unread = unread_badge_count(unread, item.count) > 0;
        let author_line = item.author_line.clone();
        let avatar = self.row_avatar(item, 20.);
        let kind_el: Option<AnyElement> = if item.kind == ActivityKind::Reaction
            && let Some(shortcode) = item.reaction.as_deref().filter(|s| !s.is_empty())
        {
            Some(
                h_flex()
                    .debug_selector(move || format!("activity-dense-reaction-emoji-{ix}"))
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .child(emoji::emoji_element(shortcode, &self.fixtures, px(13.)))
                    .into_any_element(),
            )
        } else {
            dense_kind_icon(item.kind).map(|icon| {
                Icon::new(icon)
                    .flex_none()
                    .size(px(12.))
                    .text_color(dim)
                    .into_any_element()
            })
        };
        let row_id = item.id.clone();
        let group = SharedString::from(format!("activity-group-{ix}"));
        let is_agent = item.is_agent;
        let bulk_mode = self.bulk_mode;
        let bulk_checked = bulk_mode && self.bulk_selected.contains(&item.id);
        let select_label = item.select_label.clone();

        let snippet_el: AnyElement = if item.kind == ActivityKind::Reaction {
            let body = item.body();
            let text = item.reaction_body.clone().unwrap_or_else(|| {
                item_reaction_body(item.reaction.as_deref(), body, &self.fixtures)
            });
            match reaction_image(item.reaction.as_deref(), &text, &self.fixtures) {
                Some((art, rest)) => h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child("Reacted")
                    .child(art.element(px(14.)))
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
                    .line_clamp(1)
                    .text_ellipsis()
                    .overflow_hidden()
                    .child(text)
                    .into_any_element(),
            }
        } else if item.dense_snippet.is_empty() {
            div().into_any_element()
        } else {
            render_preview(
                &memoized_preview(item.dense_snippet.as_ref(), &self.fixtures, cx),
                fg,
                format!("activity-dense-{ix}"),
                cx,
            )
            .line_clamp(1)
            .text_ellipsis()
            .overflow_hidden()
            .into_any_element()
        };

        h_flex()
            .id(("activity-row", ix))
            .debug_selector(move || format!("activity-row-{ix}"))
            .w_full()
            .h(px(DENSE_ROW_HEIGHT))
            .overflow_hidden()
            .group(group.clone())
            .items_center()
            .gap_2()
            .px_4()
            .border_b_1()
            .border_color(border)
            .when(is_selected, |row| row.bg(theme.warning.opacity(0.16)))
            .when(bulk_checked && !is_selected, |row| {
                row.bg(hover.opacity(0.45))
            })
            .cursor_pointer()
            .hover(|row| row.bg(hover))
            .when(bulk_mode, |row| {
                row.child(self.bulk_select_checkbox(
                    ix,
                    row_id.clone(),
                    bulk_checked,
                    select_label,
                    feed.clone(),
                    false,
                ))
            })
            .child(
                h_flex()
                    .flex_none()
                    .w(px(8.))
                    .items_center()
                    .justify_center()
                    .when(has_unread, |slot| {
                        slot.child(
                            div()
                                .debug_selector(move || format!("activity-row-unread-{ix}"))
                                .size(px(6.))
                                .rounded_full()
                                .bg(badge_bg),
                        )
                    }),
            )
            .child(avatar)
            .children(kind_el)
            .child(
                div()
                    .flex_none()
                    .max_w(px(120.))
                    .truncate()
                    .font_weight(if unread {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .child(author_line),
            )
            .when(is_agent, |row| row.child(agent_badge(cx)))
            .child(
                div()
                    .debug_selector(move || format!("activity-row-dense-{ix}"))
                    .flex_1()
                    .min_w_0()
                    .line_height(px(20.))
                    .max_h(px(20.))
                    .overflow_hidden()
                    .child(snippet_el),
            )
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(dim)
                            .child(item.stamp(clock_24h)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .invisible()
                            .group_hover(group, |el| el.visible())
                            .child(self.read_toggle_button(
                                ix,
                                unread,
                                row_id.clone(),
                                feed.clone(),
                            ))
                            .child(self.clear_item_button(ix, row_id.clone(), feed.clone()))
                            .child(self.more_actions_button(
                                ix,
                                unread,
                                row_id.clone(),
                                feed.clone(),
                            )),
                    ),
            )
            .on_click(move |_, _, cx| {
                if let Some(entity) = feed.upgrade() {
                    entity.update(cx, |this, cx| this.open_by_id(&row_id, cx));
                }
            })
    }

    /// The row's right edge: the unread pill (or subtle read checkmark) and the hover action bar.
    fn row_edge(
        &self,
        ix: usize,
        unread: bool,
        row_id: ItemId,
        feed: WeakEntity<Self>,
        cx: &App,
    ) -> impl IntoElement {
        let (badge_bg, badge_fg) = crate::theme::mention_badge(cx);
        let dim = cx.theme().muted_foreground;
        let group = SharedString::from(format!("activity-group-{ix}"));
        // Slack counts an unread item as at least one; read items never show the unread pill.
        let item = &self.items[ix];
        let count = unread_badge_count(unread, item.count);
        v_flex()
            .flex_none()
            .items_end()
            .gap_1()
            .child(if count > 0 {
                div()
                    .mt_1()
                    .min_w(px(18.))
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
            } else {
                div()
                    .debug_selector(move || format!("activity-row-read-check-{ix}"))
                    .mt_1()
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .group_hover(group.clone(), |el| el.invisible())
                    .child(
                        Icon::new(IconName::Check)
                            .size(px(13.))
                            .text_color(dim.opacity(0.6)),
                    )
            })
            .child(
                h_flex()
                    .items_center()
                    .gap_0p5()
                    .invisible()
                    .group_hover(group, |el| el.visible())
                    .child(self.read_toggle_button(ix, unread, row_id.clone(), feed.clone()))
                    .child(self.clear_item_button(ix, row_id.clone(), feed.clone()))
                    .child(self.more_actions_button(ix, unread, row_id, feed)),
            )
    }

    /// Two-option layout toggle in the Activity title bar (Slack's `ActivityFilterLayoutToggle`):
    /// Dense (single-line, `menu` icon) vs Detailed (multi-line, `table` icon).
    fn density_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let is_dense = self.density == ActivityDensity::Dense;
        let is_detailed = self.density == ActivityDensity::Detailed;
        h_flex()
            .id("activity-density-toggle")
            .debug_selector(|| "activity-density-toggle".to_owned())
            .items_center()
            .gap_0p5()
            .p_0p5()
            .rounded_md()
            .border_1()
            .border_color(border)
            .child(
                Button::new("activity-density-detailed")
                    .debug_selector(|| "activity-density-detailed".to_owned())
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(IconName::Table)
                    .selected(is_detailed)
                    .toggled(is_detailed)
                    .accessibility_label("Detailed")
                    .tooltip("View as detailed")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_density(ActivityDensity::Detailed, cx);
                    })),
            )
            .child(
                Button::new("activity-density-dense")
                    .debug_selector(|| "activity-density-dense".to_owned())
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(IconName::Menu)
                    .selected(is_dense)
                    .toggled(is_dense)
                    .accessibility_label("Dense")
                    .tooltip("View as dense")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_density(ActivityDensity::Dense, cx);
                    })),
            )
    }

    /// Toggle one of the "What to show in Activity" checkboxes from the title-bar Settings menu,
    /// keeping the menu open (matching Slack's `closeOnSelect: false`).
    fn toggle_activity_setting(
        &mut self,
        toggle: fn(bool) -> ActivitySettingToggle,
        explicit: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let (slot, pending) = match toggle(false) {
            ActivitySettingToggle::Dms(_) => (
                &mut self.settings.show_dms,
                &mut self.pending_settings.show_dms,
            ),
            ActivitySettingToggle::AllNewPostsChannels(_) => (
                &mut self.settings.show_all_new_posts_channels,
                &mut self.pending_settings.show_all_new_posts_channels,
            ),
            ActivitySettingToggle::Reminders(_) => (
                &mut self.settings.show_reminders,
                &mut self.pending_settings.show_reminders,
            ),
        };
        let next = explicit.unwrap_or(!*slot);
        if *slot == next {
            return;
        }
        *slot = next;
        if !self.fixtures.sample {
            *pending = Some(next);
        }
        cx.emit(ActivityEvent::ToggleSetting(toggle(next)));
        cx.notify();
    }

    /// Title-bar `⋮` Settings button and its "What to show in Activity" popover (Slack's
    /// `ActivitySettingsMenu`, sitting right of the Detailed / Dense layout toggle).
    fn settings_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.settings_menu_open;
        let popover = open.then(|| self.settings_menu_popover(cx));
        div()
            .relative()
            .child(
                Button::new("activity-settings-btn")
                    .debug_selector(|| "activity-settings-btn".to_owned())
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(IconName::EllipsisVertical)
                    .selected(open)
                    .toggled(open)
                    .accessibility_label("Settings")
                    .tooltip("Settings")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.filter_popover_open = false;
                        this.notifications_from_menu_open = false;
                        this.in_picker_open = false;
                        this.in_picker_query.clear();
                        this.in_picker_needle.clear();
                        this.add_menu_open = false;
                        this.select_menu_open = false;
                        this.settings_menu_open = !this.settings_menu_open;
                        if this.settings_menu_open {
                            this.focus.focus(window, cx);
                        }
                        cx.notify();
                    })),
            )
            .children(popover.map(|panel| {
                div().absolute().top(relative(1.)).right_0().mt_1().child(
                    deferred(
                        anchored()
                            .anchor(Anchor::TopRight)
                            .snap_to_window_with_margin(Edges::all(px(8.)))
                            .child(panel),
                    )
                    .with_priority(1),
                )
            }))
    }

    /// Popover under the title-bar `⋮` Settings button: "What to show in Activity" checkboxes
    /// (DMs and group DMs, Channels set to "All new posts", Reminders from to-dos), a separator,
    /// and "See all notification settings".
    fn settings_menu_popover(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, dim, border, popover_bg, hover) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.popover,
            theme.accent,
        );
        let weak = cx.entity().downgrade();
        let settings = self.settings;
        let check_row = |id: &'static str,
                         label: &'static str,
                         checked: bool,
                         ctor: fn(bool) -> ActivitySettingToggle| {
            let this_cb = weak.clone();
            let this_row = weak.clone();
            let row_id = SharedString::from(format!("{id}-row"));
            let row_selector = row_id.clone();
            h_flex()
                .id(row_id)
                .debug_selector(move || row_selector.to_string())
                .items_center()
                .gap_2()
                .px_2()
                .py_1p5()
                .rounded_md()
                .cursor_pointer()
                .hover(move |row| row.bg(hover))
                .child(
                    Checkbox::new(id)
                        .debug_selector(move || id.to_owned())
                        .accessibility_label(label)
                        .checked(checked)
                        .on_click(move |next, _, cx| {
                            cx.stop_propagation();
                            let _ = this_cb.update(cx, |this, cx| {
                                this.toggle_activity_setting(ctor, Some(*next), cx);
                            });
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(fg)
                        .child(label),
                )
                .on_click(move |_, _, cx| {
                    let _ = this_row.update(cx, |this, cx| {
                        this.toggle_activity_setting(ctor, None, cx);
                    });
                })
        };

        v_flex()
            .id("activity-settings-popover")
            .debug_selector(|| "activity-settings-popover".to_owned())
            .w(px(280.))
            .py_1p5()
            .px_1p5()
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
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(dim)
                    .child("What to show in Activity"),
            )
            .child(check_row(
                "activity-settings-dms",
                "DMs and group DMs",
                settings.show_dms,
                ActivitySettingToggle::Dms,
            ))
            .child(check_row(
                "activity-settings-channels",
                "Channels set to \u{201C}All new posts\u{201D}",
                settings.show_all_new_posts_channels,
                ActivitySettingToggle::AllNewPostsChannels,
            ))
            .child(check_row(
                "activity-settings-reminders",
                "Reminders from to-dos",
                settings.show_reminders,
                ActivitySettingToggle::Reminders,
            ))
            .child(div().h(px(1.)).my_1().bg(border))
            .child(
                h_flex()
                    .id("activity-settings-notifications")
                    .debug_selector(|| "activity-settings-notifications".to_owned())
                    .items_center()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .text_sm()
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(move |row| row.bg(hover))
                    .child("See all notification settings")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_menu_open = false;
                        cx.emit(ActivityEvent::OpenNotificationSettings);
                        cx.notify();
                    })),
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
        let add_open = self.add_menu_open;
        let add_popover = add_open.then(|| self.add_view_popover(cx));
        let add_btn = div()
            .relative()
            .pl_1()
            .child(
                h_flex()
                    .id("activity-add-view")
                    .debug_selector(|| "activity-add-view".to_owned())
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded_full()
                    .cursor_pointer()
                    .text_color(if add_open { fg } else { dim })
                    .when(add_open, |el| el.bg(accent))
                    .hover(|el| el.bg(accent).text_color(fg))
                    .child(Icon::new(add_view_button_icon(add_open)).size(px(14.)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.filter_popover_open = false;
                        this.notifications_from_menu_open = false;
                        this.in_picker_open = false;
                        this.in_picker_query.clear();
                        this.in_picker_needle.clear();
                        this.select_menu_open = false;
                        this.settings_menu_open = false;
                        this.add_menu_open = !this.add_menu_open;
                        if this.add_menu_open {
                            this.focus.focus(window, cx);
                        }
                        cx.notify();
                    })),
            )
            .children(add_popover.map(|panel| {
                div().absolute().top(relative(1.)).left_0().mt_1().child(
                    deferred(
                        anchored()
                            .snap_to_window_with_margin(Edges::all(px(8.)))
                            .child(panel),
                    )
                    .with_priority(1),
                )
            }));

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
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .border_b_2()
                    .border_color(if active { fg } else { border.opacity(0.0) })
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
            let leading = view_leading_element(view, &self.sections, &self.fixtures, px(14.));
            let select_view = view.clone();
            let remove_view = view.clone();
            let this_for_remove = cx.entity().downgrade();
            let tab_id = view.tab_id();
            let tab_selector = tab_id.clone();
            bar = bar.child(
                h_flex()
                    .id(tab_id)
                    .debug_selector(move || tab_selector.to_string())
                    .items_center()
                    .gap_1p5()
                    .px_3()
                    .py_2()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if active { fg } else { dim })
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .border_b_2()
                    .border_color(if active { fg } else { border.opacity(0.0) })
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

        bar.child(add_btn)
    }

    /// Slack's "+" ("Add new view") popover: shows default suggestions (Unreads, Reactions),
    /// sidebar sections with each section's own emoji (or star / folder fallback), and
    /// "+ Create a custom view" at the bottom.
    fn add_view_popover(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, dim, border, popover_bg, hover) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.popover,
            theme.accent,
        );
        let suggestions = add_view_suggestions(&self.sections, &self.added_views);
        let mut panel = v_flex()
            .id("activity-add-view-popover")
            .debug_selector(|| "activity-add-view-popover".to_owned())
            .w(px(240.))
            .py_1p5()
            .px_1p5()
            .gap_0p5()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover_bg)
            .shadow_md()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation());

        if suggestions.defaults.is_empty() && suggestions.sidebar.is_empty() {
            panel = panel.child(
                div()
                    .px_2()
                    .py_1p5()
                    .text_xs()
                    .text_color(dim)
                    .child("All suggested views added"),
            );
        } else {
            let make_row = |id: SharedString,
                            view: AddedView,
                            label: String,
                            leading: AnyElement,
                            cx: &mut Context<Self>| {
                h_flex()
                    .id(id)
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .text_sm()
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(move |row| row.bg(hover))
                    .child(
                        h_flex()
                            .flex_none()
                            .size(px(18.))
                            .items_center()
                            .justify_center()
                            .child(leading),
                    )
                    .child(div().truncate().child(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.add_view(view.clone(), cx);
                    }))
            };

            if !suggestions.defaults.is_empty() {
                panel = panel.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(dim)
                        .child("Default suggestions"),
                );
                for view in &suggestions.defaults {
                    let label = view.label(&self.sections).to_owned();
                    let leading =
                        view_leading_element(view, &self.sections, &self.fixtures, px(15.));
                    let id = SharedString::from(format!("activity-add-{}", view.tab_id()));
                    panel = panel.child(make_row(id, view.clone(), label, leading, cx));
                }
            }
            if !suggestions.sidebar.is_empty() {
                if !suggestions.defaults.is_empty() {
                    panel = panel.child(div().my_1().h(px(1.)).bg(border));
                }
                panel = panel.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(dim)
                        .child("Suggestions from your sidebar"),
                );
                for view in &suggestions.sidebar {
                    let label = view.label(&self.sections).to_owned();
                    let leading =
                        view_leading_element(view, &self.sections, &self.fixtures, px(15.));
                    let id = SharedString::from(format!("activity-add-{}", view.tab_id()));
                    panel = panel.child(make_row(id, view.clone(), label, leading, cx));
                }
            }
        }

        panel.child(div().my_1().h(px(1.)).bg(border)).child(
            h_flex()
                .id("activity-add-create-custom-view")
                .debug_selector(|| "activity-add-create-custom-view".to_owned())
                .items_center()
                .gap_2()
                .px_2()
                .py_1p5()
                .rounded_md()
                .text_sm()
                .text_color(fg)
                .cursor_pointer()
                .hover(move |row| row.bg(hover))
                .child(
                    h_flex()
                        .flex_none()
                        .size(px(18.))
                        .items_center()
                        .justify_center()
                        .child(Icon::new(IconName::Plus).size(px(15.))),
                )
                .child(div().truncate().child("Create a custom view"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_custom_view_dialog(window, cx);
                })),
        )
    }

    /// The toolbar row under the tabs: Select all + Select options chevron on the left,
    /// Unreads / Filter controls (or Mark Selected as Read / Clear Selected in bulk mode) in
    /// the middle, and Search button / inline filter field on the right.
    fn toolbar(&self, selected_count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, dim, border, accent, link) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.accent,
            theme.link,
        );
        let unreads_on = self.unreads_only;
        let filter_on = self.filters.is_active();
        let filter_count = active_filter_count(&self.active_tab, &self.filters);
        let bulk_mode = self.bulk_mode;
        let all_selected =
            !self.visible_cache.is_empty() && selected_count == self.visible_cache.len();
        let partial_selected = bulk_mode && selected_count > 0 && !all_selected;
        let select_popover = self
            .select_menu_open
            .then(|| self.select_options_popover(cx));
        let filter_popover =
            (!bulk_mode && self.filter_popover_open).then(|| self.filter_popover(cx));

        let select_controls = div()
            .relative()
            .child(
                h_flex()
                    .id("activity-select")
                    .debug_selector(|| "activity-select".to_owned())
                    .h(px(32.))
                    .items_center()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .child(
                        h_flex().h_full().items_center().px_2().child(
                            Checkbox::new("activity-select-all")
                                .debug_selector(|| "activity-select-all".to_owned())
                                .accessibility_label("Select all")
                                .tooltip("Select all")
                                .checked(all_selected)
                                .indeterminate(partial_selected)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_select_all(cx);
                                })),
                        ),
                    )
                    .child(div().w(px(1.)).h_full().bg(border))
                    .child(
                        h_flex().h_full().items_center().px_1().child(
                            Button::new("activity-select-options")
                                .debug_selector(|| "activity-select-options".to_owned())
                                .ghost()
                                .with_size(Size::XSmall)
                                .icon(IconName::ChevronDown)
                                .accessibility_label("Select options")
                                .tooltip("Select options")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.filter_popover_open = false;
                                    this.notifications_from_menu_open = false;
                                    this.in_picker_open = false;
                                    this.in_picker_query.clear();
                                    this.in_picker_needle.clear();
                                    this.add_menu_open = false;
                                    this.settings_menu_open = false;
                                    this.select_menu_open = !this.select_menu_open;
                                    if this.select_menu_open {
                                        this.focus.focus(window, cx);
                                    }
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .children(select_popover.map(|panel| {
                div().absolute().top(relative(1.)).left_0().mt_1().child(
                    deferred(
                        anchored()
                            .snap_to_window_with_margin(Edges::all(px(8.)))
                            .child(panel),
                    )
                    .with_priority(1),
                )
            }));

        let middle_controls: AnyElement = if bulk_mode {
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("activity-bulk-mark-read")
                        .debug_selector(|| "activity-bulk-mark-read".to_owned())
                        .outline()
                        .with_size(Size::Small)
                        .label("Mark Selected as Read")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mark_selected_as_read(cx);
                        })),
                )
                .child(
                    Button::new("activity-bulk-clear")
                        .debug_selector(|| "activity-bulk-clear".to_owned())
                        .outline()
                        .with_size(Size::Small)
                        .label("Clear Selected")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.clear_selected(cx);
                        })),
                )
                .into_any_element()
        } else {
            h_flex()
                .items_center()
                .gap_2()
                .child(
                    h_flex()
                        .id("activity-unreads")
                        .debug_selector(|| "activity-unreads".to_owned())
                        .items_center()
                        .h(px(32.))
                        .gap_1p5()
                        .px_2p5()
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
                                .debug_selector(|| "activity-filter-btn".to_owned())
                                .items_center()
                                .h(px(32.))
                                .gap_1()
                                .px_2p5()
                                .rounded_md()
                                .text_sm()
                                .cursor_pointer()
                                .border_1()
                                .border_color(if filter_on { fg } else { border })
                                .text_color(if filter_on { fg } else { dim })
                                .when(filter_on, |chip| chip.bg(accent.opacity(0.35)))
                                .hover(|chip| chip.text_color(fg))
                                .child(Icon::new(IconName::ListFilter).size(px(14.)))
                                .when(filter_count > 0, |chip| {
                                    chip.child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(fg)
                                            .child(format!("({filter_count})")),
                                    )
                                })
                                .child(Icon::new(IconName::ChevronDown).size(px(12.)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_menu_open = false;
                                    this.select_menu_open = false;
                                    this.settings_menu_open = false;
                                    this.notifications_from_menu_open = false;
                                    this.in_picker_open = false;
                                    this.in_picker_query.clear();
                                    this.in_picker_needle.clear();
                                    this.filter_popover_open = !this.filter_popover_open;
                                    if this.filter_popover_open {
                                        this.focus.focus(window, cx);
                                    }
                                    cx.notify();
                                })),
                        )
                        .children(filter_popover.map(|panel| {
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
                .when(
                    self.in_picker_open || self.filters.specific_target.is_some(),
                    |bar| bar.child(self.in_chip(cx)),
                )
                .when(filter_on, |bar| {
                    bar.child(
                        div()
                            .id("activity-filter-reset")
                            .debug_selector(|| "activity-filter-reset".to_owned())
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(link)
                            .cursor_pointer()
                            .hover(|el| el.underline())
                            .child("Reset")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_filters(FilterBy::default(), cx);
                            })),
                    )
                })
                .into_any_element()
        };

        let search_control: AnyElement = if self.search_open {
            self.search_field(cx)
        } else {
            h_flex()
                .id("activity-search-box")
                .debug_selector(|| "activity-search-box".to_owned())
                .size(px(32.))
                .flex_none()
                .items_center()
                .justify_center()
                .rounded_md()
                .border_1()
                .border_color(border)
                .child(
                    Button::new("activity-search-btn")
                        .debug_selector(|| "activity-search-btn".to_owned())
                        .ghost()
                        .with_size(Size::Small)
                        .icon(IconName::Search)
                        .accessibility_label("Search")
                        .tooltip("Search")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_search(window, cx);
                        })),
                )
                .into_any_element()
        };

        h_flex().items_center().gap_2().px_4().py_2().child(
            h_flex()
                .flex_none()
                .items_center()
                .gap_2()
                .child(select_controls)
                .child(middle_controls)
                .child(search_control),
        )
    }

    /// Leading icon/emoji and display label for a chosen [`SpecificTarget`].
    fn specific_target_display(&self, target: &SpecificTarget) -> (AnyElement, String) {
        match target {
            SpecificTarget::Channel { id } => {
                let conv = self.fixtures.conversation(id);
                let is_private = conv.is_some_and(|c| c.kind() == ConversationKind::PrivateChannel);
                let icon = if is_private {
                    IconName::Lock
                } else {
                    IconName::Hash
                };
                let name = conv
                    .and_then(|c| c.name.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| channel_label(&self.fixtures, id));
                (
                    Icon::new(icon).flex_none().size(px(13.)).into_any_element(),
                    name,
                )
            }
            SpecificTarget::Section { id } => {
                let label = self.sections.section_name(id, id).to_owned();
                let leading = if self.sections.is_starred_section(id) {
                    Icon::new(IconName::Star)
                        .flex_none()
                        .size(px(13.))
                        .into_any_element()
                } else if let Some(shortcode) = self.sections.section_emoji(id)
                    && emoji::resolve(shortcode, &self.fixtures).is_known()
                {
                    emoji::emoji_element(shortcode, &self.fixtures, px(13.))
                } else {
                    Icon::new(IconName::Folder)
                        .flex_none()
                        .size(px(13.))
                        .into_any_element()
                };
                (leading, label)
            }
        }
    }

    /// Toolbar "In" filter chip shown while selecting or filtering by a specific channel or
    /// sidebar section, together with its anchored search picker popover when open.
    fn in_chip(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, dim, accent) = (theme.foreground, theme.muted_foreground, theme.accent);
        let picker = self.in_picker_open.then(|| self.in_picker_popover(cx));
        let target_display = self
            .filters
            .specific_target
            .as_ref()
            .map(|target| self.specific_target_display(target));
        let has_target = target_display.is_some();

        let mut chip = h_flex()
            .id("activity-in-chip")
            .debug_selector(|| "activity-in-chip".to_owned())
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .rounded_md()
            .text_sm()
            .cursor_pointer()
            .border_1()
            .border_color(fg)
            .text_color(fg)
            .bg(accent.opacity(0.35))
            .child(div().flex_none().text_color(dim).child("In"));

        if let Some((leading, label)) = target_display {
            chip = chip.child(leading).child(
                div()
                    .id("activity-in-chip-label")
                    .debug_selector(|| "activity-in-chip-label".to_owned())
                    .max_w(px(160.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(label),
            );
        } else {
            chip = chip.child(Icon::new(IconName::ChevronDown).size(px(12.)));
        }

        chip = chip
            .child(
                h_flex()
                    .id("activity-in-chip-clear")
                    .debug_selector(|| "activity-in-chip-clear".to_owned())
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(16.))
                    .rounded_sm()
                    .text_color(dim)
                    .hover(move |el| el.bg(accent).text_color(fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, window, cx| {
                        cx.stop_propagation();
                        this.clear_specific_target(window, cx);
                    }))
                    .child(Icon::new(IconName::X).size(px(12.))),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                if has_target || !this.in_picker_open {
                    this.toggle_in_picker(window, cx);
                } else {
                    this.close_in_picker(window, cx);
                }
            }));

        div().relative().child(chip).children(picker.map(|panel| {
            div().absolute().top(relative(1.)).left_0().mt_1().child(
                deferred(
                    anchored()
                        .snap_to_window_with_margin(Edges::all(px(8.)))
                        .child(panel),
                )
                .with_priority(1),
            )
        }))
    }

    /// Render a single virtualized row inside the "In" filter picker popover.
    fn render_in_picker_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(test)]
        self.in_picker_row_builds
            .set(self.in_picker_row_builds.get() + 1);

        let Some(row) = self
            .in_picker_cache
            .as_ref()
            .and_then(|cache| cache.rows.get(ix))
        else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let (fg, dim, border, hover) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.accent,
        );
        match row {
            InPickerRow::SectionHeader => div()
                .w_full()
                .px_2()
                .py_0p5()
                .pb_1()
                .text_xs()
                .text_color(dim)
                .child("Sections")
                .into_any_element(),
            InPickerRow::Divider => div()
                .w_full()
                .py_1()
                .child(div().h(px(1.)).bg(border))
                .into_any_element(),
            InPickerRow::ChannelHeader => div()
                .w_full()
                .px_2()
                .py_0p5()
                .pb_1()
                .text_xs()
                .text_color(dim)
                .child("Channels")
                .into_any_element(),
            InPickerRow::Section {
                id,
                label,
                is_starred,
            } => {
                let selected = matches!(
                    &self.filters.specific_target,
                    Some(SpecificTarget::Section { id: cur }) if cur == id
                );
                let leading: AnyElement = if *is_starred {
                    Icon::new(IconName::Star)
                        .flex_none()
                        .size(px(14.))
                        .text_color(dim)
                        .into_any_element()
                } else if let Some(shortcode) = self.sections.section_emoji(id)
                    && emoji::resolve(shortcode, &self.fixtures).is_known()
                {
                    emoji::emoji_element(shortcode, &self.fixtures, px(14.))
                } else {
                    Icon::new(IconName::Folder)
                        .flex_none()
                        .size(px(14.))
                        .text_color(dim)
                        .into_any_element()
                };
                let row_id = SharedString::from(format!("activity-in-option-section-{id}"));
                let selector = row_id.clone();
                let pick_id = id.clone();
                let label = label.clone();
                div()
                    .w_full()
                    .pb_0p5()
                    .child(
                        h_flex()
                            .id(row_id)
                            .debug_selector(move || selector.to_string())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .text_sm()
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(move |row| row.bg(hover))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(leading)
                                    .child(div().flex_1().min_w_0().truncate().child(label)),
                            )
                            .when(selected, |row| {
                                row.child(
                                    Icon::new(IconName::Check)
                                        .flex_none()
                                        .size(px(13.))
                                        .text_color(fg),
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_specific_target(
                                    SpecificTarget::Section {
                                        id: pick_id.clone(),
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .into_any_element()
            }
            InPickerRow::Channel {
                id,
                label,
                is_private,
            } => {
                let selected = matches!(
                    &self.filters.specific_target,
                    Some(SpecificTarget::Channel { id: cur }) if cur == id
                );
                let icon = if *is_private {
                    IconName::Lock
                } else {
                    IconName::Hash
                };
                let row_id =
                    SharedString::from(format!("activity-in-option-channel-{}", id.as_str()));
                let selector = row_id.clone();
                let pick_id = id.clone();
                let label = label.clone();
                div()
                    .w_full()
                    .pb_0p5()
                    .child(
                        h_flex()
                            .id(row_id)
                            .debug_selector(move || selector.to_string())
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .text_sm()
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(move |row| row.bg(hover))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(icon).flex_none().size(px(14.)).text_color(dim),
                                    )
                                    .child(div().flex_1().min_w_0().truncate().child(label)),
                            )
                            .when(selected, |row| {
                                row.child(
                                    Icon::new(IconName::Check)
                                        .flex_none()
                                        .size(px(13.))
                                        .text_color(fg),
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_specific_target(
                                    SpecificTarget::Channel {
                                        id: pick_id.clone(),
                                    },
                                    window,
                                    cx,
                                );
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    /// Popover under the "In" chip: search input (`Ex. #project-unicorn`) + virtualized matching
    /// sidebar sections and channels.
    fn in_picker_popover(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (dim, border, popover_bg, input_border) = (
            theme.muted_foreground,
            theme.border,
            theme.popover,
            theme.input,
        );
        let m = crate::preferences::control_metrics(cx);

        let search_box = self.in_picker_input.as_ref().map(|input| {
            h_flex()
                .id("activity-in-picker-search")
                .debug_selector(|| "activity-in-picker-search".to_owned())
                .items_center()
                .gap_1()
                .pl_2()
                .pr_1p5()
                .h(m.height)
                .rounded_md()
                .border_1()
                .border_color(input_border)
                .child(
                    Icon::new(IconName::Search)
                        .flex_none()
                        .size(px(14.))
                        .text_color(dim),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(input)
                            .with_size(m.input_size)
                            .appearance(false)
                            .bordered(false),
                    ),
                )
        });

        let (rows_empty, list_height) = self.in_picker_cache.as_ref().map_or((true, 0.), |cache| {
            (cache.rows.is_empty(), cache.list_height)
        });

        let list_el: AnyElement = if rows_empty {
            v_flex()
                .id("activity-in-picker-list")
                .max_h(px(IN_PICKER_MAX_HEIGHT))
                .child(
                    div()
                        .px_2()
                        .py_2()
                        .text_xs()
                        .text_color(dim)
                        .child("No matching channels or sections"),
                )
                .into_any_element()
        } else {
            v_flex()
                .id("activity-in-picker-list")
                .w_full()
                .h(px(list_height))
                .max_h(px(IN_PICKER_MAX_HEIGHT))
                .child(
                    list(
                        self.in_picker_list.clone(),
                        cx.processor(|this, ix, _window, cx| this.render_in_picker_row(ix, cx)),
                    )
                    .size_full(),
                )
                .into_any_element()
        };

        v_flex()
            .id("activity-in-picker-popover")
            .debug_selector(|| "activity-in-picker-popover".to_owned())
            .w(px(280.))
            .p_2()
            .gap_1p5()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover_bg)
            .shadow_md()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .children(search_box)
            .child(list_el)
    }

    /// Inline toolbar search filter field: reuses `ui::forms::single_line_search_box` (leading
    /// magnifier + borderless `"Type to filter"` input) with a trailing clear `X` button.
    fn search_field(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(input) = self.search_input.as_ref() else {
            return div().into_any_element();
        };
        crate::ui::forms::single_line_search_box(input, cx)
            .id("activity-search-field")
            .debug_selector(|| "activity-search-field".to_owned())
            .w(px(220.))
            .min_w_0()
            .flex_shrink(1.)
            .child(
                Button::new("activity-search-clear")
                    .debug_selector(|| "activity-search-clear".to_owned())
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(IconName::X)
                    .accessibility_label("Clear")
                    .tooltip("Clear")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.clear_search(window, cx);
                    })),
            )
            .into_any_element()
    }

    /// Slack's "Select options" chevron popover menu.
    fn select_options_popover(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, border, popover_bg, hover) =
            (theme.foreground, theme.border, theme.popover, theme.accent);
        let options: [(&'static str, &'static str, BulkSelectAction); 4] = [
            (
                "activity-select-all-option",
                "Select all",
                BulkSelectAction::All,
            ),
            (
                "activity-select-reads-option",
                "Select reads",
                BulkSelectAction::Reads,
            ),
            (
                "activity-select-unreads-option",
                "Select unreads",
                BulkSelectAction::Unreads,
            ),
            (
                "activity-select-custom-option",
                "Custom select",
                BulkSelectAction::Custom,
            ),
        ];
        let mut panel = v_flex()
            .id("activity-select-options-popover")
            .debug_selector(|| "activity-select-options-popover".to_owned())
            .w(px(176.))
            .py_1p5()
            .px_1p5()
            .gap_0p5()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover_bg)
            .shadow_md()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation());

        for (id, label, action) in options {
            panel = panel.child(
                h_flex()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .items_center()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .text_sm()
                    .text_color(fg)
                    .cursor_pointer()
                    .hover(move |row| row.bg(hover))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.apply_bulk_select(action, cx);
                    })),
            );
        }
        panel
    }

    /// Selection banner shown between the toolbar and the list while in bulk-select mode.
    fn bulk_banner(&self, count: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (fg, border, bg, link) = (
            theme.foreground,
            theme.border,
            theme.accent.opacity(0.2),
            theme.link,
        );
        let tab_label = self.active_tab.label(&self.sections);
        let select_all_in_view = self.select_all_in_view;
        let (summary, select_all_label) = bulk_selection_banner_parts(count, tab_label);
        let noun = if count == 1 { "item" } else { "items" };
        let all_in_view_summary = format!("All {count} {noun} in {tab_label} selected.");
        h_flex()
            .id("activity-bulk-banner")
            .debug_selector(|| "activity-bulk-banner".to_owned())
            .items_center()
            .justify_center()
            .gap_1p5()
            .px_4()
            .py_1p5()
            .bg(bg)
            .border_t_1()
            .border_b_1()
            .border_color(border)
            .text_xs()
            .text_color(fg)
            .when(select_all_in_view, |bar| bar.child(all_in_view_summary))
            .when(!select_all_in_view, |bar| {
                bar.child(summary).child(
                    div()
                        .id("activity-bulk-select-everything")
                        .debug_selector(|| "activity-bulk-select-everything".to_owned())
                        .text_color(link)
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .hover(|el| el.underline())
                        .child(select_all_label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.select_everything_in_view(cx);
                        })),
                )
            })
    }

    /// Slack's "Filter by" popover: "Notifications from" dropdown, kind checkboxes with leading
    /// icons (including expandable Mentions sub-filters), and an "Additional Filters" section with
    /// VIP, Cleared items, and Specific channel or section.
    fn filter_popover(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, dim, border, popover_bg, hover) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.popover,
            theme.accent,
        );
        let filters = self.filters.clone();
        let notif_open = self.notifications_from_menu_open;
        let mentions_open = self.mentions_subfilters_open;
        let self_mention_label = self.self_mention_label.clone();
        type Flag = fn(&mut FilterBy) -> &mut bool;

        let toggle_flag =
            |feed: &WeakEntity<Self>, field: Flag, explicit: Option<bool>, cx: &mut App| {
                if let Some(feed) = feed.upgrade() {
                    feed.update(cx, |this, cx| {
                        let mut next_filters = this.filters.clone();
                        let slot = field(&mut next_filters);
                        *slot = explicit.unwrap_or(!*slot);
                        this.set_filters(next_filters, cx);
                    });
                }
            };

        let checkbox_row = |id: &'static str,
                            label: SharedString,
                            icon: Option<IconName>,
                            sub: bool,
                            checked: bool,
                            field: Flag,
                            cx: &mut Context<Self>| {
            let this_cb = cx.entity().downgrade();
            let this_row = cx.entity().downgrade();
            let row_id = SharedString::from(format!("{id}-row"));
            let row_selector = row_id.clone();
            h_flex()
                .id(row_id)
                .debug_selector(move || row_selector.to_string())
                .items_center()
                .gap_2()
                .when(sub, |row| row.pl_7().pr_1p5().py_0p5())
                .when(!sub, |row| row.px_1p5().py_1())
                .rounded_md()
                .cursor_pointer()
                .hover(move |row| row.bg(hover))
                .child(
                    Checkbox::new(id)
                        .debug_selector(move || id.to_owned())
                        .accessibility_label(label.clone())
                        .checked(checked)
                        .on_click(move |next, _, cx| {
                            cx.stop_propagation();
                            toggle_flag(&this_cb, field, Some(*next), cx);
                        }),
                )
                .children(
                    icon.map(|icon| Icon::new(icon).flex_none().size(px(14.)).text_color(dim)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(sub, |el| el.truncate())
                        .text_sm()
                        .text_color(fg)
                        .child(label),
                )
                .on_click(move |_, _, cx| {
                    toggle_flag(&this_row, field, None, cx);
                })
        };

        let notif_menu = notif_open.then(|| {
            let mut menu = v_flex()
                .id("activity-filter-notifications-from-menu")
                .debug_selector(|| "activity-filter-notifications-from-menu".to_owned())
                .w(px(252.))
                .p_1()
                .gap_0p5()
                .rounded_md()
                .border_1()
                .border_color(border)
                .bg(popover_bg)
                .shadow_md()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll(|_, _, cx| cx.stop_propagation());
            for opt in NotificationsFrom::ALL {
                let selected = filters.notifications_from == opt;
                let id = opt.option_id();
                menu = menu.child(
                    h_flex()
                        .id(id)
                        .debug_selector(move || id.to_owned())
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .text_sm()
                        .text_color(fg)
                        .cursor_pointer()
                        .hover(move |row| row.bg(hover))
                        .child(div().flex_1().min_w_0().truncate().child(opt.label()))
                        .when(selected, |row| {
                            row.child(
                                Icon::new(IconName::Check)
                                    .flex_none()
                                    .size(px(13.))
                                    .text_color(fg),
                            )
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut next = this.filters.clone();
                            next.notifications_from = opt;
                            this.set_filters(next, cx);
                        })),
                );
            }
            menu
        });

        let notifications_from_section = v_flex()
            .px_1p5()
            .pb_1p5()
            .gap_1()
            .child(div().text_xs().text_color(dim).child("Notifications from"))
            .child(
                div()
                    .relative()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new("activity-filter-notifications-from")
                            .debug_selector(|| "activity-filter-notifications-from".to_owned())
                            .outline()
                            .with_size(Size::Small)
                            .w_full()
                            .justify_between()
                            .label(filters.notifications_from.label())
                            .dropdown_caret(true)
                            .accessibility_label(format!(
                                "Notifications from: {}",
                                filters.notifications_from.label()
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notifications_from_menu_open =
                                    !this.notifications_from_menu_open;
                                cx.notify();
                            })),
                    )
                    .children(notif_menu.map(|menu| {
                        div().absolute().top(relative(1.)).left_0().mt_1().child(
                            deferred(
                                anchored()
                                    .snap_to_window_with_margin(Edges::all(px(8.)))
                                    .child(menu),
                            )
                            .with_priority(2),
                        )
                    })),
            );

        let toggle_mentions = |feed: &WeakEntity<Self>, cx: &mut App| {
            if let Some(feed) = feed.upgrade() {
                feed.update(cx, |this, cx| {
                    let mut next = this.filters.clone();
                    let enable = !next.all_mentions();
                    next.set_mentions(enable);
                    this.set_filters(next, cx);
                });
            }
        };
        let this_mentions_cb = cx.entity().downgrade();
        let this_mentions_row = cx.entity().downgrade();
        let mentions_row = h_flex()
            .items_center()
            .justify_between()
            .gap_1()
            .px_1p5()
            .py_1()
            .rounded_md()
            .hover(move |row| row.bg(hover))
            .child(
                h_flex()
                    .id("activity-filter-mentions-row")
                    .debug_selector(|| "activity-filter-mentions-row".to_owned())
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .child(
                        Checkbox::new("activity-filter-mentions")
                            .debug_selector(|| "activity-filter-mentions".to_owned())
                            .accessibility_label("Mentions")
                            .checked(filters.all_mentions())
                            .indeterminate(filters.partial_mentions())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                toggle_mentions(&this_mentions_cb, cx);
                            }),
                    )
                    .child(
                        Icon::new(IconName::AtSign)
                            .flex_none()
                            .size(px(14.))
                            .text_color(dim),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(fg)
                            .child("Mentions"),
                    )
                    .on_click(move |_, _, cx| {
                        toggle_mentions(&this_mentions_row, cx);
                    }),
            )
            .child(
                Button::new("activity-filter-mentions-toggle")
                    .debug_selector(|| "activity-filter-mentions-toggle".to_owned())
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(if mentions_open {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .accessibility_label("Toggle mention sub-filters")
                    .tooltip("Toggle mention sub-filters")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.mentions_subfilters_open = !this.mentions_subfilters_open;
                        cx.notify();
                    })),
            );

        let after_mentions_rows: [(&'static str, &'static str, IconName, bool, Flag); 6] = [
            (
                "activity-filter-threads",
                "Threads",
                IconName::MessageSquareText,
                filters.threads,
                |f| &mut f.threads,
            ),
            (
                "activity-filter-channels",
                "Channels set to \"all new posts\"",
                IconName::Hash,
                filters.channels,
                |f| &mut f.channels,
            ),
            (
                "activity-filter-reactions",
                "Reactions",
                IconName::FaceSlightlySmiling,
                filters.reactions,
                |f| &mut f.reactions,
            ),
            (
                "activity-filter-invitations",
                "Invitations",
                IconName::UserPlus,
                filters.invitations,
                |f| &mut f.invitations,
            ),
            (
                "activity-filter-apps",
                "Apps",
                IconName::LayoutGrid,
                filters.apps,
                |f| &mut f.apps,
            ),
            (
                "activity-filter-reminders",
                "Reminders",
                IconName::AlarmClock,
                filters.reminders,
                |f| &mut f.reminders,
            ),
        ];

        let mut panel = v_flex()
            .id("activity-filter-popover")
            .debug_selector(|| "activity-filter-popover".to_owned())
            .w(px(280.))
            .p_2()
            .gap_0p5()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover_bg)
            .shadow_md()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if this.notifications_from_menu_open {
                        this.notifications_from_menu_open = false;
                        cx.notify();
                    }
                }),
            )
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
                    .child(
                        Button::new("activity-filter-close")
                            .debug_selector(|| "activity-filter-close".to_owned())
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::X)
                            .accessibility_label("Close")
                            .tooltip("Close")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close_all_popovers(cx);
                            })),
                    ),
            )
            .child(notifications_from_section)
            .child(checkbox_row(
                "activity-filter-dms",
                SharedString::from("DMs"),
                Some(IconName::MessageCircle),
                false,
                filters.dms,
                |f| &mut f.dms,
                cx,
            ))
            .child(mentions_row);

        if mentions_open {
            let sub_rows: [(&'static str, SharedString, bool, Flag); 4] = [
                (
                    "activity-filter-mention-at-user",
                    self_mention_label,
                    filters.at_user,
                    |f| &mut f.at_user,
                ),
                (
                    "activity-filter-mention-at-channel",
                    SharedString::from("@channel"),
                    filters.at_channel,
                    |f| &mut f.at_channel,
                ),
                (
                    "activity-filter-mention-at-user-group",
                    SharedString::from("@user-group"),
                    filters.at_user_group,
                    |f| &mut f.at_user_group,
                ),
                (
                    "activity-filter-mention-keyword",
                    SharedString::from("keyword"),
                    filters.keyword,
                    |f| &mut f.keyword,
                ),
            ];
            for (id, label, checked, field) in sub_rows {
                panel = panel.child(checkbox_row(id, label, None, true, checked, field, cx));
            }
        }

        for (id, label, icon, checked, field) in after_mentions_rows {
            panel = panel.child(checkbox_row(
                id,
                SharedString::from(label),
                Some(icon),
                false,
                checked,
                field,
                cx,
            ));
        }

        let can_create = can_create_custom_view(&self.active_tab, &filters);
        let this_specific_cb = cx.entity().downgrade();
        let this_specific_row = cx.entity().downgrade();
        let specific_checked = filters.specific_target.is_some();
        let specific_row = h_flex()
            .id("activity-filter-specific-row")
            .debug_selector(|| "activity-filter-specific-row".to_owned())
            .items_center()
            .gap_2()
            .px_1p5()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(move |row| row.bg(hover))
            .child(
                Checkbox::new("activity-filter-specific")
                    .debug_selector(|| "activity-filter-specific".to_owned())
                    .accessibility_label("Specific channel or section")
                    .checked(specific_checked)
                    .on_click(move |next, window, cx| {
                        cx.stop_propagation();
                        if let Some(feed) = this_specific_cb.upgrade() {
                            feed.update(cx, |this, cx| {
                                if *next {
                                    this.open_in_picker(window, cx);
                                } else {
                                    this.clear_specific_target(window, cx);
                                }
                            });
                        }
                    }),
            )
            .child(
                Icon::new(IconName::Hash)
                    .flex_none()
                    .size(px(14.))
                    .text_color(dim),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(fg)
                    .child("Specific channel or section"),
            )
            .on_click(move |_, window, cx| {
                if let Some(feed) = this_specific_row.upgrade() {
                    feed.update(cx, |this, cx| {
                        this.open_in_picker(window, cx);
                    });
                }
            });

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
                SharedString::from("VIP"),
                Some(IconName::Star),
                false,
                filters.vip,
                |f| &mut f.vip,
                cx,
            ))
            .child(checkbox_row(
                "activity-filter-cleared",
                SharedString::from("Cleared items"),
                Some(IconName::Archive),
                false,
                filters.cleared,
                |f| &mut f.cleared,
                cx,
            ))
            .child(specific_row)
            .child(div().my_1().h(px(1.)).bg(border))
            .child(
                div().px_1p5().pt_0p5().child(
                    Button::new("activity-filter-create-custom-view")
                        .debug_selector(|| "activity-filter-create-custom-view".to_owned())
                        .outline()
                        .with_size(Size::Small)
                        .w_full()
                        .label("Create Custom View")
                        .disabled(!can_create)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if can_create_custom_view(&this.active_tab, &this.filters) {
                                this.open_custom_view_dialog(window, cx);
                            }
                        })),
                ),
            )
    }

    /// Slack's "Save this view" modal overlay rendered above the Activity page.
    fn custom_view_dialog(
        &self,
        input: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (fg, dim, border, popover_bg, overlay_bg, input_border) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.popover,
            theme.overlay,
            theme.input,
        );
        let m = crate::preferences::control_metrics(cx);
        let counter = format!(
            "{}/{CUSTOM_VIEW_NAME_MAX_CHARS}",
            self.custom_view_name.chars().count()
        );
        let can_save = !self.custom_view_name.trim().is_empty();
        let input_el = div().flex_1().min_w_0().child(
            Input::new(input)
                .with_size(m.input_size)
                .appearance(false)
                .bordered(false),
        );

        div()
            .id("activity-custom-view-dialog-backdrop")
            .debug_selector(|| "activity-custom-view-dialog-backdrop".to_owned())
            .absolute()
            .inset_0()
            .bg(overlay_bg)
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.close_custom_view_dialog(window, cx);
                }),
            )
            .child(
                v_flex()
                    .id("activity-custom-view-dialog")
                    .debug_selector(|| "activity-custom-view-dialog".to_owned())
                    .w(px(460.))
                    .max_w_full()
                    .p_5()
                    .gap_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .bg(popover_bg)
                    .shadow_lg()
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .items_start()
                            .justify_between()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .id("activity-custom-view-dialog-title")
                                            .debug_selector(|| {
                                                "activity-custom-view-dialog-title".to_owned()
                                            })
                                            .text_base()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(fg)
                                            .child(CUSTOM_VIEW_DIALOG_TITLE),
                                    )
                                    .child(
                                        div()
                                            .id("activity-custom-view-dialog-subtitle")
                                            .debug_selector(|| {
                                                "activity-custom-view-dialog-subtitle".to_owned()
                                            })
                                            .text_sm()
                                            .text_color(dim)
                                            .child(CUSTOM_VIEW_DIALOG_SUBTITLE),
                                    ),
                            )
                            .child(
                                Button::new("activity-custom-view-close")
                                    .debug_selector(|| "activity-custom-view-close".to_owned())
                                    .ghost()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::X)
                                    .accessibility_label("Close")
                                    .tooltip("Close")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_custom_view_dialog(window, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .id("activity-custom-view-name-field")
                            .debug_selector(|| "activity-custom-view-name-field".to_owned())
                            .items_center()
                            .gap_1p5()
                            .pl_2p5()
                            .pr_2p5()
                            .h(m.height)
                            .rounded_md()
                            .border_1()
                            .border_color(input_border)
                            .child(
                                div()
                                    .id("activity-custom-view-smiley")
                                    .debug_selector(|| "activity-custom-view-smiley".to_owned())
                                    .flex_none()
                                    .child(
                                        Icon::new(IconName::FaceSlightlySmiling)
                                            .size(px(15.))
                                            .text_color(dim),
                                    ),
                            )
                            .child(input_el)
                            .child(
                                div()
                                    .id("activity-custom-view-counter")
                                    .debug_selector(|| "activity-custom-view-counter".to_owned())
                                    .flex_none()
                                    .text_xs()
                                    .text_color(dim)
                                    .child(counter),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .child(
                                crate::preferences::form_button(
                                    Button::new("activity-custom-view-cancel")
                                        .debug_selector(|| "activity-custom-view-cancel".to_owned())
                                        .outline()
                                        .label("Cancel"),
                                    cx,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.close_custom_view_dialog(window, cx);
                                    },
                                )),
                            )
                            .child(
                                crate::preferences::form_button(
                                    Button::new("activity-custom-view-save")
                                        .debug_selector(|| "activity-custom-view-save".to_owned())
                                        .primary()
                                        .label("Save")
                                        .disabled(!can_save),
                                    cx,
                                )
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.save_custom_view(window, cx);
                                    },
                                )),
                            ),
                    ),
            )
    }
}

impl Render for ActivityFeed {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let visible_len = self.visible_cache.len();
        let total_len = self.items.len();
        let _perf = crate::perf::RenderTimer::start("ActivityFeed", move || {
            format!("visible={visible_len} total={total_len}")
        });
        // show_activity always flushes first; the render branch is a fallback.
        if self.fixtures_dirty {
            self.apply_fixtures_refresh(cx);
        }
        if self.in_picker_open {
            self.sync_in_picker_list();
        } else if self.in_picker_cache.is_some() {
            self.reset_in_picker_list();
        }
        // Mirror `MessageList::request_older_near_top`: every scroll triggers render, so an O(1)
        // check loads the next page once as the list nears its end, or auto-fills a sparse
        // non-overflowing filtered tab (up to `MAX_AUTO_FILL_PAGES` per tab session).
        if self.next_cursor.is_some() && matches!(self.more_load, MoreLoad::Idle) {
            if self.is_near_end() {
                self.request_next_page(cx);
            } else {
                self.maybe_auto_fill(cx);
            }
        }
        let theme = cx.theme();
        let (fg, dim, border, link) = (
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.link,
        );
        let clock_24h = crate::preferences::display_prefs(cx).clock_24h;
        let selected = self
            .selected
            .and_then(|pos| self.visible_cache.get(pos).copied());
        let empty = self.visible_cache.is_empty();
        let weak = cx.weak_entity();
        let already_overflows = self
            .auto_fill_overflow_height
            .is_some_and(|h| self.list.viewport_bounds().size.height <= h);
        let can_auto_fill = !already_overflows
            && !self.items.is_empty()
            && self.next_cursor.is_some()
            && matches!(self.load, Load::Idle)
            && matches!(self.more_load, MoreLoad::Idle)
            && self.auto_fill_pages < MAX_AUTO_FILL_PAGES;
        let weak_prepaint = weak.clone();
        let selected_count = self.selected_visible_count();

        let load_error_banner = match &self.load {
            Load::Failed(text) => Some(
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
            _ => None,
        };

        let page_content: AnyElement = if empty {
            let empty_more_footer = self.more_load_footer(dim, border, weak.clone());
            v_flex()
                .size_full()
                .py_2()
                .when(matches!(self.load, Load::Loading), |col| {
                    col.child(
                        v_flex()
                            .items_center()
                            .gap_2()
                            .p_6()
                            .text_color(dim)
                            .child("Loading…"),
                    )
                })
                .when(
                    matches!(self.load, Load::Idle) && matches!(self.more_load, MoreLoad::Idle),
                    |col| {
                        let has_active_filters = self.filters.is_active()
                            || self.unreads_only
                            || !self.search_needle.is_empty()
                            || self.active_tab != ActivityTab::Fixed(FixedTab::All);
                        col.child(
                            v_flex()
                                .id("activity-empty-state")
                                .debug_selector(|| "activity-empty-state".to_owned())
                                .items_center()
                                .gap_2()
                                .p_6()
                                .child(
                                    Icon::new(IconName::CircleCheck)
                                        .text_color(dim)
                                        .size(px(28.)),
                                )
                                .child(
                                    div()
                                        .id("activity-empty-title")
                                        .debug_selector(|| "activity-empty-title".to_owned())
                                        .text_base()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(fg)
                                        .child("All caught up"),
                                )
                                .child(
                                    div()
                                        .id("activity-empty-subtitle")
                                        .debug_selector(|| "activity-empty-subtitle".to_owned())
                                        .text_sm()
                                        .text_color(dim)
                                        .child("Looks like things are quiet for now. When there's new activity, it'll be here."),
                                )
                                .when(has_active_filters, |empty| {
                                    empty.child(
                                        div()
                                            .id("activity-empty-show-all")
                                            .debug_selector(|| {
                                                "activity-empty-show-all".to_owned()
                                            })
                                            .mt_1()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(link)
                                            .cursor_pointer()
                                            .hover(|el| el.underline())
                                            .child("Show all activity")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.show_all_activity(window, cx);
                                            })),
                                    )
                                }),
                        )
                    },
                )
                .children(empty_more_footer)
                .into_any_element()
        } else {
            let weak_row = weak.clone();
            // Virtualized list: GPUI lays out only visible rows + `LIST_OVERDRAW`, keeping
            // rendering O(visible) even with up to `MAX_ITEMS` rows loaded.
            list(self.list.clone(), move |ix, _window, cx| {
                let Some(entity) = weak_row.upgrade() else {
                    return div().into_any_element();
                };
                entity
                    .read(cx)
                    .render_list_entry(ix, selected, clock_24h, weak_row.clone(), cx)
            })
            .size_full()
            .py_2()
            .into_any_element()
        };

        let page = v_flex()
            .id("activity-page")
            .flex_1()
            .min_h_0()
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                // On a short/empty filtered view, or when already parked at the bottom after a
                // page that added no new scroll room, an explicit downward wheel gesture still
                // requests the next page once.
                if event.delta.pixel_delta(window.line_height()).y < px(0.)
                    && !this.items.is_empty()
                    && this.is_at_or_near_bottom_for_wheel()
                    && this.request_next_page(cx)
                {
                    cx.notify();
                }
            }))
            .children(load_error_banner)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .when(can_auto_fill, |el| {
                        el.on_children_prepainted(move |_, _, cx| {
                            let _ = weak_prepaint.update(cx, |this: &mut Self, cx| {
                                if this.maybe_auto_fill(cx) {
                                    cx.notify();
                                }
                            });
                        })
                    })
                    .child(page_content),
            );

        v_flex()
            .track_focus(&self.focus)
            // The main window's bootstrap interceptor handles Escape first; this path covers
            // the popout window (and standalone views).
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.handle_escape(window, cx) {
                    cx.stop_propagation();
                }
            }))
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
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(self.density_toggle(cx))
                            .child(self.settings_button(cx)),
                    ),
            )
            .child(self.tabs(cx))
            .child(self.toolbar(selected_count, cx))
            .when(self.bulk_mode, |root| {
                root.child(self.bulk_banner(selected_count, cx))
            })
            .child(page)
            .when(
                self.filter_popover_open
                    || self.in_picker_open
                    || self.add_menu_open
                    || self.select_menu_open
                    || self.settings_menu_open,
                |root| {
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
                                    this.close_all_popovers(cx);
                                }),
                            ),
                    )
                },
            )
            .when_some(
                self.custom_view_dialog_open
                    .then(|| self.custom_view_name_input.clone())
                    .flatten(),
                |root, input| {
                    root.child(deferred(self.custom_view_dialog(&input, cx)).with_priority(3))
                },
            )
    }
}

/// Icon shown on the "+" ("Add new view") tab button: turns into `"×"` while the menu is open,
/// matching Slack's `addTabIconOpen` state.
fn add_view_button_icon(open: bool) -> IconName {
    if open { IconName::X } else { IconName::Plus }
}

/// Which leading visual a view tab or "+" menu suggestion renders: a custom sidebar section's own
/// emoji shortcode when set and resolvable, otherwise the view's fallback icon.
#[derive(Debug, PartialEq, Eq)]
enum ViewLeading<'a> {
    Emoji(&'a str),
    Icon(IconName),
}

fn view_leading<'a>(
    view: &AddedView,
    sections: &'a SectionIndex,
    fixtures: &Fixtures,
) -> ViewLeading<'a> {
    if let AddedView::Section { id, .. } = view
        && let Some(shortcode) = sections.section_emoji(id)
        && emoji::resolve(shortcode, fixtures).is_known()
    {
        return ViewLeading::Emoji(shortcode);
    }
    ViewLeading::Icon(view.icon())
}

fn view_leading_element(
    view: &AddedView,
    sections: &SectionIndex,
    fixtures: &Fixtures,
    size: gpui_kit::gpui::Pixels,
) -> AnyElement {
    match view_leading(view, sections, fixtures) {
        ViewLeading::Emoji(shortcode) => emoji::emoji_element(shortcode, fixtures, size),
        ViewLeading::Icon(icon) => Icon::new(icon).size(size).into_any_element(),
    }
}

/// Slack's `.c-app_badge` pill for AI agents (`"AGENT"`, matching `eJoS` `BaseAppBadge` and
/// `messages/rows.rs` `app_badge`).
fn agent_badge(cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .h(px(14.))
        .px(px(3.))
        .rounded(px(2.))
        .bg(theme.secondary)
        .text_color(theme.muted_foreground)
        .text_size(px(10.))
        .line_height(px(12.))
        .font_weight(FontWeight::BOLD)
        .child("AGENT")
}

/// Full-width local-day header row inserted between Activity days (Slack's `date-divider` in
/// `ActivityList`).
fn day_header_row(ix: usize, label: SharedString, fg: Hsla, border: Hsla) -> impl IntoElement {
    h_flex()
        .id(("activity-day-header", ix))
        .w_full()
        .px_4()
        .pt_3()
        .pb_2()
        .border_b_1()
        .border_color(border)
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .text_color(fg)
        .child(label)
}

/// Structured parts of a row's context line under the snippet (Slack's `82lr` + `A5YX`):
/// optional leading icon (`@` for mentions, thread icon for threads), muted prefix, heavier
/// semibold destination/channel name, and optional muted suffix (`"thread"`).
#[derive(Debug, PartialEq, Eq)]
struct ContextLineParts<'a> {
    icon: Option<IconName>,
    prefix: &'a str,
    target: &'a str,
    suffix: &'a str,
}

fn context_line_parts(context: &RowContext) -> ContextLineParts<'_> {
    match context {
        RowContext::Mention { label, thread } => ContextLineParts {
            icon: Some(IconName::AtSign),
            prefix: "Mention in",
            target: label.as_str(),
            suffix: if *thread { "thread" } else { "" },
        },
        RowContext::Thread { label } => ContextLineParts {
            icon: Some(IconName::MessageSquareText),
            prefix: "Thread in",
            target: label.as_str(),
            suffix: "",
        },
        RowContext::Dm => ContextLineParts {
            icon: None,
            prefix: "Direct message",
            target: "",
            suffix: "",
        },
        RowContext::App => ContextLineParts {
            icon: None,
            prefix: "App",
            target: "",
            suffix: "",
        },
        RowContext::Channel { label } => ContextLineParts {
            icon: None,
            prefix: "",
            target: label.as_str(),
            suffix: "",
        },
        RowContext::Invitation { label } => ContextLineParts {
            icon: Some(IconName::UserPlus),
            prefix: if label.is_empty() {
                "Invitation"
            } else {
                "Invitation to"
            },
            target: label.as_str(),
            suffix: "",
        },
        RowContext::Reminder { label } => ContextLineParts {
            icon: Some(IconName::AlarmClock),
            prefix: if label.is_empty() {
                "Reminder"
            } else {
                "Reminder in"
            },
            target: label.as_str(),
            suffix: "",
        },
    }
}

/// The context line under a row's body, matching Slack's icon and heavier destination channel name.
fn context_line(item: &Item, dim: Hsla, fg: Hsla) -> impl IntoElement {
    let parts = context_line_parts(&item.context);
    let target_color = fg.opacity(0.75);
    h_flex()
        .items_center()
        .gap_1()
        .text_xs()
        .text_color(dim)
        .children(parts.icon.map(|icon| Icon::new(icon).size(px(13.))))
        .when(!parts.prefix.is_empty(), |row| {
            row.child(parts.prefix.to_owned())
        })
        .when(!parts.target.is_empty(), |row| {
            row.child(
                div()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(target_color)
                    .child(parts.target.to_owned()),
            )
        })
        .when(!parts.suffix.is_empty(), |row| {
            row.child(parts.suffix.to_owned())
        })
}

/// Render `RichTextElement`s into mrkdwn-compatible text while preserving `\n` breaks from
/// `rich_text` blocks (Slack's fallback `message.text` occasionally collapses newlines between
/// styled runs or list items).
fn push_rich_text_elements(elements: &[RichTextElement], out: &mut String) {
    for el in elements {
        match el {
            RichTextElement::Text(t) => out.push_str(&t.text),
            RichTextElement::Link(link) => match link.text.as_deref().filter(|s| !s.is_empty()) {
                Some(label) => {
                    let _ = write!(out, "<{}|{label}>", link.url);
                }
                None => {
                    let _ = write!(out, "<{}>", link.url);
                }
            },
            RichTextElement::User(u) => {
                let _ = write!(out, "<@{}>", u.user_id.as_str());
            }
            RichTextElement::Channel(c) => {
                let _ = write!(out, "<#{}>", c.channel_id.as_str());
            }
            RichTextElement::Usergroup(g) => {
                let _ = write!(out, "<!subteam^{}>", g.usergroup_id.as_str());
            }
            RichTextElement::Team(t) => {
                let _ = write!(out, "<!team^{}>", t.team_id.as_str());
            }
            RichTextElement::Broadcast(b) => {
                let tag = match b.range {
                    BroadcastRange::Here => "<!here>",
                    BroadcastRange::Channel => "<!channel>",
                    BroadcastRange::Everyone => "<!everyone>",
                    BroadcastRange::Other(ref other) => {
                        let _ = write!(out, "<!{other}>");
                        continue;
                    }
                };
                out.push_str(tag);
            }
            RichTextElement::Emoji(e) => {
                if !e.name.is_empty() {
                    let _ = write!(out, ":{}:", e.name);
                    if let Some(tone) = e.skin_tone.filter(|t| (2..=6).contains(t)) {
                        let _ = write!(out, ":skin-tone-{tone}:");
                    }
                }
            }
            RichTextElement::Date(d) => {
                if let Some(fb) = d.fallback.as_deref().filter(|s| !s.is_empty()) {
                    out.push_str(fb);
                } else {
                    out.push_str(&d.format);
                }
            }
            RichTextElement::Color(c) => out.push_str(&c.value),
            RichTextElement::AttachmentMention(a) => {
                if let Some(label) = a.text.as_deref().filter(|s| !s.is_empty()) {
                    if !a.url.is_empty() {
                        let _ = write!(out, "<{}|{label}>", a.url);
                    } else {
                        out.push_str(label);
                    }
                } else if !a.url.is_empty() {
                    let _ = write!(out, "<{}>", a.url);
                }
            }
            RichTextElement::MessageMention(_)
            | RichTextElement::Canvas(_)
            | RichTextElement::Unknown { .. } => {}
        }
    }
}

fn push_rich_text_container(container: &RichTextContainer, out: &mut String) {
    let sep = |buf: &mut String| {
        if !buf.is_empty() && !buf.ends_with('\n') {
            buf.push('\n');
        }
    };
    match container {
        RichTextContainer::Section(s) => {
            sep(out);
            push_rich_text_elements(&s.elements, out);
        }
        RichTextContainer::Header(h) => {
            sep(out);
            push_rich_text_elements(&h.elements, out);
        }
        RichTextContainer::Quote(q) => {
            sep(out);
            push_rich_text_elements(&q.elements, out);
        }
        RichTextContainer::Preformatted(p) => {
            sep(out);
            push_rich_text_elements(&p.elements, out);
        }
        RichTextContainer::List(list) => {
            let start = list.offset.unwrap_or(0) + 1;
            for (idx, item) in list.elements.iter().enumerate() {
                sep(out);
                match list.style {
                    ListStyle::Ordered => {
                        let _ = write!(out, "{}. ", start + idx as u32);
                    }
                    ListStyle::Bullet | ListStyle::Other(_) => out.push_str("• "),
                }
                match item {
                    RichTextContainer::Section(s) => push_rich_text_elements(&s.elements, out),
                    other => push_rich_text_container(other, out),
                }
            }
        }
        RichTextContainer::Divider(_) | RichTextContainer::Unknown { .. } => {}
    }
}

fn rich_text_snippet(blocks: &[Block]) -> Option<String> {
    let mut out = String::new();
    for block in blocks {
        if let Block::RichText(rt) = block {
            for container in &rt.elements {
                push_rich_text_container(container, &mut out);
            }
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Source text used to build a row's snippet: prefers `message.blocks` (which keeps Slack's real
/// newlines and rich-text links/bullets), falling back to `message.text`, then `fallback`.
fn message_snippet_source(message: Option<&Message>, fallback: &str) -> String {
    if let Some(msg) = message {
        if let Some(from_blocks) = rich_text_snippet(&msg.blocks) {
            return from_blocks;
        }
        if !msg.text.is_empty() {
            return msg.text.clone();
        }
    }
    fallback.to_owned()
}

/// Strip a leading or trailing triple-backtick code fence from one line; returns `None` when
/// nothing remains (blank lines and bare `` ``` `` fence lines).
fn clean_snippet_line(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix("```").unwrap_or(trimmed);
    let stripped = stripped.strip_suffix("```").unwrap_or(stripped).trim();
    (!stripped.is_empty()).then_some(stripped)
}

/// Append `"…"` unless `line` already ends with an ellipsis (`'…'` or `"..."`).
fn with_ellipsis(line: &str) -> String {
    if line.ends_with('\u{2026}') || line.ends_with("...") {
        line.to_owned()
    } else {
        format!("{line}\u{2026}")
    }
}

/// Compact kind glyph shown beside the avatar in [`ActivityDensity::Dense`] rows (since dense
/// rows omit the detailed multi-line context line).
fn dense_kind_icon(kind: ActivityKind) -> Option<IconName> {
    match kind {
        ActivityKind::Mention => Some(IconName::AtSign),
        ActivityKind::Thread => Some(IconName::MessageSquareText),
        ActivityKind::Dm => Some(IconName::MessageCircle),
        ActivityKind::Reaction => Some(IconName::FaceSlightlySmiling),
        ActivityKind::Invitation => Some(IconName::UserPlus),
        ActivityKind::App => Some(IconName::Bot),
        ActivityKind::Channel => Some(IconName::Hash),
        ActivityKind::Reminder => Some(IconName::AlarmClock),
        ActivityKind::Unknown => None,
    }
}

/// Single-line snippet derived from [`snippet_preview_lines`] for [`ActivityDensity::Dense`] rows:
/// joins up to two preview lines with a space so multi-line messages stay scannable on one line
/// before `line_clamp(1).text_ellipsis()` truncates at the row edge.
fn dense_snippet_text(snippet_lines: &[SharedString]) -> SharedString {
    match snippet_lines {
        [] => SharedString::default(),
        [only] => only.clone(),
        [first, second, ..] => SharedString::from(format!("{first} {second}")),
    }
}

/// Line-clamp per snippet line: a single-line snippet may wrap across 2 lines, whereas a 2-line
/// snippet clamps each line to 1 so a wrapping line 1 never hides line 2 and its trailing `"…"`
/// under `max_h(px(40.))`.
fn snippet_line_clamp(line_count: usize) -> usize {
    if line_count <= 1 { 2 } else { 1 }
}

/// Precomputed 1–2 line snippet for non-reaction rows: keeps up to 2 non-empty lines, appending
/// `"…"` to the 2nd line whenever additional non-empty lines were omitted (matching Slack's
/// `ActivityMessage` two-line truncation).
fn snippet_preview_lines(body: &str) -> Vec<SharedString> {
    let mut lines = body.lines().filter_map(clean_snippet_line);
    let Some(first) = lines.next() else {
        return Vec::new();
    };
    let Some(second) = lines.next() else {
        return vec![SharedString::from(first.to_owned())];
    };
    let has_more = lines.next().is_some();
    let second_text = if has_more {
        with_ellipsis(second)
    } else {
        second.to_owned()
    };
    vec![
        SharedString::from(first.to_owned()),
        SharedString::from(second_text),
    ]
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
        (Some(g), false) if has_more => format!("Reacted {g} to: {}", with_ellipsis(first)),
        (Some(g), false) => format!("Reacted {g} to: {first}"),
        (Some(g), true) => format!("Reacted {g} to your message"),
        (None, false) if has_more => format!("Reacted to: {}", with_ellipsis(first)),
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

/// Counts unique non-self, non-displayed-actor, non-Slackbot participants from `reply_users`.
fn count_other_reply_users(reply_users: &[UserId], me: &UserId, actor: Option<&UserId>) -> u32 {
    let is_other =
        |user: &UserId| user != me && actor != Some(user) && user.as_str() != "USLACKBOT";
    let mut seen: HashSet<&UserId> = HashSet::with_capacity(reply_users.len());
    let mut others = 0_u32;
    for user in reply_users {
        if seen.insert(user) && is_other(user) {
            others = others.saturating_add(1);
        }
    }
    others
}

/// Thread "+N" other participants: unique users in the thread root's `reply_users` (hydrated
/// alongside the row, or falling back to `message.root`, `message`, or local snapshot
/// `messages`/`threads`) excluding `self_user`, the displayed `actor`, and `USLACKBOT`.
fn thread_other_participants(
    hydrated_reply_users: &[UserId],
    channel: &ChannelId,
    thread_ts: Option<&Ts>,
    actor: Option<&UserId>,
    message: Option<&Message>,
    fixtures: &Fixtures,
) -> u32 {
    let me = &fixtures.self_user;
    let is_other =
        |user: &UserId| user != me && actor != Some(user) && user.as_str() != "USLACKBOT";

    if !hydrated_reply_users.is_empty() {
        return count_other_reply_users(hydrated_reply_users, me, actor);
    }

    let snapshot_root = thread_ts.and_then(|root_ts| {
        fixtures
            .messages
            .get(channel)
            .and_then(|history| history.iter().find(|m| m.ts == *root_ts))
    });
    let root = message
        .and_then(|m| m.root.as_deref())
        .or_else(|| message.filter(|m| !m.reply_users.is_empty()))
        .or(snapshot_root);

    if let Some(root) = root
        && !root.reply_users.is_empty()
    {
        return count_other_reply_users(&root.reply_users, me, actor);
    }

    let mut others: HashSet<&UserId> = HashSet::new();
    if let Some(replies) = thread_ts.and_then(|root_ts| {
        fixtures
            .threads
            .get(&(channel.clone(), root_ts.clone()))
            .map(Vec::as_slice)
    }) {
        others.extend(
            replies
                .iter()
                .filter_map(|reply| reply.user.as_ref())
                .filter(|u| is_other(u)),
        );
    }
    others.len() as u32
}

/// Slack's `gyGa` `ReactionSender` rule for reaction "+N": unique users across all reactions on
/// the message excluding `self_user` and the primary reactor `actor`.
fn reaction_other_actors(
    message: Option<&Message>,
    actor: Option<&UserId>,
    self_user: &UserId,
) -> u32 {
    let Some(message) = message else {
        return 0;
    };
    let mut others: HashSet<&UserId> = HashSet::new();
    for user in message.reactions.iter().flat_map(|r| r.users.iter()) {
        if user != self_user && actor != Some(user) {
            others.insert(user);
        }
    }
    others.len() as u32
}

/// Local calendar date fields used for Activity day headers (`oYPq`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalCivil {
    year: i32,
    month: u32,
    day: u32,
    day_index: i64,
}

impl LocalCivil {
    fn from_unix_with_offset(secs: i64, offset_secs: i64) -> Self {
        let shifted = secs + offset_secs;
        let day_index = shifted.div_euclid(86_400);
        let (year, month, day) = civil_from_days(day_index);
        Self {
            year,
            month,
            day,
            day_index,
        }
    }

    fn from_unix(secs: i64) -> Self {
        Self::from_unix_with_offset(secs, local_utc_offset(secs))
    }

    fn now() -> Self {
        Self::from_unix(now_secs())
    }
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year as i32, m as u32, d as u32)
}

const FULL_MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

fn weekday_name(day_index: i64) -> &'static str {
    // 1970-01-01 (day 0) was Thursday (index 4).
    WEEKDAYS[(day_index + 4).rem_euclid(7) as usize]
}

fn ordinal_suffix(day: u32) -> &'static str {
    match day % 100 {
        11..=13 => "th",
        _ => match day % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    }
}

const SHORT_TO_FULL_MONTHS: [(&str, &str); 11] = [
    ("Jan ", "January "),
    ("Feb ", "February "),
    ("Mar ", "March "),
    ("Apr ", "April "),
    ("Jun ", "June "),
    ("Jul ", "July "),
    ("Aug ", "August "),
    ("Sep ", "September "),
    ("Oct ", "October "),
    ("Nov ", "November "),
    ("Dec ", "December "),
];

/// Widen `messages::activity_stamp`'s abbreviated month (`"Dec 9th"`) to Slack's wide Activity
/// row format (`"December 9th"`, `"December 9th, 2025"` — Slack `YMk5` `rK` with
/// `useShortenCalendarDate: false`).
fn expand_month_name(stamp: String) -> String {
    for (short, full) in SHORT_TO_FULL_MONTHS {
        if let Some(rest) = stamp.strip_prefix(short) {
            return format!("{full}{rest}");
        }
    }
    stamp
}

fn activity_row_stamp(ts: &Ts, clock_24h: bool) -> String {
    expand_month_name(activity_stamp(ts, clock_24h))
}

/// Pure Activity day-divider header following Slack's `formatDateDayDivider` (`oYPq`/`YvgU`):
/// in Slack's order:
/// - different calendar year: `"December 9th, 2025"` (checked first, as Slack does, so on
///   Jan 1 the day before reads `"December 31st, <prev>"`)
/// - today / yesterday: `"Today"` / `"Yesterday"`
/// - older in the same year: `"Thursday, December 10th"`, `"Tuesday, December 15th"`
fn activity_day_header_at(time: &LocalCivil, now: &LocalCivil) -> String {
    let month = FULL_MONTHS
        .get(time.month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or("");
    let date = format!("{month} {}{}", time.day, ordinal_suffix(time.day));
    if time.year != now.year {
        return format!("{date}, {}", time.year);
    }
    match now.day_index - time.day_index {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        _ => format!("{}, {date}", weekday_name(time.day_index)),
    }
}

/// Interleaves local-day headers into `visible` following Slack's `ActivityList` (`e8`/`ta` in
/// cached desktop JS, verified against `02g-slack-activity-threads.png` which shows `"Tuesday,
/// December 15th"` 2 days back right under `"Yesterday"` rows, and `01a`/`03a` where all top rows
/// share `"Yesterday"`): suppresses any header above `pos == 0` (`activity_entry_layout_revisions_2`
/// suppresses both Today and non-Today headers at index 0), and inserts a day header on every
/// subsequent local calendar-day change (`o !== r`).
fn build_visible_entries_with(
    items: &[Item],
    visible: &[usize],
    now: &LocalCivil,
    to_civil: impl Fn(&Ts) -> Option<LocalCivil>,
    out_entries: &mut Vec<VisibleEntry>,
    out_row_indices: &mut Vec<usize>,
) {
    out_entries.clear();
    out_row_indices.clear();
    let mut prev_day: Option<i64> = None;
    for (pos, &ix) in visible.iter().enumerate() {
        if let Some(civil) = to_civil(&items[ix].feed_ts) {
            if pos > 0 && prev_day.is_some_and(|prev| prev != civil.day_index) {
                out_entries.push(VisibleEntry::DayHeader(SharedString::from(
                    activity_day_header_at(&civil, now),
                )));
            }
            prev_day = Some(civil.day_index);
        }
        out_row_indices.push(out_entries.len());
        out_entries.push(VisibleEntry::Row(ix));
    }
}

fn build_visible_entries_at(
    items: &[Item],
    visible: &[usize],
    now: &LocalCivil,
    out_entries: &mut Vec<VisibleEntry>,
    out_row_indices: &mut Vec<usize>,
) {
    build_visible_entries_with(
        items,
        visible,
        now,
        |ts| ts.secs().map(LocalCivil::from_unix),
        out_entries,
        out_row_indices,
    );
}

/// Slack's `ReSP Y` Activity feed order: newest `feed_ts` first, breaking ties by ascending entry
/// `key`, then descending message `ts`.
fn compare_activity_order(a: &Item, b: &Item) -> std::cmp::Ordering {
    b.feed_ts
        .cmp(&a.feed_ts)
        .then_with(|| a.id.0.entry_key.cmp(&b.id.0.entry_key))
        .then_with(|| b.ts.cmp(&a.ts))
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

/// Text parts for the bulk-select banner: `"<N> item(s) selected on page."` and
/// `"Select everything in <Tab label>"`.
fn bulk_selection_banner_parts(count: usize, tab_label: &str) -> (String, String) {
    let noun = if count == 1 { "item" } else { "items" };
    (
        format!("{count} {noun} selected on page."),
        format!("Select everything in {tab_label}"),
    )
}

/// Case-insensitive substring match against a pre-lowercased `needle_lower`, avoiding allocations
/// on the common ASCII path.
fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let needle_bytes = needle_lower.as_bytes();
        return haystack
            .as_bytes()
            .windows(needle_bytes.len())
            .any(|window| window.eq_ignore_ascii_case(needle_bytes));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// Live toolbar search predicate: case-insensitive substring over the row's author line,
/// snippet lines (and reaction body), context/channel label, and body text.
fn item_matches_search(item: &Item, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if contains_case_insensitive(item.author_line.as_ref(), needle_lower) {
        return true;
    }
    if item
        .snippet_lines
        .iter()
        .any(|line| contains_case_insensitive(line.as_ref(), needle_lower))
    {
        return true;
    }
    if item
        .reaction_body
        .as_deref()
        .is_some_and(|body| contains_case_insensitive(body, needle_lower))
    {
        return true;
    }
    let parts = context_line_parts(&item.context);
    if contains_case_insensitive(parts.prefix, needle_lower)
        || contains_case_insensitive(parts.target, needle_lower)
        || contains_case_insensitive(parts.suffix, needle_lower)
    {
        return true;
    }
    if contains_case_insensitive(&item.text, needle_lower) {
        return true;
    }
    let body = item.body();
    body != item.text.as_str() && contains_case_insensitive(body, needle_lower)
}

/// One selectable row in the "In" ("Specific channel or section") filter picker.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InPickerOption {
    Section {
        id: String,
        label: String,
        is_starred: bool,
    },
    Channel {
        id: ChannelId,
        label: String,
        is_private: bool,
    },
}

impl InPickerOption {
    fn into_target(self) -> SpecificTarget {
        match self {
            Self::Section { id, .. } => SpecificTarget::Section { id },
            Self::Channel { id, .. } => SpecificTarget::Channel { id },
        }
    }
}

/// Flattened row descriptors rendered by the virtualized "In" filter picker `ListState`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum InPickerRow {
    SectionHeader,
    Section {
        id: String,
        label: String,
        is_starred: bool,
    },
    Divider,
    ChannelHeader,
    Channel {
        id: ChannelId,
        label: String,
        is_private: bool,
    },
}

impl InPickerRow {
    fn estimated_height(&self) -> f32 {
        match self {
            Self::SectionHeader | Self::ChannelHeader => 24.,
            Self::Divider => 8.,
            Self::Section { .. } | Self::Channel { .. } => 36.,
        }
    }
}

/// Memoized virtualized rows for the open "In" filter picker popover.
struct InPickerCache {
    needle: String,
    fixtures: Arc<Fixtures>,
    rows: Vec<InPickerRow>,
    list_height: f32,
}

fn build_in_picker_rows(options: Vec<InPickerOption>) -> (Vec<InPickerRow>, f32) {
    let mut sections = Vec::new();
    let mut channels = Vec::new();
    for option in options {
        match option {
            InPickerOption::Section {
                id,
                label,
                is_starred,
            } => sections.push(InPickerRow::Section {
                id,
                label,
                is_starred,
            }),
            InPickerOption::Channel {
                id,
                label,
                is_private,
            } => channels.push(InPickerRow::Channel {
                id,
                label,
                is_private,
            }),
        }
    }
    let has_sections = !sections.is_empty();
    let has_channels = !channels.is_empty();
    let mut rows = Vec::with_capacity(
        sections.len()
            + channels.len()
            + usize::from(has_sections)
            + usize::from(has_channels)
            + usize::from(has_sections && has_channels),
    );
    if has_sections {
        rows.push(InPickerRow::SectionHeader);
        rows.extend(sections);
    }
    if has_channels {
        if has_sections {
            rows.push(InPickerRow::Divider);
        }
        rows.push(InPickerRow::ChannelHeader);
        rows.extend(channels);
    }
    let estimated_height = rows
        .iter()
        .map(InPickerRow::estimated_height)
        .sum::<f32>()
        .min(IN_PICKER_MAX_HEIGHT);
    (rows, estimated_height)
}

/// Normalize the "In" picker search query: trim whitespace, strip any leading `#`, and lowercase.
fn normalize_in_picker_query(raw: &str) -> String {
    raw.trim().trim_start_matches('#').to_lowercase()
}

/// Sections and non-archived channels matching `needle_lower` for the "In" filter picker.
fn matching_in_picker_options(
    needle_lower: &str,
    sections: &SectionIndex,
    fixtures: &Fixtures,
) -> Vec<InPickerOption> {
    let mut out = Vec::new();
    for sec in &sections.picker_sections {
        if needle_lower.is_empty() || contains_case_insensitive(&sec.name, needle_lower) {
            out.push(InPickerOption::Section {
                id: sec.id.clone(),
                label: sec.name.clone(),
                is_starred: sec.is_starred,
            });
        }
    }
    for ch in &fixtures.channels {
        if ch.is_archived {
            continue;
        }
        let label = ch
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fixtures.conversation_label(ch));
        if label.is_empty() {
            continue;
        }
        if needle_lower.is_empty() || contains_case_insensitive(&label, needle_lower) {
            out.push(InPickerOption::Channel {
                id: ch.id.clone(),
                label,
                is_private: ch.kind() == ConversationKind::PrivateChannel,
            });
        }
    }
    out
}

/// Fills `out` with the indices of rows admitted by `tab`, `unreads_only`, `filters`, and
/// `search_needle`, in `items` order, reusing `out`'s allocation.
///
/// Server-side filters (`filters.cleared` and `filters.specific_target`) are intentionally NOT
/// re-applied here: Slack already filtered the feed via `archive_only` / `channel_ids` /
/// `channel_section_ids`.
#[allow(clippy::too_many_arguments)]
fn visible_into(
    items: &[Item],
    tab: &ActivityTab,
    unreads_only: bool,
    filters: &FilterBy,
    search_needle: &str,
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
        if !filters.admits_item(item) {
            continue;
        }
        if filters.vip
            && !item
                .actor_user()
                .is_some_and(|user| vips.includes(user, fixtures))
        {
            continue;
        }
        if !item_matches_search(item, search_needle) {
            continue;
        }
        out.push(ix);
    }
}

/// A conversation's sidebar label, or its id when the snapshot does not know it yet.
fn channel_label(fixtures: &Fixtures, channel: &ChannelId) -> String {
    fixtures
        .conversation(channel)
        .map(|conversation| fixtures.conversation_label(conversation))
        .unwrap_or_else(|| channel.to_string())
}

/// Destination label for Mention / Thread context lines: `"Direct message"` for 1:1 DMs
/// (yielding `"Thread in Direct message"` / `"Mention in Direct message"`), else the
/// conversation's sidebar label.
fn context_destination_label(fixtures: &Fixtures, channel: &ChannelId) -> String {
    if fixtures
        .conversation(channel)
        .is_some_and(|conversation| conversation.kind() == ConversationKind::Im)
    {
        "Direct message".to_owned()
    } else {
        channel_label(fixtures, channel)
    }
}

/// Dedupe `incoming` against `existing` and against earlier items in `incoming`, preserving
/// first-seen order. Keyed rows dedupe by `entry_key`; keyless rows dedupe by full `ItemIdData`
/// (including `feed_ts`, `kind`, `channel`, `ts`, `thread_ts`, `actor`, `reaction`). Shared by
/// both `show_remote` (page one) and `append_remote` (continuations) so both paths stay
/// consistent.
fn dedupe_items(existing: &[Item], incoming: impl IntoIterator<Item = Item>) -> Vec<Item> {
    let existing_keys: HashSet<&str> = existing
        .iter()
        .filter_map(|item| item.id.0.entry_key.as_deref())
        .collect();
    let existing_fallback: HashSet<&ItemIdData> = existing
        .iter()
        .filter(|item| item.id.0.entry_key.is_none())
        .map(|item| item.id.0.as_ref())
        .collect();

    let mut added_keys: HashSet<String> = HashSet::new();
    let mut added_fallback: HashSet<ItemId> = HashSet::new();
    let mut out = Vec::new();
    for item in incoming {
        if let Some(key) = item.id.0.entry_key.as_deref() {
            if existing_keys.contains(key) || !added_keys.insert(key.to_owned()) {
                continue;
            }
        } else if existing_fallback.contains(item.id.0.as_ref())
            || !added_fallback.insert(item.id.clone())
        {
            continue;
        }
        out.push(item);
    }
    out
}

/// One of Slack's rows, ready to render.
fn from_remote(item: ActivityItem, from_page_one: bool, fixtures: &Fixtures) -> Item {
    let context = match item.kind {
        ActivityKind::Mention => RowContext::Mention {
            label: context_destination_label(fixtures, &item.channel),
            thread: item.thread_ts.is_some(),
        },
        ActivityKind::Thread => RowContext::Thread {
            label: context_destination_label(fixtures, &item.channel),
        },
        ActivityKind::Reaction | ActivityKind::Channel | ActivityKind::Unknown => {
            RowContext::Channel {
                label: channel_label(fixtures, &item.channel),
            }
        }
        ActivityKind::Dm => RowContext::Dm,
        ActivityKind::App => RowContext::App,
        ActivityKind::Invitation => RowContext::Invitation {
            label: if item.channel.as_str().is_empty() {
                String::new()
            } else {
                context_destination_label(fixtures, &item.channel)
            },
        },
        ActivityKind::Reminder => RowContext::Reminder {
            label: if item.channel.as_str().is_empty() {
                String::new()
            } else {
                context_destination_label(fixtures, &item.channel)
            },
        },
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
            feed_ts.clone(),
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
        select_label: SharedString::default(),
        extra_actors: 0,
        is_agent: false,
        is_app_author: false,
        reply_users: item.reply_users,
        reaction,
        reaction_body: None,
        snippet_lines: Vec::new(),
        dense_snippet: SharedString::default(),
        context,
        text: String::new(),
        unread: item.unread,
        from_page_one,
        count: item.count,
        message: item.message,
    };
    row.init_message_derived(fixtures);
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
                    select_label: SharedString::default(),
                    extra_actors: 0,
                    is_agent: false,
                    is_app_author: false,
                    reply_users: Vec::new(),
                    reaction: None,
                    reaction_body: None,
                    snippet_lines: Vec::new(),
                    dense_snippet: SharedString::default(),
                    context: RowContext::Mention {
                        label: context_destination_label(fixtures, &conversation.id),
                        thread: false,
                    },
                    text: fixtures.preview(message),
                    unread,
                    from_page_one: true,
                    count: 0,
                    message: Some(message.clone()),
                };
                row.init_message_derived(fixtures);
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
                let mut row = Item {
                    id: ItemId::new(
                        None,
                        ActivityKind::Reaction,
                        conversation.id.clone(),
                        message.ts.clone(),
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
                    select_label: SharedString::default(),
                    extra_actors: 0,
                    is_agent: false,
                    is_app_author: false,
                    reply_users: Vec::new(),
                    reaction: Some(newest.to_owned()),
                    reaction_body: None,
                    snippet_lines: Vec::new(),
                    dense_snippet: SharedString::default(),
                    context: RowContext::Channel {
                        label: label.clone(),
                    },
                    text: fixtures.preview(message),
                    unread: false,
                    from_page_one: true,
                    count: 0,
                    message: Some(message.clone()),
                };
                row.init_message_derived(fixtures);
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
        let label = context_destination_label(fixtures, channel);
        let mut row = Item {
            id: ItemId::new(
                None,
                ActivityKind::Thread,
                channel.clone(),
                latest.ts.clone(),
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
            select_label: SharedString::default(),
            extra_actors: 0,
            is_agent: false,
            is_app_author: false,
            reply_users: Vec::new(),
            reaction: None,
            reaction_body: None,
            snippet_lines: Vec::new(),
            dense_snippet: SharedString::default(),
            context: RowContext::Thread { label },
            text: fixtures.preview(latest),
            unread: true,
            from_page_one: true,
            count: 0,
            message: Some(latest.clone()),
        };
        row.init_message_derived(fixtures);
        items.push(row);
    }
    items.sort_by(compare_activity_order);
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
            select_label: SharedString::default(),
            extra_actors: 0,
            is_agent: false,
            is_app_author: false,
            reply_users: Vec::new(),
            reaction: None,
            reaction_body: None,
            snippet_lines: Vec::new(),
            dense_snippet: SharedString::default(),
            context: RowContext::Dm,
            text: String::new(),
            unread,
            from_page_one: true,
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
                &FilterBy::default(),
                "",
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
                FilterBy::default().with_all_mentions(),
                &[],
            ),
            (
                "Mentions + Reactions kinds combine as union",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    reactions: true,
                    ..Default::default()
                }
                .with_all_mentions(),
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
                "Channels kind narrows All to Channel only",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    channels: true,
                    ..Default::default()
                },
                &[6],
            ),
            (
                "Invitations alone admits nothing",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    invitations: true,
                    ..Default::default()
                },
                &[],
            ),
            (
                "Reminders alone admits nothing",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    reminders: true,
                    ..Default::default()
                },
                &[],
            ),
            (
                "Invitations + DMs admits DMs",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    dms: true,
                    invitations: true,
                    ..Default::default()
                },
                &[0],
            ),
            (
                "Reminders + Channels admits Channels",
                ActivityTab::Fixed(FixedTab::All),
                false,
                FilterBy {
                    channels: true,
                    reminders: true,
                    ..Default::default()
                },
                &[6],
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
                    vip: true,
                    ..Default::default()
                }
                .with_all_mentions(),
                &[2],
            ),
        ];

        let mut out = Vec::new();
        for (case, tab, unreads_only, filters, expected) in cases {
            visible_into(
                &items,
                tab,
                *unreads_only,
                filters,
                "",
                &sections,
                &vips,
                &fixtures,
                &mut out,
            );
            assert_eq!(out.as_slice(), *expected, "case: {case}");
        }

        // Invitations admits Invitation only; Reminders admits Reminder only.
        let only_invitations = FilterBy {
            invitations: true,
            ..Default::default()
        };
        let only_reminders = FilterBy {
            reminders: true,
            ..Default::default()
        };
        assert!(only_invitations.admits_kind(ActivityKind::Invitation));
        assert!(!only_invitations.admits_kind(ActivityKind::Reminder));
        assert!(only_reminders.admits_kind(ActivityKind::Reminder));
        assert!(!only_reminders.admits_kind(ActivityKind::Invitation));
        for filter in [&only_invitations, &only_reminders] {
            for kind in [
                ActivityKind::Unknown,
                ActivityKind::Mention,
                ActivityKind::Thread,
                ActivityKind::Reaction,
                ActivityKind::Dm,
                ActivityKind::App,
                ActivityKind::Channel,
            ] {
                assert!(
                    !filter.admits_kind(kind),
                    "{filter:?} must not admit {kind:?}"
                );
            }
        }
    }

    #[test]
    fn filter_mentions_subfilters_and_notifications_from() {
        let fixtures = crate::fixtures::load();
        let sections = SectionIndex::default();
        let vips = Vips::default();

        let make_mention = |entry_kind: Option<&str>, is_app_author: bool| {
            let mut row = item(ActivityKind::Mention, DAY_ONE, true);
            row.entry = entry_kind.map(|kind| ActivityEntry {
                kind: kind.to_owned(),
                key: format!("{kind}-C1-1"),
                feed_ts: Ts::from(DAY_ONE),
            });
            row.is_app_author = is_app_author;
            row
        };
        let mut app_row = item(ActivityKind::App, DAY_ONE, false);
        app_row.is_app_author = false;
        let mut human_thread = item(ActivityKind::Thread, DAY_ONE, false);
        human_thread.is_app_author = false;
        let mut agent_thread = item(ActivityKind::Thread, DAY_ONE, false);
        agent_thread.is_app_author = true;

        let items = vec![
            make_mention(None, false),            // 0: fixture mention (at_user)
            make_mention(Some("at_user"), false), // 1: at_user
            make_mention(Some("unjoined_channel_mention"), false), // 2: maps to at_user
            make_mention(Some("at_channel"), false), // 3: at_channel
            make_mention(Some("at_everyone"), false), // 4: maps to at_channel
            make_mention(Some("at_user_group"), false), // 5: at_user_group
            make_mention(Some("keyword"), false), // 6: keyword
            make_mention(Some("other_mention"), false), // 7: unknown mention subtype
            make_mention(Some("at_user"), true),  // 8: agent at_user mention
            app_row,                              // 9: App kind
            human_thread,                         // 10: human Thread
            agent_thread,                         // 11: agent Thread
        ];

        // Parent toggle <-> sub-filter state invariants.
        let mut toggle = FilterBy::default();
        assert!(!toggle.any_mentions());
        assert!(!toggle.all_mentions());
        assert!(!toggle.partial_mentions());
        toggle.at_channel = true;
        assert!(toggle.any_mentions());
        assert!(!toggle.all_mentions());
        assert!(toggle.partial_mentions());
        toggle.set_mentions(true);
        assert!(toggle.all_mentions());
        assert!(!toggle.partial_mentions());
        assert_eq!(toggle.mention_count(), 4);
        toggle.keyword = false;
        assert!(toggle.partial_mentions());
        assert_eq!(toggle.mention_count(), 3);
        toggle.set_mentions(false);
        assert!(!toggle.any_mentions());
        assert_eq!(toggle.mention_count(), 0);

        // Dropdown labels match Slack.
        assert_eq!(
            NotificationsFrom::Everyone.label(),
            "People, apps, and agents"
        );
        assert_eq!(NotificationsFrom::PeopleOnly.label(), "People only");
        assert_eq!(NotificationsFrom::AppsOnly.label(), "Apps and agents only");

        // Self mention label formats as "@<display name>".
        let expected_self = format!(
            "@{}",
            fixtures
                .user(&fixtures.self_user)
                .map(User::display_name)
                .unwrap_or("you")
        );
        assert_eq!(self_mention_label(&fixtures).as_ref(), expected_self);

        let cases: &[(&str, ActivityTab, FilterBy, &[usize])] = &[
            (
                "at_user admits fixture mention, at_user, unjoined_channel_mention (incl. agent)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_user: true,
                    ..Default::default()
                },
                &[0, 1, 2, 8],
            ),
            (
                "at_channel admits at_channel and at_everyone",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_channel: true,
                    ..Default::default()
                },
                &[3, 4],
            ),
            (
                "at_user_group admits at_user_group only",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_user_group: true,
                    ..Default::default()
                },
                &[5],
            ),
            (
                "keyword admits keyword only",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    keyword: true,
                    ..Default::default()
                },
                &[6],
            ),
            (
                "partial sub-filters union selected subtypes",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_channel: true,
                    keyword: true,
                    ..Default::default()
                },
                &[3, 4, 6],
            ),
            (
                "parent Mentions (all 4 sub-filters) admits every mention including unknown subtype",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy::default().with_all_mentions(),
                &[0, 1, 2, 3, 4, 5, 6, 7, 8],
            ),
            (
                "Mentions tab with default FilterBy admits all mentions",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy::default(),
                &[0, 1, 2, 3, 4, 5, 6, 7, 8],
            ),
            (
                "Mentions tab narrowed by partial sub-filter (at_channel)",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy {
                    at_channel: true,
                    ..Default::default()
                },
                &[3, 4],
            ),
            (
                "NotificationsFrom::PeopleOnly hides App kind and is_app_author rows",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    notifications_from: NotificationsFrom::PeopleOnly,
                    ..Default::default()
                },
                &[0, 1, 2, 3, 4, 5, 6, 7, 10],
            ),
            (
                "NotificationsFrom::AppsOnly shows only App kind and is_app_author rows",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    notifications_from: NotificationsFrom::AppsOnly,
                    ..Default::default()
                },
                &[8, 9, 11],
            ),
            (
                "NotificationsFrom::AppsOnly narrows Threads tab to agent thread only",
                ActivityTab::Fixed(FixedTab::Threads),
                FilterBy {
                    notifications_from: NotificationsFrom::AppsOnly,
                    ..Default::default()
                },
                &[11],
            ),
            (
                "NotificationsFrom::PeopleOnly combines with at_user sub-filter",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_user: true,
                    notifications_from: NotificationsFrom::PeopleOnly,
                    ..Default::default()
                },
                &[0, 1, 2],
            ),
        ];

        let mut out = Vec::new();
        for (case, tab, filters, expected) in cases {
            visible_into(
                &items, tab, false, filters, "", &sections, &vips, &fixtures, &mut out,
            );
            assert_eq!(out.as_slice(), *expected, "case: {case}");
        }

        // B1 regression: `is_app_author` must not depend on the "+N" AGENT-badge gate and must
        // cover `is_bot` and `is_app_user` profiles in addition to `User::is_agent()`.
        let mut fx = crate::fixtures::load();
        let agent_id = UserId::from("U_B1_AGENT");
        let bot_id = UserId::from("U_B1_BOT");
        let app_user_id = UserId::from("U_B1_APPUSER");
        let other_id = UserId::from("U_B1_OTHER");
        fx.users_mut().push(User {
            id: agent_id.clone(),
            name: "agent-bot".into(),
            agent_status: Some("consistently_an_agent".into()),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: bot_id.clone(),
            name: "ci-bot".into(),
            is_bot: true,
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: app_user_id.clone(),
            name: "deploy-app".into(),
            is_app_user: true,
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: other_id.clone(),
            name: "other-human".into(),
            ..Default::default()
        });
        let ch = ChannelId::from("C_B1");
        let agent_multi_thread = from_remote(
            ActivityItem {
                kind: ActivityKind::Thread,
                unread: true,
                feed_ts: Ts::from(DAY_ONE),
                key: "thread_v2-b1-1".into(),
                channel: ch.clone(),
                thread_ts: Some(Ts::from(DAY_ONE)),
                ts: Ts::from(DAY_ONE),
                actor: Some(agent_id.clone()),
                reply_users: vec![agent_id.clone(), other_id.clone()],
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(agent_id.clone()),
                    text: "agent thread reply".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            true,
            &fx,
        );
        assert!(
            agent_multi_thread.extra_actors > 0 && !agent_multi_thread.is_agent,
            "multi-participant agent thread hides the AGENT badge"
        );
        assert!(
            agent_multi_thread.is_app_author,
            "multi-participant agent thread must still count as app/agent-originated"
        );
        let bot_mention = from_remote(
            ActivityItem {
                kind: ActivityKind::Mention,
                unread: true,
                feed_ts: Ts::from(DAY_ONE),
                key: "at_user-b1-bot".into(),
                channel: ch.clone(),
                ts: Ts::from(DAY_ONE),
                actor: Some(bot_id.clone()),
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(bot_id.clone()),
                    text: "bot ping".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            true,
            &fx,
        );
        assert!(!bot_mention.is_agent && bot_mention.is_app_author);
        let app_user_mention = from_remote(
            ActivityItem {
                kind: ActivityKind::Mention,
                unread: true,
                feed_ts: Ts::from(DAY_ONE),
                key: "at_user-b1-app".into(),
                channel: ch.clone(),
                ts: Ts::from(DAY_ONE),
                actor: Some(app_user_id.clone()),
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(app_user_id.clone()),
                    text: "app user ping".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            true,
            &fx,
        );
        assert!(!app_user_mention.is_agent && app_user_mention.is_app_author);
        let human_mention = from_remote(
            ActivityItem {
                kind: ActivityKind::Mention,
                unread: true,
                feed_ts: Ts::from(DAY_ONE),
                key: "at_user-b1-human".into(),
                channel: ch,
                ts: Ts::from(DAY_ONE),
                actor: Some(other_id.clone()),
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(other_id),
                    text: "human ping".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            true,
            &fx,
        );
        assert!(!human_mention.is_app_author);

        let b1_items = vec![
            agent_multi_thread,
            bot_mention,
            app_user_mention,
            human_mention,
        ];
        visible_into(
            &b1_items,
            &ActivityTab::Fixed(FixedTab::All),
            false,
            &FilterBy {
                notifications_from: NotificationsFrom::AppsOnly,
                ..Default::default()
            },
            "",
            &sections,
            &vips,
            &fx,
            &mut out,
        );
        assert_eq!(
            out.as_slice(),
            &[0, 1, 2],
            "AppsOnly must include multi-participant agent threads, bot mentions, and app-user mentions"
        );
        visible_into(
            &b1_items,
            &ActivityTab::Fixed(FixedTab::All),
            false,
            &FilterBy {
                notifications_from: NotificationsFrom::PeopleOnly,
                ..Default::default()
            },
            "",
            &sections,
            &vips,
            &fx,
            &mut out,
        );
        assert_eq!(
            out.as_slice(),
            &[3],
            "PeopleOnly must exclude multi-participant agent threads, bot mentions, and app-user mentions"
        );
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

        // Thread "+N" and reaction "+N" author line counts (Slack's `GJ3U wy` & `gyGa ReactionSender`).
        let mut fixtures = crate::fixtures::load();
        let me = fixtures.self_user.clone();
        let u_ann = UserId::from("U_ANN");
        let u_hurtig = UserId::from("U_HURTIG");
        let u_adan = UserId::from("U_ADAN");
        let u_sofie = UserId::from("U_SOFIE");
        let u_other = UserId::from("U_OTHER");
        let u_slackbot = UserId::from("USLACKBOT");
        for (id, name) in [
            (&u_ann, "Ann Hedberg"),
            (&u_hurtig, "Hurtig"),
            (&u_adan, "Adán"),
            (&u_sofie, "Sofie"),
            (&u_other, "Other"),
        ] {
            fixtures.users_mut().push(User {
                id: id.clone(),
                name: name.to_lowercase(),
                real_name: Some(name.to_owned()),
                profile: slackless_core::types::Profile {
                    display_name: Some(name.to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let ch = ChannelId::from("C_THREAD");
        let root_ts = Ts::from(DAY_ONE);
        struct PlusNCase<'a> {
            name: &'a str,
            item: ActivityItem,
            expected_extra: u32,
            expected_author_line: &'a str,
        }
        let mk_thread = |actor: &UserId, reply_users: Vec<UserId>| ActivityItem {
            kind: ActivityKind::Thread,
            feed_ts: Ts::from(DAY_TWO),
            key: "thread_v2-C-1".into(),
            channel: ch.clone(),
            thread_ts: Some(root_ts.clone()),
            ts: Ts::from(DAY_TWO),
            actor: None,
            message: Some(Message {
                ts: Ts::from(DAY_TWO),
                thread_ts: Some(root_ts.clone()),
                user: Some(actor.clone()),
                text: "reply".into(),
                ..Default::default()
            }),
            reply_users,
            ..Default::default()
        };
        let mk_reaction =
            |reactor: &UserId, reactions: Vec<slackless_core::types::Reaction>| ActivityItem {
                kind: ActivityKind::Reaction,
                feed_ts: Ts::from(DAY_TWO),
                key: "message_reaction-C-1".into(),
                channel: ch.clone(),
                ts: Ts::from(DAY_ONE),
                actor: Some(reactor.clone()),
                reaction: Some(slackless_core::api::ActivityReaction {
                    name: "thumbsup".into(),
                    user: Some(reactor.clone()),
                }),
                message: Some(Message {
                    ts: Ts::from(DAY_ONE),
                    user: Some(me.clone()),
                    text: "shipped".into(),
                    reactions,
                    ..Default::default()
                }),
                ..Default::default()
            };
        let plus_n_cases = [
            PlusNCase {
                name: "thread with 5 reply_users including self and actor yields +3 (Hurtig +3)",
                item: mk_thread(
                    &u_hurtig,
                    vec![
                        u_hurtig.clone(),
                        u_adan.clone(),
                        u_sofie.clone(),
                        u_other.clone(),
                        me.clone(),
                    ],
                ),
                expected_extra: 3,
                expected_author_line: "Hurtig +3",
            },
            PlusNCase {
                name: "thread with only self + actor + USLACKBOT yields 0 (no +N)",
                item: mk_thread(&u_hurtig, vec![u_hurtig.clone(), me.clone(), u_slackbot]),
                expected_extra: 0,
                expected_author_line: "Hurtig",
            },
            PlusNCase {
                name: "thread with no reply_users yields 0",
                item: mk_thread(&u_ann, vec![]),
                expected_extra: 0,
                expected_author_line: "Ann Hedberg",
            },
            PlusNCase {
                name: "thread with 25-entry reply_users counts unique non-self/non-actor list entries only (ignores root reply_users_count)",
                item: {
                    let mut users: Vec<UserId> = (0..23)
                        .map(|i| UserId::from(format!("U_EXTRA_{i}")))
                        .collect();
                    users.push(u_hurtig.clone());
                    users.push(me.clone());
                    let mut item = mk_thread(&u_hurtig, users);
                    if let Some(msg) = item.message.as_mut() {
                        msg.reply_users_count = Some(31);
                    }
                    item
                },
                expected_extra: 23,
                expected_author_line: "Hurtig +23",
            },
            PlusNCase {
                name: "thread with 25-entry reply_users deduplicates repeats and excludes self/USLACKBOT without tail math",
                item: {
                    let mut users: Vec<UserId> = (0..22)
                        .map(|i| UserId::from(format!("U_EXTRA_{i}")))
                        .collect();
                    users.push(UserId::from("U_EXTRA_0")); // duplicate
                    users.push(me.clone());
                    users.push(UserId::from("USLACKBOT"));
                    let mut item = mk_thread(&u_hurtig, users);
                    if let Some(msg) = item.message.as_mut() {
                        msg.reply_users_count = Some(31);
                    }
                    item
                },
                expected_extra: 22,
                expected_author_line: "Hurtig +22",
            },
            PlusNCase {
                name: "reaction with two distinct non-self reactors yields +1 (Adán +1)",
                item: mk_reaction(
                    &u_adan,
                    vec![
                        slackless_core::types::Reaction {
                            name: "star2".into(),
                            count: 1,
                            users: vec![u_ann.clone()],
                        },
                        slackless_core::types::Reaction {
                            name: "+1".into(),
                            count: 1,
                            users: vec![u_adan.clone()],
                        },
                    ],
                ),
                expected_extra: 1,
                expected_author_line: "Adán +1",
            },
            PlusNCase {
                name: "reaction where same reactor added two emojis (plus self) yields 0",
                item: mk_reaction(
                    &u_adan,
                    vec![
                        slackless_core::types::Reaction {
                            name: "star2".into(),
                            count: 2,
                            users: vec![u_adan.clone(), me.clone()],
                        },
                        slackless_core::types::Reaction {
                            name: "pray".into(),
                            count: 1,
                            users: vec![u_adan.clone()],
                        },
                    ],
                ),
                expected_extra: 0,
                expected_author_line: "Adán",
            },
        ];
        for case in plus_n_cases {
            let row = from_remote(case.item, true, &fixtures);
            assert_eq!(row.extra_actors, case.expected_extra, "case: {}", case.name);
            assert_eq!(
                row.author_line.as_ref(),
                case.expected_author_line,
                "case: {}",
                case.name
            );
        }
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
    fn a_snippet_keeps_its_first_two_lines_and_appends_ellipsis_when_cut() {
        let cases: &[(&str, &str, &[&str])] = &[
            ("single line has no ellipsis", "one line", &["one line"]),
            (
                "exact two lines have no ellipsis",
                "Line 1\nLine 2",
                &["Line 1", "Line 2"],
            ),
            (
                "three lines appends ellipsis to line 2",
                "Skalningsinställningar.\nHur såg cache ut?\nVad har ni i cloudflare?",
                &["Skalningsinställningar.", "Hur såg cache ut?\u{2026}"],
            ),
            (
                "skips blank lines and appends ellipsis when more lines follow",
                "Intro\n\n• first\n• second",
                &["Intro", "• first\u{2026}"],
            ),
            (
                "does not double-append ellipsis when line 2 already ends with one",
                "First\nSecond\u{2026}\nThird",
                &["First", "Second\u{2026}"],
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
            let got = snippet_preview_lines(body);
            let got_refs: Vec<&str> = got.iter().map(SharedString::as_ref).collect();
            assert_eq!(got_refs.as_slice(), *expected, "case: {case}");
        }

        // Rich-text blocks preserve real newlines that Slack's fallback `text` collapses (e.g.
        // bold heading + `\n` body on a reaction row).
        let msg = Message {
            ts: Ts::from(DAY_ONE),
            text: "*Vad hände (svensk tid)* Strax före 16".into(),
            blocks: vec![Block::RichText(slackless_core::types::RichTextBlock {
                block_id: None,
                elements: vec![RichTextContainer::Section(
                    slackless_core::types::rich_text::RichTextSection {
                        elements: vec![
                            RichTextElement::Text(slackless_core::types::rich_text::TextElement {
                                text: "Vad hände (svensk tid)".into(),
                                style: None,
                            }),
                            RichTextElement::Text(slackless_core::types::rich_text::TextElement {
                                text: "\nStrax före 16".into(),
                                style: None,
                            }),
                        ],
                    },
                )],
            })],
            ..Default::default()
        };
        let source = message_snippet_source(Some(&msg), "");
        assert_eq!(
            reaction_body(Some("thumbsup"), &source),
            format!(
                "Reacted {} to: Vad hände (svensk tid)\u{2026}",
                emoji::display_glyph("thumbsup").unwrap()
            )
        );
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
                    reply_users: Vec::new(),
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
                    reply_users: Vec::new(),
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
                    reply_users: Vec::new(),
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
                    UiAction::Filters(filters) => f.set_filters(filters.clone(), cx),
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
                reply_users: Vec::new(),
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
                reply_users: Vec::new(),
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
                reply_users: Vec::new(),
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

    #[gpui::test]
    fn activity_paging_appends_dedupes_preserves_order_and_selection_and_resets_on_refresh(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let fx = Arc::new(fx);

        let load_more_cursors = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let cursors_sub = load_more_cursors.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        // Short window so 12 rows clearly overflow and scrolling near the end can be exercised.
        let win = cx.open_window(
            gpui::size(gpui::px(600.), gpui::px(260.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| {
                    if let ActivityEvent::LoadMore { cursor } = event {
                        cursors_sub.borrow_mut().push(cursor.clone());
                    }
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let c1 = ChannelId::from("C0GEN");
        let mk_item = |key: &str, feed_ts: &str, unread: bool, text: &str| ActivityItem {
            kind: ActivityKind::Mention,
            unread,
            feed_ts: Ts::from(feed_ts),
            key: key.into(),
            channel: c1.clone(),
            thread_ts: None,
            ts: Ts::from(feed_ts),
            actor: Some(UserId::from("U0BOB")),
            reaction: None,
            count: u32::from(unread),
            message: Some(Message {
                ts: Ts::from(feed_ts),
                user: Some(UserId::from("U0BOB")),
                text: text.into(),
                ..Default::default()
            }),
            reply_users: Vec::new(),
        };

        // Page 1: 12 items (1795200012 .. 1795200001), with next_cursor "c2".
        let page1_items: Vec<ActivityItem> = (1..=12)
            .rev()
            .map(|n| {
                mk_item(
                    &format!("k-{n:02}"),
                    &format!("17952000{n:02}.000100"),
                    n == 12,
                    &format!("row {n}"),
                )
            })
            .collect();

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: page1_items,
                        next_cursor: Some("c2".into()),
                    },
                    cx,
                );
                // Select k-06 (index 6 in descending 12..=1).
                f.selected = Some(6);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        // At scroll top (offset.y == 0), no continuation page is requested.
        assert!(
            load_more_cursors.borrow().is_empty(),
            "opening page one at scroll top must not eagerly fetch page two"
        );

        // Scroll near the end and draw twice: LoadMore("c2") fires exactly once while in flight.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                assert!(
                    f.list.max_offset_for_scrollbar().y > px(0.),
                    "12 rows in 260px window must overflow"
                );
                f.list.scroll_to_end();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            *load_more_cursors.borrow(),
            vec!["c2".to_owned()],
            "scrolling near end must emit LoadMore once while in flight"
        );

        // Table of paging transitions: stale cursor ignored, append with dedupe/sort/selection
        // & page-one-only unread count (Item B), error + retry guard, stale error ignored,
        // final page with no cursor stopping requests, and page-one refresh resetting paging
        // (then old page-two arrival/error ignored — Item A).
        enum Step {
            Append(&'static str, SlackFeed),
            MoreError(&'static str, &'static str),
            RetryMore,
            Refresh(SlackFeed),
            ScrollToBottom,
        }
        struct Case {
            name: &'static str,
            step: Step,
            expected_emitted: &'static [&'static str],
            expected_selected_key: Option<&'static str>,
            expected_count: usize,
            expected_unread: u32,
            expected_head_tail: (&'static str, &'static str),
            expected_next_cursor: Option<&'static str>,
            expected_more_failed: bool,
        }

        let cases = [
            Case {
                name: "stale cursor response does not append or overwrite next_cursor",
                step: Step::Append(
                    "stale_c1",
                    SlackFeed {
                        items: vec![mk_item("k-stale", "1795100000.000100", true, "stale")],
                        next_cursor: Some("c_bad".into()),
                    },
                ),
                expected_emitted: &[],
                expected_selected_key: Some("k-06"),
                expected_count: 12,
                expected_unread: 1,
                expected_head_tail: ("k-12", "k-01"),
                expected_next_cursor: Some("c2"),
                expected_more_failed: false,
            },
            Case {
                name: "append page 2 dedupes k-01, sorts out-of-order feed_ts, keeps selected k-06, keeps page-1 unread count",
                step: Step::Append(
                    "c2",
                    SlackFeed {
                        items: vec![
                            // Duplicate of existing k-01 with flipped unread: existing row must win.
                            mk_item("k-01", "1795200001.000100", true, "dup should drop"),
                            // Newer feed_ts sorting ABOVE k-06 (shifts k-06 from index 6 to index 7);
                            // unread on page 2 must NOT inflate rail unread_count (Item B).
                            mk_item("k-08b", "1795200008.500100", true, "late reaction"),
                            // Six older rows so the list grows well past NEAR_END_PX.
                            mk_item("k-00f", "1795200000.600100", false, "older row 6"),
                            mk_item("k-00e", "1795200000.500100", false, "older row 5"),
                            mk_item("k-00d", "1795200000.400100", false, "older row 4"),
                            mk_item("k-00c", "1795200000.300100", false, "older row 3"),
                            mk_item("k-00b", "1795200000.200100", false, "older row 2"),
                            mk_item("k-00a", "1795200000.100100", false, "older row 1"),
                        ],
                        next_cursor: Some("c3".into()),
                    },
                ),
                expected_emitted: &[],
                expected_selected_key: Some("k-06"),
                expected_count: 19,
                expected_unread: 1, // page-one k-12 only; k-08b came from page 2
                expected_head_tail: ("k-12", "k-00a"),
                expected_next_cursor: Some("c3"),
                expected_more_failed: false,
            },
            Case {
                name: "scrolling to bottom requests c3 once",
                step: Step::ScrollToBottom,
                expected_emitted: &["c3"],
                expected_selected_key: Some("k-06"),
                expected_count: 19,
                expected_unread: 1,
                expected_head_tail: ("k-12", "k-00a"),
                expected_next_cursor: Some("c3"),
                expected_more_failed: false,
            },
            Case {
                name: "continuation error for matching c3 keeps cursor and stops auto-looping",
                step: Step::MoreError("c3", "rate_limited"),
                expected_emitted: &[],
                expected_selected_key: Some("k-06"),
                expected_count: 19,
                expected_unread: 1,
                expected_head_tail: ("k-12", "k-00a"),
                expected_next_cursor: Some("c3"),
                expected_more_failed: true,
            },
            Case {
                name: "retry re-emits c3 and clears Failed state",
                step: Step::RetryMore,
                expected_emitted: &["c3"],
                expected_selected_key: Some("k-06"),
                expected_count: 19,
                expected_unread: 1,
                expected_head_tail: ("k-12", "k-00a"),
                expected_next_cursor: Some("c3"),
                expected_more_failed: false,
            },
            Case {
                name: "final page with no cursor appends and clears next_cursor",
                step: Step::Append(
                    "c3",
                    SlackFeed {
                        items: vec![mk_item("k-old", "1795199999.000100", false, "oldest")],
                        next_cursor: None,
                    },
                ),
                expected_emitted: &[],
                expected_selected_key: Some("k-06"),
                expected_count: 20,
                expected_unread: 1,
                expected_head_tail: ("k-12", "k-old"),
                expected_next_cursor: None,
                expected_more_failed: false,
            },
            Case {
                name: "scrolling to bottom after cursor is gone emits no further request",
                step: Step::ScrollToBottom,
                expected_emitted: &[],
                expected_selected_key: Some("k-06"),
                expected_count: 20,
                expected_unread: 1,
                expected_head_tail: ("k-12", "k-old"),
                expected_next_cursor: None,
                expected_more_failed: false,
            },
            Case {
                name: "page-one refresh replaces rows and resets paging with a fresh cursor",
                step: Step::Refresh(SlackFeed {
                    items: (1..=12)
                        .rev()
                        .map(|n| {
                            mk_item(
                                &format!("r-{n:02}"),
                                &format!("17953000{n:02}.000100"),
                                n == 12,
                                &format!("refreshed {n}"),
                            )
                        })
                        .collect(),
                    next_cursor: Some("c2_fresh".into()),
                }),
                expected_emitted: &[],
                expected_selected_key: None,
                expected_count: 12,
                expected_unread: 1,
                expected_head_tail: ("r-12", "r-01"),
                expected_next_cursor: Some("c2_fresh"),
                expected_more_failed: false,
            },
            Case {
                name: "late old page-two arrival after page-one refresh is ignored",
                step: Step::Append(
                    "c2",
                    SlackFeed {
                        items: vec![mk_item("k-late", "1795200000.000100", true, "late old p2")],
                        next_cursor: Some("c_stale_next".into()),
                    },
                ),
                expected_emitted: &[],
                expected_selected_key: None,
                expected_count: 12,
                expected_unread: 1,
                expected_head_tail: ("r-12", "r-01"),
                expected_next_cursor: Some("c2_fresh"),
                expected_more_failed: false,
            },
            Case {
                name: "late old page-two error after page-one refresh does not show Failed footer",
                step: Step::MoreError("c2", "old_timeout"),
                expected_emitted: &[],
                expected_selected_key: None,
                expected_count: 12,
                expected_unread: 1,
                expected_head_tail: ("r-12", "r-01"),
                expected_next_cursor: Some("c2_fresh"),
                expected_more_failed: false,
            },
            Case {
                name: "after refresh, scrolling to bottom requests the fresh cursor",
                step: Step::ScrollToBottom,
                expected_emitted: &["c2_fresh"],
                expected_selected_key: None,
                expected_count: 12,
                expected_unread: 1,
                expected_head_tail: ("r-12", "r-01"),
                expected_next_cursor: Some("c2_fresh"),
                expected_more_failed: false,
            },
        ];

        let anchored_key = |f: &ActivityFeed| -> Option<(String, ListOffset)> {
            let top = f.list.logical_scroll_top();
            match f.visible_entries.get(top.item_ix)? {
                VisibleEntry::Row(ix) => Some((f.items[*ix].entry.as_ref()?.key.clone(), top)),
                VisibleEntry::DayHeader(_) => None,
            }
        };

        let mut anchor_checked = false;
        for case in cases {
            load_more_cursors.borrow_mut().clear();
            let anchor_before = if case.name.contains("sorts out-of-order feed_ts") {
                let before = vcx
                    .update(|_, cx| anchored_key(feed.read(cx)))
                    .expect("precondition: list must be anchored on a row before k-08b append");
                assert!(
                    before.1.item_ix > 4,
                    "precondition: viewport must be scrolled below k-08b's insertion index (4), got {before:?}"
                );
                Some(before)
            } else {
                None
            };
            vcx.update(|window, cx| {
                feed.update(cx, |f, cx| match case.step {
                    Step::Append(cursor, page) => f.append_remote(cursor, page, cx),
                    Step::MoreError(cursor, err) => f.show_more_error(cursor, err, cx),
                    Step::RetryMore => {
                        f.retry_next_page(cx);
                    }
                    Step::Refresh(page) => f.show_remote(page, cx),
                    Step::ScrollToBottom => {
                        f.list.scroll_to_end();
                        cx.notify();
                    }
                });
                let _ = window.draw(cx);
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();

            if let Some((before_key, before_top)) = anchor_before {
                anchor_checked = true;
                vcx.update(|_, cx| {
                    let f = feed.read(cx);
                    let (after_key, after_top) = anchored_key(f)
                        .expect("anchored row must remain a row after k-08b append");
                    assert_eq!(
                        after_key, before_key,
                        "appending k-08b above the viewport must keep the anchored row identity (before={before_top:?}, after={after_top:?})"
                    );
                    assert_eq!(
                        after_top.item_ix,
                        before_top.item_ix + 1,
                        "anchor index must shift by +1 for the single row inserted above it"
                    );
                    assert_eq!(
                        after_top.offset_in_item, before_top.offset_in_item,
                        "pixel offset inside the anchored row must stay intact"
                    );
                });
            }

            let emitted: Vec<String> = load_more_cursors.borrow().clone();
            let expected_emitted: Vec<String> = case
                .expected_emitted
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            assert_eq!(emitted, expected_emitted, "emitted cursors: {}", case.name);

            vcx.update(|_, cx| {
                let f = feed.read(cx);
                assert_eq!(f.items.len(), case.expected_count, "count: {}", case.name);
                assert_eq!(
                    f.unread_count(),
                    case.expected_unread,
                    "unread: {}",
                    case.name
                );
                assert_eq!(
                    f.next_cursor.as_deref(),
                    case.expected_next_cursor,
                    "next_cursor: {}",
                    case.name
                );
                assert_eq!(
                    matches!(f.more_load, MoreLoad::Failed(_)),
                    case.expected_more_failed,
                    "more_load failed state: {}",
                    case.name
                );
                let first_key = f.items[0].entry.as_ref().expect("head entry").key.as_str();
                let last_key = f
                    .items
                    .last()
                    .expect("non-empty")
                    .entry
                    .as_ref()
                    .expect("tail entry")
                    .key
                    .as_str();
                assert_eq!(
                    (first_key, last_key),
                    case.expected_head_tail,
                    "order head/tail: {}",
                    case.name
                );
                // Verify full descending feed_ts ordering.
                for pair in f.items.windows(2) {
                    assert!(
                        pair[0].feed_ts >= pair[1].feed_ts,
                        "feed_ts must stay descending: {}",
                        case.name
                    );
                }
                let selected_key = f
                    .selected
                    .and_then(|pos| f.visible_cache.get(pos).copied())
                    .and_then(|ix| f.items.get(ix))
                    .and_then(|item| item.entry.as_ref())
                    .map(|entry| entry.key.as_str());
                assert_eq!(
                    selected_key, case.expected_selected_key,
                    "selected row: {}",
                    case.name
                );
            });
        }
        assert!(
            anchor_checked,
            "out-of-order feed_ts scroll-anchor check must actually run"
        );
    }

    #[test]
    fn context_line_and_agent_badge_model() {
        struct ContextCase {
            name: &'static str,
            ctx: RowContext,
            expected: ContextLineParts<'static>,
        }
        let context_cases = [
            ContextCase {
                name: "thread carries thread icon and bold channel target",
                ctx: RowContext::Thread {
                    label: "# pushed-partnersense".into(),
                },
                expected: ContextLineParts {
                    icon: Some(IconName::MessageSquareText),
                    prefix: "Thread in",
                    target: "# pushed-partnersense",
                    suffix: "",
                },
            },
            ContextCase {
                name: "mention in thread carries @ icon, target, and thread suffix",
                ctx: RowContext::Mention {
                    label: "# eng-order-private".into(),
                    thread: true,
                },
                expected: ContextLineParts {
                    icon: Some(IconName::AtSign),
                    prefix: "Mention in",
                    target: "# eng-order-private",
                    suffix: "thread",
                },
            },
            ContextCase {
                name: "mention in channel omits thread suffix",
                ctx: RowContext::Mention {
                    label: "# random".into(),
                    thread: false,
                },
                expected: ContextLineParts {
                    icon: Some(IconName::AtSign),
                    prefix: "Mention in",
                    target: "# random",
                    suffix: "",
                },
            },
            ContextCase {
                name: "reaction/channel context carries channel target only",
                ctx: RowContext::Channel {
                    label: "# pushed-partnersense".into(),
                },
                expected: ContextLineParts {
                    icon: None,
                    prefix: "",
                    target: "# pushed-partnersense",
                    suffix: "",
                },
            },
            ContextCase {
                name: "dm context",
                ctx: RowContext::Dm,
                expected: ContextLineParts {
                    icon: None,
                    prefix: "Direct message",
                    target: "",
                    suffix: "",
                },
            },
            ContextCase {
                name: "app context",
                ctx: RowContext::App,
                expected: ContextLineParts {
                    icon: None,
                    prefix: "App",
                    target: "",
                    suffix: "",
                },
            },
        ];
        for case in &context_cases {
            assert_eq!(
                context_line_parts(&case.ctx),
                case.expected,
                "context case: {}",
                case.name
            );
        }

        // AGENT badge: shown only when user.agent_status == "consistently_an_agent" AND no "+N".
        let mut fixtures = crate::fixtures::load();
        let u_agent = UserId::from("U_HOMEROS");
        let u_bot = UserId::from("U_REGULAR_BOT");
        let u_human = UserId::from("U_HUMAN");
        let u_other = UserId::from("U_OTHER");
        fixtures.users_mut().push(User {
            id: u_agent.clone(),
            name: "homeros".into(),
            is_bot: true,
            agent_status: Some("consistently_an_agent".into()),
            ..Default::default()
        });
        fixtures.users_mut().push(User {
            id: u_bot.clone(),
            name: "azrepos".into(),
            is_bot: true,
            agent_status: Some("not_an_agent".into()),
            ..Default::default()
        });
        fixtures.users_mut().push(User {
            id: u_human.clone(),
            name: "human".into(),
            ..Default::default()
        });
        let agent_cases: &[(&str, ActivityKind, &UserId, Vec<UserId>, bool)] = &[
            (
                "AI agent mention shows AGENT badge",
                ActivityKind::Mention,
                &u_agent,
                vec![],
                true,
            ),
            (
                "AI agent thread with +1 hides AGENT badge (Homeros +1)",
                ActivityKind::Thread,
                &u_agent,
                vec![u_agent.clone(), u_other],
                false,
            ),
            (
                "non-agent bot omits AGENT badge",
                ActivityKind::Mention,
                &u_bot,
                vec![],
                false,
            ),
            (
                "human user omits AGENT badge",
                ActivityKind::Mention,
                &u_human,
                vec![],
                false,
            ),
        ];
        for (case, kind, actor, reply_users, expected_agent) in agent_cases {
            let row = from_remote(
                ActivityItem {
                    kind: *kind,
                    feed_ts: Ts::from(DAY_ONE),
                    key: format!("k-{case}"),
                    channel: ChannelId::from("C1"),
                    thread_ts: (*kind == ActivityKind::Thread).then(|| Ts::from(DAY_ONE)),
                    ts: Ts::from(DAY_ONE),
                    actor: Some((*actor).clone()),
                    message: Some(Message {
                        ts: Ts::from(DAY_ONE),
                        user: Some((*actor).clone()),
                        text: "hello".into(),
                        ..Default::default()
                    }),
                    reply_users: reply_users.clone(),
                    ..Default::default()
                },
                true,
                &fixtures,
            );
            assert_eq!(row.is_agent, *expected_agent, "agent case: {case}");
        }
    }

    #[gpui::test]
    fn filter_popover_escape_and_count_badge(cx: &mut gpui::TestAppContext) {
        let count_cases: &[(&str, ActivityTab, FilterBy, usize)] = &[
            (
                "All tab with no popover filters shows no badge (0)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy::default(),
                0,
            ),
            (
                "Mentions tab expands to Slack's 4 mention sub-filters -> (4)",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy::default(),
                4,
            ),
            (
                "Threads tab -> (1)",
                ActivityTab::Fixed(FixedTab::Threads),
                FilterBy::default(),
                1,
            ),
            (
                "DMs tab covers DMs + Apps -> (2)",
                ActivityTab::Fixed(FixedTab::Dms),
                FilterBy::default(),
                2,
            ),
            (
                "DMs tab narrowed to Apps only -> (1)",
                ActivityTab::Fixed(FixedTab::Dms),
                FilterBy {
                    apps: true,
                    ..Default::default()
                },
                1,
            ),
            (
                "Mentions tab + VIP popover filter -> (5)",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy {
                    vip: true,
                    ..Default::default()
                },
                5,
            ),
            (
                "All tab + Threads + VIP popover filters -> (2)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    threads: true,
                    vip: true,
                    ..Default::default()
                },
                2,
            ),
            (
                "Reactions view -> (1); Unreads / Section views -> (0)",
                ActivityTab::Added(AddedView::Reactions),
                FilterBy::default(),
                1,
            ),
            (
                "Unreads added view -> (0)",
                ActivityTab::Added(AddedView::Unreads),
                FilterBy::default(),
                0,
            ),
            (
                "Sidebar section view -> (0)",
                ActivityTab::Added(AddedView::Section {
                    id: "L1".into(),
                    name: "Checkout".into(),
                }),
                FilterBy::default(),
                0,
            ),
            (
                "Channels, Invitations, Reminders each count 1",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    channels: true,
                    invitations: true,
                    reminders: true,
                    ..Default::default()
                },
                3,
            ),
            (
                "Single mention sub-filter (@channel) on All tab -> (1)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_channel: true,
                    ..Default::default()
                },
                1,
            ),
            (
                "Two mention sub-filters on All tab -> (2)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    at_user: true,
                    keyword: true,
                    ..Default::default()
                },
                2,
            ),
            (
                "All four mention sub-filters on All tab -> (4)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy::default().with_all_mentions(),
                4,
            ),
            (
                "Mentions tab narrowed to single sub-filter (@channel) -> (1)",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy {
                    at_channel: true,
                    ..Default::default()
                },
                1,
            ),
            (
                "Mentions tab narrowed to @channel + VIP -> (2)",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy {
                    at_channel: true,
                    vip: true,
                    ..Default::default()
                },
                2,
            ),
            (
                "NotificationsFrom::PeopleOnly alone on All tab -> (1)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    notifications_from: NotificationsFrom::PeopleOnly,
                    ..Default::default()
                },
                1,
            ),
            (
                "NotificationsFrom::AppsOnly + Channels + Reminders -> (3)",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    channels: true,
                    reminders: true,
                    notifications_from: NotificationsFrom::AppsOnly,
                    ..Default::default()
                },
                3,
            ),
            (
                "Mentions tab + NotificationsFrom::PeopleOnly -> (5)",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy {
                    notifications_from: NotificationsFrom::PeopleOnly,
                    ..Default::default()
                },
                5,
            ),
            (
                "Threads tab + NotificationsFrom::AppsOnly -> (2)",
                ActivityTab::Fixed(FixedTab::Threads),
                FilterBy {
                    notifications_from: NotificationsFrom::AppsOnly,
                    ..Default::default()
                },
                2,
            ),
        ];
        for (case, tab, filters, expected) in count_cases {
            assert_eq!(
                active_filter_count(tab, filters),
                *expected,
                "count case: {case}"
            );
        }

        // Escape dismisses nested popovers innermost-first (Notifications from dropdown before the
        // enclosing Filter by popover), then "+" add-view popover, and returns false when none is
        // open.
        let fx = Arc::new(crate::fixtures::load());
        let feed = cx.update(|cx| ActivityFeed::new(fx, cx));
        feed.update(cx, |f, cx| {
            assert!(!f.dismiss_popover(cx));
            f.filter_popover_open = true;
            f.notifications_from_menu_open = true;
            assert!(f.dismiss_popover(cx));
            assert!(!f.notifications_from_menu_open);
            assert!(
                f.filter_popover_open,
                "first Escape must close only the nested Notifications from menu"
            );
            assert!(f.dismiss_popover(cx));
            assert!(!f.filter_popover_open);
            assert!(!f.dismiss_popover(cx));
            f.add_menu_open = true;
            assert!(f.dismiss_popover(cx));
            assert!(!f.add_menu_open);
        });
    }

    #[test]
    fn add_view_menu_section_emoji_and_open_icon() {
        let fixtures = crate::fixtures::load();
        let sections = SectionIndex::from_sections(&[
            ChannelSection {
                id: "L_STARS".into(),
                name: String::new(),
                kind: SectionKind::Stars,
                emoji: String::new(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_SQUADS".into(),
                name: "SQUADS / TEAMS".into(),
                kind: SectionKind::Standard,
                emoji: "man-woman-girl-boy".into(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_CHECKOUT".into(),
                name: "SQUAD CHECKOUT".into(),
                kind: SectionKind::Standard,
                emoji: "moneybag".into(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_OFFICE".into(),
                name: "OFFICE".into(),
                kind: SectionKind::Standard,
                emoji: "office".into(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_STATUS".into(),
                name: "STATUS".into(),
                kind: SectionKind::Standard,
                emoji: "anatomical_heart".into(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_PLAIN".into(),
                name: "NO EMOJI".into(),
                kind: SectionKind::Standard,
                emoji: String::new(),
                next_id: None,
                channel_ids: Vec::new(),
            },
            ChannelSection {
                id: "L_UNKNOWN".into(),
                name: "BAD EMOJI".into(),
                kind: SectionKind::Standard,
                emoji: "definitely_not_a_real_emoji_xyz".into(),
                next_id: None,
                channel_ids: Vec::new(),
            },
        ]);
        let cases: &[(&str, AddedView, ViewLeading<'_>)] = &[
            (
                "custom section with man-woman-girl-boy uses its emoji",
                AddedView::Section {
                    id: "L_SQUADS".into(),
                    name: "SQUADS / TEAMS".into(),
                },
                ViewLeading::Emoji("man-woman-girl-boy"),
            ),
            (
                "custom section with moneybag uses its emoji",
                AddedView::Section {
                    id: "L_CHECKOUT".into(),
                    name: "SQUAD CHECKOUT".into(),
                },
                ViewLeading::Emoji("moneybag"),
            ),
            (
                "custom section with office uses its emoji",
                AddedView::Section {
                    id: "L_OFFICE".into(),
                    name: "OFFICE".into(),
                },
                ViewLeading::Emoji("office"),
            ),
            (
                "custom section with anatomical_heart uses its emoji",
                AddedView::Section {
                    id: "L_STATUS".into(),
                    name: "STATUS".into(),
                },
                ViewLeading::Emoji("anatomical_heart"),
            ),
            (
                "section without emoji falls back to Folder icon",
                AddedView::Section {
                    id: "L_PLAIN".into(),
                    name: "NO EMOJI".into(),
                },
                ViewLeading::Icon(IconName::Folder),
            ),
            (
                "section with unknown emoji falls back to Folder icon",
                AddedView::Section {
                    id: "L_UNKNOWN".into(),
                    name: "BAD EMOJI".into(),
                },
                ViewLeading::Icon(IconName::Folder),
            ),
            (
                "Starred uses Star icon",
                AddedView::Starred,
                ViewLeading::Icon(IconName::Star),
            ),
            (
                "Unreads uses Inbox icon",
                AddedView::Unreads,
                ViewLeading::Icon(IconName::Inbox),
            ),
            (
                "Reactions uses smiley icon",
                AddedView::Reactions,
                ViewLeading::Icon(IconName::FaceSlightlySmiling),
            ),
        ];
        for (case, view, expected) in cases {
            assert_eq!(
                view_leading(view, &sections, &fixtures),
                *expected,
                "case: {case}"
            );
        }
        assert_eq!(add_view_button_icon(false), IconName::Plus);
        assert_eq!(add_view_button_icon(true), IconName::X);
    }

    #[test]
    fn activity_day_headers_and_stamps_by_age() {
        // Anchor: Thursday, December 17th, 2026 03:00:00 UTC (same wall clock as qa2 captures).
        let now_unix: i64 = 1_797_476_400; // 2026-12-17 03:00:00 UTC
        let now = LocalCivil::from_unix_with_offset(now_unix, 0);
        assert_eq!((now.year, now.month, now.day), (2026, 12, 17));
        assert_eq!(weekday_name(now.day_index), "Thursday");

        // 1. Wide full-month expansion (`expand_month_name` over `messages::activity_stamp`) +
        //    live relative stamps (`activity_row_stamp`).
        let month_cases: &[(&str, &str, &str)] = &[
            (
                "short December expands to full month",
                "Dec 9th",
                "December 9th",
            ),
            (
                "short November expands to full month",
                "Nov 23rd",
                "November 23rd",
            ),
            (
                "short December with year expands to full month",
                "Dec 9th, 2025",
                "December 9th, 2025",
            ),
            ("May is unchanged", "May 1st", "May 1st"),
            ("short January expands", "Jan 2nd", "January 2nd"),
            (
                "relative and weekday stamps unchanged",
                "Yesterday",
                "Yesterday",
            ),
            ("weekday unchanged", "Thursday", "Thursday"),
            ("clock unchanged", "8:17 PM", "8:17 PM"),
        ];
        for (case, input, expected) in month_cases {
            assert_eq!(
                expand_month_name((*input).to_owned()),
                *expected,
                "month expansion case: {case}"
            );
        }
        // Live `activity_row_stamp` emits full month for >= 8 days old and keeps recent labels.
        let live_now = now_secs();
        let live_stamp_cases: &[(&str, i64, bool)] = &[
            ("30s ago -> Just now", 30, false),
            ("19m ago -> 19 mins", 19 * 60, false),
            (
                "10 days ago uses full month (not 3-letter abbrev)",
                10 * 86_400,
                true,
            ),
            ("373 days ago uses full month + year", 373 * 86_400, true),
        ];
        for (case, elapsed, expect_full_month) in live_stamp_cases {
            let ts = Ts::from(format!("{}.000100", live_now - *elapsed).as_str());
            let stamp = activity_row_stamp(&ts, false);
            if *expect_full_month {
                let first_word = stamp.split(' ').next().unwrap_or("");
                assert!(
                    FULL_MONTHS.contains(&first_word),
                    "expected full month in '{stamp}' for case: {case}"
                );
            } else if *elapsed < 60 {
                assert_eq!(stamp, "Just now", "case: {case}");
            } else {
                assert_eq!(stamp, "19 mins", "case: {case}");
            }
        }

        // 2. Day header labels (`oYPq`) and list interleaving (`ActivityList ta`):
        //    no header above the first item; header inserted whenever local calendar day changes.
        let mk = |secs: i64| item(ActivityKind::Mention, &format!("{secs}.000100"), false);
        let items = vec![
            mk(now_unix - (6 * 3600 + 43 * 60)), // 0: Dec 16 20:17 (first item -> no header!)
            mk(now_unix - 10 * 3600),            // 1: Dec 16 17:00 (same day -> no header)
            mk(now_unix - 2 * 86_400),           // 2: Dec 15 -> "Tuesday, December 15th"
            mk(now_unix - 7 * 86_400),           // 3: Dec 10 -> "Thursday, December 10th"
            mk(now_unix - 8 * 86_400),           // 4: Dec 9  -> "Wednesday, December 9th"
            mk(now_unix - 373 * 86_400),         // 5: Dec 9, 2025 -> "December 9th, 2025"
        ];
        let visible: Vec<usize> = (0..items.len()).collect();
        let mut entries = Vec::new();
        let mut row_indices = Vec::new();
        build_visible_entries_with(
            &items,
            &visible,
            &now,
            |ts| ts.secs().map(|s| LocalCivil::from_unix_with_offset(s, 0)),
            &mut entries,
            &mut row_indices,
        );
        assert_eq!(
            entries,
            vec![
                VisibleEntry::Row(0),
                VisibleEntry::Row(1),
                VisibleEntry::DayHeader("Tuesday, December 15th".into()),
                VisibleEntry::Row(2),
                VisibleEntry::DayHeader("Thursday, December 10th".into()),
                VisibleEntry::Row(3),
                VisibleEntry::DayHeader("Wednesday, December 9th".into()),
                VisibleEntry::Row(4),
                VisibleEntry::DayHeader("December 9th, 2025".into()),
                VisibleEntry::Row(5),
            ]
        );
        assert_eq!(row_indices, vec![0, 1, 3, 5, 7, 9]);
        // When row 0 is Today and row 1 is Yesterday, the header reads "Yesterday".
        assert_eq!(
            activity_day_header_at(
                &LocalCivil::from_unix_with_offset(now_unix - 86_400, 0),
                &now
            ),
            "Yesterday"
        );
        assert_eq!(activity_day_header_at(&now, &now), "Today");
        // Year boundary: Slack checks the year before "Yesterday", so on Jan 1 the day before
        // reads "December 31st, 2026" and Dec 30 reads "December 30th, 2026".
        let jan1_unix: i64 = 1_798_761_600; // 2027-01-01 00:00:00 UTC
        let jan1 = LocalCivil::from_unix_with_offset(jan1_unix, 0);
        assert_eq!((jan1.year, jan1.month, jan1.day), (2027, 1, 1));
        assert_eq!(
            activity_day_header_at(
                &LocalCivil::from_unix_with_offset(jan1_unix - 86_400, 0),
                &jan1
            ),
            "December 31st, 2026"
        );
        assert_eq!(
            activity_day_header_at(
                &LocalCivil::from_unix_with_offset(jan1_unix - 2 * 86_400, 0),
                &jan1
            ),
            "December 30th, 2026"
        );
    }

    #[gpui::test]
    fn activity_order_tie_breaks_and_tab_scroll_reset(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut a = item(ActivityKind::Mention, "100.0", false);
        a.feed_ts = Ts::from("200.0");
        a.id = ItemId::new(
            Some("a-key".into()),
            ActivityKind::Mention,
            ChannelId::from("C1"),
            Ts::from("100.0"),
            Ts::from("200.0"),
            None,
            None,
            None,
        );
        let mut b = item(ActivityKind::Reaction, "150.0", false);
        b.feed_ts = Ts::from("200.0");
        b.id = ItemId::new(
            Some("b-key".into()),
            ActivityKind::Reaction,
            ChannelId::from("C1"),
            Ts::from("150.0"),
            Ts::from("200.0"),
            None,
            None,
            None,
        );
        let mut c = item(ActivityKind::Thread, "300.0", false);
        c.feed_ts = Ts::from("300.0");
        c.id = ItemId::new(
            Some("c-key".into()),
            ActivityKind::Thread,
            ChannelId::from("C1"),
            Ts::from("300.0"),
            Ts::from("300.0"),
            None,
            None,
            None,
        );
        let mut list = [b, c, a];
        list.sort_by(compare_activity_order);
        let keys: Vec<&str> = list
            .iter()
            .filter_map(|row| row.id.0.entry_key.as_deref())
            .collect();
        // Newest feed_ts first; ties break by ascending key (Slack `ReSP Y`).
        assert_eq!(keys, vec!["c-key", "a-key", "b-key"]);

        // Switching tabs resets virtualized list scroll anchor to top even when Mentions shares
        // at least 4 leading rows with All (so a non-resetting key diff would stay scrolled).
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let fx = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(600.), gpui::px(220.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let c1 = ChannelId::from("C0GEN");
        let mk = |key: &str, kind: ActivityKind, feed_ts: &str| ActivityItem {
            kind,
            unread: false,
            feed_ts: Ts::from(feed_ts),
            key: key.into(),
            channel: c1.clone(),
            thread_ts: None,
            ts: Ts::from(feed_ts),
            actor: Some(UserId::from("U0BOB")),
            reaction: None,
            count: 0,
            message: Some(Message {
                ts: Ts::from(feed_ts),
                user: Some(UserId::from("U0BOB")),
                text: format!("row {key}"),
                ..Default::default()
            }),
            reply_users: Vec::new(),
        };
        // 6 leading Mentions shared verbatim by All and Mentions, followed by 6 DMs so both
        // tabs overflow the 220px viewport.
        let mut rows: Vec<ActivityItem> = (1..=6)
            .rev()
            .map(|n| {
                mk(
                    &format!("m-{n:02}"),
                    ActivityKind::Mention,
                    &format!("17952002{n:02}.000100"),
                )
            })
            .collect();
        rows.extend((1..=6).rev().map(|n| {
            mk(
                &format!("d-{n:02}"),
                ActivityKind::Dm,
                &format!("17952001{n:02}.000100"),
            )
        }));
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: rows,
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
            feed.update(cx, |f, cx| {
                f.list.scroll_to(ListOffset {
                    item_ix: 4,
                    offset_in_item: px(20.),
                });
                cx.notify();
            });
            let _ = window.draw(cx);
            let before = feed.read(cx).list.logical_scroll_top();
            assert!(
                before.item_ix >= 3,
                "precondition: scroll_to must take effect on All before switching tabs, got {before:?}"
            );
            feed.update(cx, |f, cx| {
                f.select_tab(ActivityTab::Fixed(FixedTab::Mentions), cx);
            });
            let _ = window.draw(cx);
            assert_eq!(
                feed.read(cx).list.logical_scroll_top(),
                ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                },
                "switching to Mentions must reset scroll to top despite sharing 6 leading rows with All"
            );
        });
    }

    #[gpui::test]
    fn activity_scroll_prepend_deferred_snapshot_retry_footer_and_snippet_clamp(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        // 1. Snippet clamp: 1 line may wrap to 2; 2 lines clamp each line to 1 so line 1 cannot
        //    hide line 2 and its ellipsis under max_h(40px).
        assert_eq!(snippet_line_clamp(0), 2);
        assert_eq!(snippet_line_clamp(1), 2);
        assert_eq!(snippet_line_clamp(2), 1);

        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let ch = ChannelId::from("C0GEN");
        let u_bob = UserId::from("U0ACT_BOB");
        fx.channels.push(slackless_core::types::Conversation {
            id: ch.clone(),
            name: Some("initial-name".into()),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: u_bob.clone(),
            name: "bob".into(),
            profile: slackless_core::types::Profile {
                display_name: Some("Bob Old".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        let fx = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(600.), gpui::px(220.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let mk = |key: &str, feed_ts: &str| ActivityItem {
            kind: ActivityKind::Mention,
            unread: false,
            feed_ts: Ts::from(feed_ts),
            key: key.into(),
            channel: ch.clone(),
            thread_ts: None,
            ts: Ts::from(feed_ts),
            actor: Some(u_bob.clone()),
            reaction: None,
            count: 0,
            message: Some(Message {
                ts: Ts::from(feed_ts),
                user: Some(u_bob.clone()),
                text: format!("line1 {key}\nline2 {key}\nline3"),
                ..Default::default()
            }),
            reply_users: Vec::new(),
        };

        // 2. Page-one show_remote prepending one new row at the top shifts the scroll anchor by
        //    +1 while preserving the anchored row's identity and pixel offset.
        let initial_rows: Vec<ActivityItem> = (1..=10)
            .rev()
            .map(|n| mk(&format!("p-{n:02}"), &format!("17952001{n:02}.000100")))
            .collect();
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: initial_rows.clone(),
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
            feed.update(cx, |f, cx| {
                f.list.scroll_to(ListOffset {
                    item_ix: 4,
                    offset_in_item: px(15.),
                });
                cx.notify();
            });
            let _ = window.draw(cx);
            let before = feed.read(cx).list.logical_scroll_top();
            assert_eq!(before.item_ix, 4);
            let before_key = match feed.read(cx).visible_entries[before.item_ix] {
                VisibleEntry::Row(ix) => {
                    feed.read(cx).items[ix].entry.as_ref().unwrap().key.clone()
                }
                VisibleEntry::DayHeader(_) => panic!("expected row"),
            };
            let mut with_top = vec![mk("p-11", "1795200111.000100")];
            with_top.extend(initial_rows);
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: with_top,
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
            let after = feed.read(cx).list.logical_scroll_top();
            let after_key = match feed.read(cx).visible_entries[after.item_ix] {
                VisibleEntry::Row(ix) => {
                    feed.read(cx).items[ix].entry.as_ref().unwrap().key.clone()
                }
                VisibleEntry::DayHeader(_) => panic!("expected row"),
            };
            assert_eq!(after_key, before_key);
            assert_eq!(after.item_ix, before.item_ix + 1);
            assert_eq!(after.offset_in_item, before.offset_in_item);
        });

        // 3. Footer retry when request_next_page returns false (no cursor) must sync_list_footer
        //    so no empty footer slot remains in ListState.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                f.in_flight_cursor = Some("dead-cursor".into());
                f.next_cursor = None;
                f.show_more_error("dead-cursor", "network", cx);
                assert_eq!(
                    f.list.item_count(),
                    f.visible_entries.len() + 1,
                    "precondition: Failed footer slot present"
                );
                assert!(!f.retry_next_page(cx));
                assert_eq!(
                    f.list.item_count(),
                    f.visible_entries.len(),
                    "retry returning false must drop the empty footer slot via sync_list_footer"
                );
            });
        });

        // 4. Deferred snapshot refresh (hidden Activity): defer_fixtures marks dirty without
        //    updating rows; flushing via set_fixtures updates labels, author, agent flag, and
        //    reaction_body (mentions, channels, custom emoji) WITHOUT recomputing non-reaction
        //    snippet_lines.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                f.in_flight_cursor = Some("c_react".into());
                f.append_remote(
                    "c_react",
                    SlackFeed {
                        items: vec![ActivityItem {
                            kind: ActivityKind::Reaction,
                            unread: false,
                            feed_ts: Ts::from("1795200000.000100"),
                            key: "react-cont".into(),
                            channel: ch.clone(),
                            thread_ts: None,
                            ts: Ts::from("1795200000.000100"),
                            actor: Some(u_bob.clone()),
                            reaction: Some(slackless_core::api::ActivityReaction {
                                name: "shipit_alias".into(),
                                user: Some(u_bob.clone()),
                            }),
                            count: 1,
                            message: Some(Message {
                                ts: Ts::from("1795200000.000100"),
                                user: Some(UserId::from("U0ME")),
                                text: "ping <@U0LATE> in <#C0GEN>".into(),
                                ..Default::default()
                            }),
                            reply_users: Vec::new(),
                        }],
                        next_cursor: None,
                    },
                    cx,
                );
            });
        });
        let mut fx2 = crate::fixtures::load();
        fx2.sample = false;
        fx2.channels.push(slackless_core::types::Conversation {
            id: ch.clone(),
            name: Some("renamed-channel".into()),
            ..Default::default()
        });
        fx2.users_mut().push(User {
            id: u_bob.clone(),
            name: "bob".into(),
            is_bot: true,
            agent_status: Some("consistently_an_agent".into()),
            profile: slackless_core::types::Profile {
                display_name: Some("Bob New".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        fx2.users_mut().push(User {
            id: UserId::from("U0LATE"),
            name: "late-user".into(),
            profile: slackless_core::types::Profile {
                display_name: Some("Late User".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        fx2.custom_emoji_aliases
            .insert("shipit_alias".into(), "rocket".into());
        let fx2 = Arc::new(fx2);
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                let react_ix = f
                    .items
                    .iter()
                    .position(|it| it.kind == ActivityKind::Reaction)
                    .expect("appended reaction row");
                let before_react = f.items[react_ix]
                    .reaction_body
                    .as_deref()
                    .expect("reaction_body")
                    .to_owned();
                assert_eq!(
                    before_react, "Reacted :shipit_alias: to: ping @U0LATE in #initial-name",
                    "precondition: before fx2 reaction_body has raw emoji alias, unresolved user id, and old channel name"
                );
                // Plant a sentinel on snippet_lines of the non-reaction row to prove snapshot
                // refresh does NOT re-run non-reaction rich-text/snippet derivation.
                f.items[0].snippet_lines = vec![SharedString::from("SENTINEL_KEEP")];
                f.defer_fixtures(fx2.clone(), cx);
                assert!(f.fixtures_dirty, "defer_fixtures must mark dirty");
                assert_eq!(
                    f.items[0].author_line.as_ref(),
                    "Bob Old",
                    "defer_fixtures must not refresh rows while Activity is hidden"
                );
                assert_eq!(
                    f.items[react_ix].reaction_body.as_deref(),
                    Some(before_react.as_str()),
                    "defer_fixtures must not recompute reaction_body while hidden"
                );
                // Now Activity is shown: set_fixtures flushes the dirty snapshot even though
                // `shares_data` is already true (same Arc).
                f.set_fixtures(fx2.clone(), cx);
                assert!(!f.fixtures_dirty);
                assert_eq!(f.items[0].author_line.as_ref(), "Bob New");
                assert!(f.items[0].is_agent);
                assert!(matches!(
                    &f.items[0].context,
                    RowContext::Mention { label, .. } if label.contains("renamed-channel")
                ));
                assert_eq!(
                    f.items[0].snippet_lines,
                    vec![SharedString::from("SENTINEL_KEEP")],
                    "snapshot refresh must not re-walk rich text or reallocate non-reaction snippets"
                );
                let after_react = f.items[react_ix]
                    .reaction_body
                    .as_deref()
                    .expect("recomputed reaction_body");
                assert_eq!(
                    after_react, "Reacted 🚀 to: ping @Late User in #renamed-channel",
                    "snapshot refresh must recompute reaction_body with arrived mentions, channels, and custom emoji"
                );
            });
        });
    }

    #[gpui::test]
    fn activity_auto_fill_wheel_step_paging_and_keyless_dedupe(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let fx = Arc::new(fx);

        let load_more_cursors = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let cursors_sub = load_more_cursors.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(600.), gpui::px(420.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| {
                    if let ActivityEvent::LoadMore { cursor } = event {
                        cursors_sub.borrow_mut().push(cursor.clone());
                    }
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let c1 = ChannelId::from("C0GEN");
        let mk = |key: &str, kind: ActivityKind, feed_ts: &str, ts: &str| ActivityItem {
            kind,
            unread: false,
            feed_ts: Ts::from(feed_ts),
            key: key.into(),
            channel: c1.clone(),
            thread_ts: None,
            ts: Ts::from(ts),
            actor: Some(UserId::from("U0BOB")),
            reaction: None,
            count: 0,
            message: Some(Message {
                ts: Ts::from(ts),
                user: Some(UserId::from("U0BOB")),
                text: format!("msg {feed_ts}"),
                ..Default::default()
            }),
            reply_users: Vec::new(),
        };

        // 1. Item F: show_remote dedupes page one consistently with append_remote, and keyless
        //    rows with distinct feed_ts do NOT collide while exact keyless duplicates DO dedupe.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            mk("dup-key", ActivityKind::Dm, "1795200010.000100", "1795200010.000100"),
                            mk("dup-key", ActivityKind::Dm, "1795200010.000100", "1795200010.000100"),
                            mk("", ActivityKind::Reaction, "1795200009.000100", "1795200001.000100"),
                            mk("", ActivityKind::Reaction, "1795200009.000100", "1795200001.000100"),
                            // Same ts/channel/kind/actor but DIFFERENT feed_ts -> distinct entry!
                            mk("", ActivityKind::Reaction, "1795200008.000100", "1795200001.000100"),
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
                assert_eq!(
                    f.items.len(),
                    3,
                    "page one must dedupe duplicate keyed and identical keyless rows while keeping distinct keyless feed_ts"
                );
            });
        });

        // 2. Item D: sparse filtered tab (Mentions with 1 match -> does not overflow 420px window)
        //    auto-loads at most 3 continuation pages per tab session, then stops; switching tabs
        //    resets the auto-fill budget.
        let mut p1: Vec<ActivityItem> = (1..=10)
            .rev()
            .map(|n| {
                mk(
                    &format!("dm-{n:02}"),
                    ActivityKind::Dm,
                    &format!("17952001{n:02}.000100"),
                    &format!("17952001{n:02}.000100"),
                )
            })
            .collect();
        p1.push(mk(
            "m-01",
            ActivityKind::Mention,
            "1795200100.000100",
            "1795200100.000100",
        ));

        load_more_cursors.borrow_mut().clear();
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: p1,
                        next_cursor: Some("af-1".into()),
                    },
                    cx,
                );
                f.select_tab(ActivityTab::Fixed(FixedTab::Mentions), cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        // Feed 3 sparse continuation pages (no mentions in any of them): auto-fill fires for
        // af-1, af-2, af-3 and STOPS before af-4 (cap = 3 per tab session).
        let auto_fill_steps: &[(&str, &str, &str, &[&str])] = &[
            (
                "auto-fill page 1 landed -> requests af-2",
                "af-1",
                "af-2",
                &["af-2"],
            ),
            (
                "auto-fill page 2 landed -> requests af-3",
                "af-2",
                "af-3",
                &["af-3"],
            ),
            (
                "auto-fill page 3 landed -> cap of 3 reached, stops before af-4",
                "af-3",
                "af-4",
                &[],
            ),
        ];
        assert_eq!(
            *load_more_cursors.borrow(),
            vec!["af-1".to_owned()],
            "non-overflowing Mentions tab must auto-request first continuation page"
        );
        for (case, landing_cursor, next_cursor, expected_next) in auto_fill_steps {
            load_more_cursors.borrow_mut().clear();
            vcx.update(|window, cx| {
                feed.update(cx, |f, cx| {
                    f.append_remote(
                        landing_cursor,
                        SlackFeed {
                            items: vec![mk(
                                &format!("dm-{landing_cursor}"),
                                ActivityKind::Dm,
                                "1795200050.000100",
                                "1795200050.000100",
                            )],
                            next_cursor: Some((*next_cursor).into()),
                        },
                        cx,
                    );
                });
                let _ = window.draw(cx);
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
            let emitted: Vec<String> = load_more_cursors.borrow().clone();
            let expected: Vec<String> = expected_next.iter().map(|s| (*s).to_owned()).collect();
            assert_eq!(emitted, expected, "auto-fill case: {case}");
        }

        // 3. Item E (wheel trigger): after auto-fill hits its cap of 3 on the short Mentions tab,
        //    an explicit downward wheel gesture over the list still requests `af-4` once.
        load_more_cursors.borrow_mut().clear();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_event(gpui::ScrollEvent {
            position: gpui::point(px(300.), px(260.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-60.))),
            ..Default::default()
        });
        vcx.run_until_parked();
        assert_eq!(
            *load_more_cursors.borrow(),
            vec!["af-4".to_owned()],
            "downward wheel gesture on a short list must request the next page"
        );

        // Land af-4 with cursor "kb-next", then switch to All (14 overflowing rows) and test
        // Item E (keyboard step paging): stepping forward into the last NEAR_END_ROWS emits LoadMore.
        load_more_cursors.borrow_mut().clear();
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.append_remote(
                    "af-4",
                    SlackFeed {
                        items: vec![mk(
                            "dm-af4",
                            ActivityKind::Dm,
                            "1795200040.000100",
                            "1795200040.000100",
                        )],
                        next_cursor: Some("kb-next".into()),
                    },
                    cx,
                );
                f.select_tab(ActivityTab::Fixed(FixedTab::All), cx);
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert!(
            load_more_cursors.borrow().is_empty(),
            "overflowing All tab at scroll top must not auto-fill"
        );

        // Step forward across rows: stays silent while far from the end, emits "kb-next" once
        // selection enters the last NEAR_END_ROWS.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                let total = f.visible_cache.len();
                assert!(total > NEAR_END_ROWS + 2);
                for step_ix in 0..(total - NEAR_END_ROWS) {
                    f.step(true, cx);
                    assert_eq!(f.selected, Some(step_ix));
                }
            });
        });
        vcx.run_until_parked();
        assert!(
            load_more_cursors.borrow().is_empty(),
            "stepping before the last NEAR_END_ROWS must not trigger LoadMore"
        );
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                f.step(true, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            *load_more_cursors.borrow(),
            vec!["kb-next".to_owned()],
            "stepping into the last NEAR_END_ROWS must emit LoadMore"
        );
    }

    #[gpui::test]
    fn bulk_select_all_options_mark_read_clear_and_banner(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U0ALICE");
        let bob = UserId::from("U0BOB");
        let c1 = ChannelId::from("C0GEN");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: bob.clone(),
            name: "bob".into(),
            ..Default::default()
        });
        let fx = Arc::new(fx);

        type MarkLog = Vec<(Vec<String>, bool)>;
        let marks: std::rc::Rc<std::cell::RefCell<MarkLog>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let archives: std::rc::Rc<std::cell::RefCell<Vec<Vec<String>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let opens: std::rc::Rc<std::cell::RefCell<Vec<Ts>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let load_more_cursors: std::rc::Rc<std::cell::RefCell<Vec<String>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let marks_sub = marks.clone();
        let archives_sub = archives.clone();
        let opens_sub = opens.clone();
        let load_more_sub = load_more_cursors.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(600.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| match event {
                    ActivityEvent::Mark { entries, read } => {
                        marks_sub
                            .borrow_mut()
                            .push((entries.iter().map(|e| e.key.clone()).collect(), *read));
                    }
                    ActivityEvent::Archive { entries } => {
                        archives_sub
                            .borrow_mut()
                            .push(entries.iter().map(|e| e.key.clone()).collect());
                    }
                    ActivityEvent::Open { ts, .. } => {
                        opens_sub.borrow_mut().push(ts.clone());
                    }
                    ActivityEvent::LoadMore { cursor } => {
                        load_more_sub.borrow_mut().push(cursor.clone());
                    }
                    _ => {}
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let mk = |key: &str,
                  kind: ActivityKind,
                  unread: bool,
                  feed_ts: &str,
                  actor: &UserId,
                  text: &str| ActivityItem {
            kind,
            unread,
            feed_ts: Ts::from(feed_ts),
            key: key.into(),
            channel: c1.clone(),
            thread_ts: (kind == ActivityKind::Thread).then(|| Ts::from(feed_ts)),
            ts: Ts::from(feed_ts),
            actor: Some(actor.clone()),
            reaction: None,
            count: 0,
            message: Some(Message {
                ts: Ts::from(feed_ts),
                user: Some(actor.clone()),
                text: text.into(),
                ..Default::default()
            }),
            reply_users: Vec::new(),
        };

        // 0. Empty view: toggle_select_all is a no-op and does not enter bulk mode.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                assert!(f.visible_cache.is_empty());
                f.toggle_select_all(cx);
                assert!(
                    !f.bulk_mode,
                    "toggle_select_all on empty view must be a no-op"
                );
            });
        });

        // Load 3 page-1 items (2 unread, 1 read) + 1 appended page-2 unread item.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            mk(
                                "k-1",
                                ActivityKind::Mention,
                                true,
                                "1795200040.000100",
                                &alice,
                                "First mention",
                            ),
                            mk(
                                "k-2",
                                ActivityKind::Dm,
                                false,
                                "1795200030.000100",
                                &bob,
                                "Second dm read",
                            ),
                            mk(
                                "k-3",
                                ActivityKind::Thread,
                                true,
                                "1795200020.000100",
                                &alice,
                                "Third thread",
                            ),
                        ],
                        next_cursor: Some("page-2".into()),
                    },
                    cx,
                );
                assert!(f.request_next_page(cx));
                f.append_remote(
                    "page-2",
                    SlackFeed {
                        items: vec![mk(
                            "k-4",
                            ActivityKind::Mention,
                            true,
                            "1795200010.000100",
                            &bob,
                            "Older mention page two",
                        )],
                        next_cursor: Some("page-3".into()),
                    },
                    cx,
                );
                assert_eq!(f.items.len(), 4);
                // Only page-1 unreads (k-1, k-3) count toward unread_count.
                assert_eq!(f.unread_count(), 2);
                assert_eq!(f.items[0].select_label.as_ref(), "Select alice");
            });
            let _ = window.draw(cx);
        });
        load_more_cursors.borrow_mut().clear();

        // Normal toolbar shows Unreads & Filter, hides bulk buttons & banner.
        assert!(vcx.debug_bounds("activity-unreads").is_some());
        assert!(vcx.debug_bounds("activity-filter-btn").is_some());
        assert!(vcx.debug_bounds("activity-bulk-mark-read").is_none());
        assert!(vcx.debug_bounds("activity-bulk-clear").is_none());
        assert!(vcx.debug_bounds("activity-bulk-banner").is_none());
        assert!(vcx.debug_bounds("activity-row-select-0").is_none());

        // 1. Clicking Select all checkbox enters bulk mode, selects every visible row,
        //    and swaps toolbar controls for "Mark Selected as Read" / "Clear Selected".
        let select_all_pt = vcx
            .debug_bounds("activity-select-all")
            .expect("select-all checkbox bounds")
            .center();
        vcx.simulate_click(select_all_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.bulk_mode);
            assert_eq!(f.selected_visible_count(), 4);
            assert!(f.all_visible_selected());
        });
        assert!(vcx.debug_bounds("activity-bulk-mark-read").is_some());
        assert!(vcx.debug_bounds("activity-bulk-clear").is_some());
        assert!(vcx.debug_bounds("activity-bulk-banner").is_some());
        assert!(vcx.debug_bounds("activity-unreads").is_none());
        assert!(vcx.debug_bounds("activity-filter-btn").is_none());
        assert!(vcx.debug_bounds("activity-row-select-0").is_some());

        // 2. Clicking Select all again when all visible rows are selected clears selection
        //    and leaves bulk mode.
        let select_all_pt = vcx
            .debug_bounds("activity-select-all")
            .expect("select-all checkbox bounds")
            .center();
        vcx.simulate_click(select_all_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.bulk_mode);
            assert!(f.bulk_selected.is_empty());
        });
        assert!(vcx.debug_bounds("activity-unreads").is_some());
        assert!(vcx.debug_bounds("activity-bulk-banner").is_none());

        // 3. "Select options" chevron menu: test Select reads, Select unreads, Custom select,
        //    and Select all via real clicks on the chevron + menu items.
        let click_select_option = |vcx: &mut gpui_kit::VisualTestContext,
                                   option_id: &'static str| {
            let chevron_pt = vcx
                .debug_bounds("activity-select-options")
                .expect("select options button")
                .center();
            vcx.simulate_click(chevron_pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let opt_pt = vcx
                .debug_bounds(option_id)
                .expect("select options menu item")
                .center();
            vcx.simulate_click(opt_pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        click_select_option(&mut vcx, "activity-select-reads-option");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.bulk_mode);
            assert_eq!(f.selected_visible_count(), 1);
            assert!(f.bulk_selected.contains(&f.items[1].id));
        });

        click_select_option(&mut vcx, "activity-select-unreads-option");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.bulk_mode);
            assert_eq!(f.selected_visible_count(), 3);
            assert!(!f.bulk_selected.contains(&f.items[1].id));
            assert!(f.bulk_selected.contains(&f.items[0].id));
            assert!(f.bulk_selected.contains(&f.items[2].id));
            assert!(f.bulk_selected.contains(&f.items[3].id));
        });

        click_select_option(&mut vcx, "activity-select-custom-option");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.bulk_mode);
            assert_eq!(f.selected_visible_count(), 0);
        });

        // 4. Per-row checkbox toggles selection WITHOUT opening the row.
        let row0_cb = vcx
            .debug_bounds("activity-row-select-0")
            .expect("row 0 checkbox")
            .center();
        vcx.simulate_click(row0_cb, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            opens.borrow().is_empty(),
            "clicking per-row checkbox must not emit ActivityEvent::Open"
        );
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.selected_visible_count(), 1);
            assert!(f.bulk_selected.contains(&f.items[0].id));
        });

        // 4b. Selection retention across a page-one refresh: after regular Select all,
        //     show_remote with the same 4 items plus a 5th new item keeps the old 4 selected,
        //     leaves the new item unselected, and stays in bulk mode.
        click_select_option(&mut vcx, "activity-select-all-option");
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                assert!(f.bulk_mode);
                assert!(!f.select_all_in_view);
                assert_eq!(f.selected_visible_count(), 4);
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            mk(
                                "k-new",
                                ActivityKind::Dm,
                                true,
                                "1795200050.000100",
                                &bob,
                                "Brand new arrival",
                            ),
                            mk(
                                "k-1",
                                ActivityKind::Mention,
                                true,
                                "1795200040.000100",
                                &alice,
                                "First mention",
                            ),
                            mk(
                                "k-2",
                                ActivityKind::Dm,
                                false,
                                "1795200030.000100",
                                &bob,
                                "Second dm read",
                            ),
                            mk(
                                "k-3",
                                ActivityKind::Thread,
                                true,
                                "1795200020.000100",
                                &alice,
                                "Third thread",
                            ),
                            mk(
                                "k-4",
                                ActivityKind::Mention,
                                true,
                                "1795200010.000100",
                                &bob,
                                "Older mention page two",
                            ),
                        ],
                        next_cursor: Some("page-3".into()),
                    },
                    cx,
                );
                assert!(f.bulk_mode, "page-one refresh must keep bulk_mode active");
                assert_eq!(f.items.len(), 5);
                assert_eq!(f.selected_visible_count(), 4);
                assert!(
                    !f.bulk_selected.contains(&f.items[0].id),
                    "newly landed row k-new must not be selected after regular Select all"
                );
                for item in &f.items[1..] {
                    assert!(
                        f.bulk_selected.contains(&item.id),
                        "previously selected item {:?} must remain selected after refresh",
                        item.id.0.entry_key
                    );
                }
                // Restore original 4-row feed (3 page-1 + 1 page-2) for the remaining assertions.
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            mk(
                                "k-1",
                                ActivityKind::Mention,
                                true,
                                "1795200040.000100",
                                &alice,
                                "First mention",
                            ),
                            mk(
                                "k-2",
                                ActivityKind::Dm,
                                false,
                                "1795200030.000100",
                                &bob,
                                "Second dm read",
                            ),
                            mk(
                                "k-3",
                                ActivityKind::Thread,
                                true,
                                "1795200020.000100",
                                &alice,
                                "Third thread",
                            ),
                        ],
                        next_cursor: Some("page-2".into()),
                    },
                    cx,
                );
                assert!(f.request_next_page(cx));
                f.append_remote(
                    "page-2",
                    SlackFeed {
                        items: vec![mk(
                            "k-4",
                            ActivityKind::Mention,
                            true,
                            "1795200010.000100",
                            &bob,
                            "Older mention page two",
                        )],
                        next_cursor: Some("page-3".into()),
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        load_more_cursors.borrow_mut().clear();

        // 5. Banner copy parts and "Select everything in <Tab>" link widens selection to
        //    auto-select newly landed rows from append_remote while bulk mode lasts.
        assert_eq!(
            bulk_selection_banner_parts(0, "All"),
            (
                "0 items selected on page.".to_owned(),
                "Select everything in All".to_owned(),
            )
        );
        assert_eq!(
            bulk_selection_banner_parts(1, "Mentions"),
            (
                "1 item selected on page.".to_owned(),
                "Select everything in Mentions".to_owned(),
            )
        );
        assert_eq!(
            bulk_selection_banner_parts(4, "Threads"),
            (
                "4 items selected on page.".to_owned(),
                "Select everything in Threads".to_owned(),
            )
        );
        let select_everything_pt = vcx
            .debug_bounds("activity-bulk-select-everything")
            .expect("select everything link")
            .center();
        vcx.simulate_click(select_everything_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                assert!(f.select_all_in_view);
                assert_eq!(f.selected_visible_count(), 4);
                assert!(f.all_visible_selected());
                // Append another page while select_all_in_view is active: the newly landed row
                // must be auto-selected too. (Auto-fill may already have put page-3 in flight.)
                if f.in_flight_cursor.as_deref() != Some("page-3") {
                    assert!(f.request_next_page(cx));
                }
                f.append_remote(
                    "page-3",
                    SlackFeed {
                        items: vec![mk(
                            "k-5",
                            ActivityKind::Dm,
                            false,
                            "1795200005.000100",
                            &alice,
                            "Auto-selected page three item",
                        )],
                        next_cursor: None,
                    },
                    cx,
                );
                assert_eq!(f.items.len(), 5);
                assert_eq!(f.selected_visible_count(), 5);
                assert!(f.bulk_selected.contains(&f.items[4].id));
            });
            let _ = window.draw(cx);
        });
        load_more_cursors.borrow_mut().clear();

        // 6. Mark Selected as Read: emits ONE ActivityEvent::Mark { read: true } with ONLY the
        //    unread selected rows (k-1, k-3, k-4), flips them to read locally, adjusts unread_count
        //    only for page-1 rows (2 -> 0), clears selection, and leaves bulk mode.
        let mark_btn_pt = vcx
            .debug_bounds("activity-bulk-mark-read")
            .expect("mark selected as read button")
            .center();
        vcx.simulate_click(mark_btn_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(
            *marks.borrow(),
            vec![(
                vec!["k-1".to_owned(), "k-3".to_owned(), "k-4".to_owned()],
                true
            )],
            "Mark Selected as Read must emit one Mark(read: true) event for selected unread entries"
        );
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.bulk_mode);
            assert!(!f.select_all_in_view);
            assert!(f.bulk_selected.is_empty());
            assert_eq!(f.unread_count(), 0);
            assert!(f.items.iter().all(|item| !item.unread));
        });

        // 7. Re-mark k-1 unread, enter bulk mode via Select all on Mentions tab (k-1 and k-4),
        //    and click Clear Selected: emits ONE ActivityEvent::Archive with [k-1, k-4], removes
        //    them from items, decrements unread_count for removed unread page-1 row k-1 (1 -> 0),
        //    and leaves bulk mode.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.toggle_read(0, cx);
                assert_eq!(f.unread_count(), 1);
                f.select_tab(ActivityTab::Fixed(FixedTab::Mentions), cx);
                assert_eq!(f.visible_cache.len(), 2);
            });
            let _ = window.draw(cx);
        });
        click_select_option(&mut vcx, "activity-select-all-option");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.bulk_mode);
            assert_eq!(f.selected_visible_count(), 2);
        });
        let clear_btn_pt = vcx
            .debug_bounds("activity-bulk-clear")
            .expect("clear selected button")
            .center();
        vcx.simulate_click(clear_btn_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert_eq!(
            *archives.borrow(),
            vec![vec!["k-1".to_owned(), "k-4".to_owned()]],
            "Clear Selected must emit one Archive event with the selected entries"
        );
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.bulk_mode);
            assert!(f.bulk_selected.is_empty());
            assert_eq!(f.unread_count(), 0);
            assert_eq!(f.items.len(), 3);
            let remaining_keys: Vec<&str> = f
                .items
                .iter()
                .filter_map(|item| item.id.0.entry_key.as_deref())
                .collect();
            assert_eq!(remaining_keys, vec!["k-2", "k-3", "k-5"]);
        });

        // 8. Clear Selected removing the last loaded items when next_cursor is present triggers
        //    request_next_page so the feed does not stay stuck empty.
        load_more_cursors.borrow_mut().clear();
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.select_tab(ActivityTab::Fixed(FixedTab::All), cx);
                f.next_cursor = Some("page-4".into());
                f.more_load = MoreLoad::Idle;
                f.in_flight_cursor = None;
                f.apply_bulk_select(BulkSelectAction::All, cx);
                f.clear_selected(cx);
                assert!(f.items.is_empty());
            });
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            *load_more_cursors.borrow(),
            vec!["page-4".to_owned()],
            "clearing all loaded items when next_cursor exists must request the next page"
        );
    }

    #[gpui::test]
    fn toolbar_search_filter_clear_tab_persistence_and_escape(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U99_ALICE");
        let bob = UserId::from("U99_BOB");
        let c_eng = ChannelId::from("C99_ENG");
        let c_ops = ChannelId::from("C99_OPS");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: bob.clone(),
            name: "bob".into(),
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng-checkout".into()),
            is_channel: true,
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_ops.clone(),
            name: Some("ops-alerts".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(600.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: Ts::from("1795200030.000100"),
                                key: "m-checkout".into(),
                                channel: c_eng.clone(),
                                thread_ts: None,
                                ts: Ts::from("1795200030.000100"),
                                actor: Some(alice.clone()),
                                message: Some(Message {
                                    ts: Ts::from("1795200030.000100"),
                                    user: Some(alice.clone()),
                                    text: "Please review Deploy Pipeline".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Thread,
                                unread: true,
                                feed_ts: Ts::from("1795200020.000100"),
                                key: "t-alerts".into(),
                                channel: c_ops.clone(),
                                thread_ts: Some(Ts::from("1795200020.000100")),
                                ts: Ts::from("1795200020.000100"),
                                actor: Some(bob.clone()),
                                message: Some(Message {
                                    ts: Ts::from("1795200020.000100"),
                                    user: Some(bob.clone()),
                                    text: "Database latency spike".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        // Initially Search button is visible and inline field is closed.
        assert!(vcx.debug_bounds("activity-search-btn").is_some());
        assert!(vcx.debug_bounds("activity-search-field").is_none());

        // 1. Clicking Search opens the inline filter field and focuses it.
        let search_btn_pt = vcx
            .debug_bounds("activity-search-btn")
            .expect("search button")
            .center();
        vcx.simulate_click(search_btn_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(f.search_open);
            assert!(f.is_search_focused(window, cx));
        });
        assert!(vcx.debug_bounds("activity-search-btn").is_none());
        assert!(vcx.debug_bounds("activity-search-field").is_some());

        // 2. Live typing via keystrokes filters case-insensitively over body text without
        //    affecting active_filter_count or unread_count.
        vcx.simulate_keystrokes("d e p l o y");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert_eq!(f.search_query, "deploy");
            assert_eq!(f.visible_cache, vec![0]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 0);
            assert_eq!(f.unread_count(), 2);
        });

        let type_query = |vcx: &mut gpui_kit::VisualTestContext, query: &str| {
            vcx.update(|window, cx| {
                feed.update(cx, |f, cx| {
                    f.set_search_query(query.to_owned(), cx);
                });
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        };

        // Match by body text (case-insensitive)
        type_query(&mut vcx, "DEPLOY PIPELINE");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.visible_cache, vec![0]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 0);
            assert_eq!(f.unread_count(), 2);
        });

        // Match by author_line
        type_query(&mut vcx, "BOB");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.visible_cache, vec![1]);
        });

        // Match by channel/context label
        type_query(&mut vcx, "ENG-CHECKOUT");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.visible_cache, vec![0]);
        });

        // 3. Query and open field persist across tab switches, while leaving bulk mode.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.apply_bulk_select(BulkSelectAction::All, cx);
                assert!(f.bulk_mode);
                f.select_tab(ActivityTab::Fixed(FixedTab::Threads), cx);
                assert!(!f.bulk_mode, "switching tabs must leave bulk mode");
                assert!(f.search_open, "switching tabs must keep search field open");
                assert_eq!(f.search_query, "ENG-CHECKOUT");
                // Threads tab only has ops-alerts, so "ENG-CHECKOUT" filters it to 0 rows.
                assert!(f.visible_cache.is_empty());
                f.select_tab(ActivityTab::Fixed(FixedTab::All), cx);
                assert_eq!(f.visible_cache, vec![0]);
            });
            let _ = window.draw(cx);
        });

        // 4. Clear X button empties text while keeping field open and focused.
        let clear_pt = vcx
            .debug_bounds("activity-search-clear")
            .expect("search clear button")
            .center();
        vcx.simulate_click(clear_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(f.search_open, "Clear X must keep search field open");
            assert!(f.search_query.is_empty());
            assert!(
                f.is_search_focused(window, cx),
                "Clear X must keep search field focused"
            );
            assert_eq!(f.visible_cache, vec![0, 1]);
        });

        // 5. Escape while search field is open closes it, clears query, and restores Search button.
        type_query(&mut vcx, "latency");
        vcx.update(|_, cx| {
            assert_eq!(feed.read(cx).visible_cache, vec![1]);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(!f.search_open, "Escape must close the search field");
            assert!(f.search_query.is_empty(), "Escape must clear search query");
            assert_eq!(f.visible_cache, vec![0, 1]);
        });
        assert!(vcx.debug_bounds("activity-search-btn").is_some());
        assert!(vcx.debug_bounds("activity-search-field").is_none());

        // 6. Bulk + focused-search Escape precedence: enter bulk mode, open & focus search,
        //    first Escape closes search while keeping bulk mode active; set_search_query exits
        //    bulk mode; Escape with popover open in bulk mode dismisses popover then exits bulk.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.apply_bulk_select(BulkSelectAction::All, cx);
                f.open_search(window, cx);
                assert!(f.bulk_mode);
                assert!(f.search_open);
                assert!(f.is_search_focused(window, cx));
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                !f.search_open && f.bulk_mode,
                "Escape while focused in search during bulk mode must close search and keep bulk mode"
            );
        });

        // set_search_query must exit bulk mode and clear selection.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                assert!(f.bulk_mode);
                f.set_search_query("alice".to_owned(), cx);
                assert!(!f.bulk_mode, "set_search_query must exit bulk mode");
                assert!(f.bulk_selected.is_empty());
                f.set_search_query(String::new(), cx);
            });
        });

        // Escape in bulk-select mode dismisses open select menu first, then exits bulk mode.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.apply_bulk_select(BulkSelectAction::All, cx);
                f.select_menu_open = true;
                f.focus.focus(window, cx);
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(!f.select_menu_open, "first Escape dismisses open popover");
            assert!(f.bulk_mode, "popover dismissal leaves bulk mode active");
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(!f.bulk_mode, "Escape in bulk mode must exit bulk mode");
            assert!(f.bulk_selected.is_empty());
        });
    }

    #[gpui::test]
    fn filter_popover_controls_subfilters_dropdown_reset_and_close(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U98_ALICE");
        let agent = UserId::from("U98_AGENT");
        let c_eng = ChannelId::from("C98_ENG");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: agent.clone(),
            name: "helper-agent".into(),
            agent_status: Some("consistently_an_agent".into()),
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let mk = |kind, key: &str, actor: &UserId, ts: &str| ActivityItem {
            kind,
            unread: true,
            feed_ts: Ts::from(ts),
            key: key.into(),
            channel: c_eng.clone(),
            thread_ts: (kind == ActivityKind::Thread).then(|| Ts::from(ts)),
            ts: Ts::from(ts),
            actor: Some(actor.clone()),
            message: Some(Message {
                ts: Ts::from(ts),
                user: Some(actor.clone()),
                text: key.into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            mk(ActivityKind::Dm, "dm-1", &alice, "1795200080.000100"), // 0: DM
                            mk(
                                ActivityKind::App,
                                "bot_dm_bundle-1",
                                &alice,
                                "1795200070.000100",
                            ), // 1: App
                            mk(
                                ActivityKind::Channel,
                                "channel-1",
                                &alice,
                                "1795200060.000100",
                            ), // 2: Channel
                            mk(
                                ActivityKind::Mention,
                                "at_user-1",
                                &alice,
                                "1795200050.000100",
                            ), // 3: at_user
                            mk(
                                ActivityKind::Mention,
                                "at_channel-1",
                                &alice,
                                "1795200040.000100",
                            ), // 4: at_channel
                            mk(
                                ActivityKind::Mention,
                                "at_everyone-1",
                                &alice,
                                "1795200030.000100",
                            ), // 5: at_everyone
                            mk(
                                ActivityKind::Mention,
                                "at_user_group-1",
                                &alice,
                                "1795200020.000100",
                            ), // 6: at_user_group
                            mk(
                                ActivityKind::Mention,
                                "keyword-1",
                                &alice,
                                "1795200010.000100",
                            ), // 7: keyword
                            mk(
                                ActivityKind::Thread,
                                "thread_v2-agent",
                                &agent,
                                "1795200005.000100",
                            ), // 8: agent thread
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let click_id = |vcx: &mut gpui_kit::VisualTestContext, id: &'static str| {
            let pt = vcx
                .debug_bounds(id)
                .unwrap_or_else(|| panic!("expected debug_bounds for {id}"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        // Initially no Reset link in toolbar.
        assert!(vcx.debug_bounds("activity-filter-reset").is_none());

        // 1. Open Filter by popover: close X button and Notifications from dropdown are present.
        click_id(&mut vcx, "activity-filter-btn");
        assert!(vcx.debug_bounds("activity-filter-popover").is_some());
        assert!(vcx.debug_bounds("activity-filter-close").is_some());
        assert!(
            vcx.debug_bounds("activity-filter-notifications-from")
                .is_some()
        );

        // 1b. Clicking the row label area (outside the checkbox square) toggles the filter flag.
        click_id(&mut vcx, "activity-filter-dms-row");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(
                f.filters.dms,
                "clicking the DMs row must toggle filters.dms on"
            );
            assert_eq!(f.visible_cache, vec![0]);
        });
        click_id(&mut vcx, "activity-filter-dms-row");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(
                !f.filters.dms,
                "clicking the DMs row again must toggle filters.dms off"
            );
            assert_eq!(f.visible_cache, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
        });

        // 2. Channels checkbox filters to Channel row only and shows Reset in toolbar.
        click_id(&mut vcx, "activity-filter-channels");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filters.channels);
            assert_eq!(f.visible_cache, vec![2]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });
        assert!(vcx.debug_bounds("activity-filter-reset").is_some());

        // 3. Uncheck Channels, check Invitations -> empty list; switch to Reminders -> empty list.
        click_id(&mut vcx, "activity-filter-channels");
        click_id(&mut vcx, "activity-filter-invitations");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filters.invitations);
            assert!(f.visible_cache.is_empty());
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });
        click_id(&mut vcx, "activity-filter-invitations");
        click_id(&mut vcx, "activity-filter-reminders");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filters.reminders);
            assert!(f.visible_cache.is_empty());
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });
        click_id(&mut vcx, "activity-filter-reminders");

        // 4. Mentions chevron expands/collapses the 4 sub-filters.
        assert!(
            vcx.debug_bounds("activity-filter-mention-at-user")
                .is_none()
        );
        click_id(&mut vcx, "activity-filter-mentions-toggle");
        assert!(
            vcx.debug_bounds("activity-filter-mention-at-user")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-filter-mention-at-channel")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-filter-mention-at-user-group")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-filter-mention-keyword")
                .is_some()
        );

        // Check @channel sub-filter alone -> partial state, admits at_channel + at_everyone, count 1.
        click_id(&mut vcx, "activity-filter-mention-at-channel");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filters.partial_mentions());
            assert!(!f.filters.all_mentions());
            assert_eq!(f.visible_cache, vec![4, 5]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });

        // Clicking parent Mentions while partial checks all 4 sub-filters (count 4, all mentions).
        click_id(&mut vcx, "activity-filter-mentions");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filters.all_mentions());
            assert!(!f.filters.partial_mentions());
            assert_eq!(f.visible_cache, vec![3, 4, 5, 6, 7]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 4);
        });

        // Clicking parent Mentions again clears all 4 sub-filters.
        click_id(&mut vcx, "activity-filter-mentions");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.filters.any_mentions());
            assert_eq!(f.visible_cache, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
        });

        // Collapse mention sub-filters again.
        click_id(&mut vcx, "activity-filter-mentions-toggle");
        assert!(
            vcx.debug_bounds("activity-filter-mention-at-user")
                .is_none()
        );

        // 5. "Notifications from" dropdown: 3 options, current value updates, filters App & agent.
        click_id(&mut vcx, "activity-filter-notifications-from");
        assert!(
            vcx.debug_bounds("activity-filter-notifications-from-menu")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-filter-notifications-from-everyone")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-filter-notifications-from-people")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-filter-notifications-from-apps")
                .is_some()
        );

        click_id(&mut vcx, "activity-filter-notifications-from-people");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.notifications_from_menu_open);
            assert_eq!(f.filters.notifications_from, NotificationsFrom::PeopleOnly);
            assert_eq!(f.filters.notifications_from.label(), "People only");
            // Excludes App (1) and agent Thread (8).
            assert_eq!(f.visible_cache, vec![0, 2, 3, 4, 5, 6, 7]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });

        click_id(&mut vcx, "activity-filter-notifications-from");
        click_id(&mut vcx, "activity-filter-notifications-from-apps");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.filters.notifications_from, NotificationsFrom::AppsOnly);
            assert_eq!(f.filters.notifications_from.label(), "Apps and agents only");
            // Only App (1) and agent Thread (8).
            assert_eq!(f.visible_cache, vec![1, 8]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });

        // 6. Close X button closes the popover while keeping active filters intact.
        click_id(&mut vcx, "activity-filter-close");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.filter_popover_open);
            assert_eq!(f.filters.notifications_from, NotificationsFrom::AppsOnly);
            assert_eq!(f.visible_cache, vec![1, 8]);
        });
        assert!(vcx.debug_bounds("activity-filter-popover").is_none());
        assert!(vcx.debug_bounds("activity-filter-reset").is_some());

        // 7. Toolbar "Reset" link clears all filters back to FilterBy::default() and hides Reset.
        click_id(&mut vcx, "activity-filter-reset");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.filters, FilterBy::default());
            assert_eq!(
                f.filters.notifications_from.label(),
                "People, apps, and agents"
            );
            assert_eq!(f.visible_cache, vec![0, 1, 2, 3, 4, 5, 6, 7, 8]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 0);
        });
        assert!(vcx.debug_bounds("activity-filter-reset").is_none());

        // 8. Nested Escape closes the innermost popover first: first Escape closes only the
        //    Notifications from dropdown while keeping Filter by open; second Escape closes Filter by.
        click_id(&mut vcx, "activity-filter-btn");
        click_id(&mut vcx, "activity-filter-notifications-from");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filter_popover_open);
            assert!(f.notifications_from_menu_open);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                !f.notifications_from_menu_open,
                "first Escape must close the nested Notifications from dropdown"
            );
            assert!(
                f.filter_popover_open,
                "first Escape must keep the outer Filter by popover open"
            );
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                !f.filter_popover_open,
                "second Escape must close the Filter by popover"
            );
            assert!(!f.notifications_from_menu_open);
        });

        // 9. Close X button closes both the nested dropdown and the Filter by popover at once.
        click_id(&mut vcx, "activity-filter-btn");
        click_id(&mut vcx, "activity-filter-notifications-from");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filter_popover_open && f.notifications_from_menu_open);
        });
        click_id(&mut vcx, "activity-filter-close");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(
                !f.filter_popover_open && !f.notifications_from_menu_open,
                "close X must dismiss both the popover and its open dropdown"
            );
        });
    }

    #[test]
    fn custom_view_model_enablement_name_limits_and_serde_roundtrip() {
        let dm_only = FilterBy {
            dms: true,
            ..FilterBy::default()
        };
        let dm_and_apps = FilterBy {
            dms: true,
            apps: true,
            ..FilterBy::default()
        };
        let custom_filters = FilterBy {
            dms: true,
            at_channel: true,
            vip: true,
            notifications_from: NotificationsFrom::PeopleOnly,
            ..FilterBy::default()
        };
        let custom_view = AddedView::Custom {
            id: "cv-1".into(),
            name: "VIP DMs".into(),
            filters: custom_filters.clone(),
        };

        // 1. "Create Custom View" enablement across fixed and added tabs.
        let enable_cases: &[(&str, ActivityTab, FilterBy, bool)] = &[
            (
                "All tab default -> disabled",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy::default(),
                false,
            ),
            (
                "All tab + DMs -> enabled",
                ActivityTab::Fixed(FixedTab::All),
                dm_only.clone(),
                true,
            ),
            (
                "All tab + NotificationsFrom::PeopleOnly -> enabled",
                ActivityTab::Fixed(FixedTab::All),
                FilterBy {
                    notifications_from: NotificationsFrom::PeopleOnly,
                    ..FilterBy::default()
                },
                true,
            ),
            (
                "DMs tab default -> disabled",
                ActivityTab::Fixed(FixedTab::Dms),
                FilterBy::default(),
                false,
            ),
            (
                "DMs tab matching default (dms+apps) -> disabled",
                ActivityTab::Fixed(FixedTab::Dms),
                dm_and_apps.clone(),
                false,
            ),
            (
                "DMs tab narrowed to dms only -> enabled",
                ActivityTab::Fixed(FixedTab::Dms),
                dm_only.clone(),
                true,
            ),
            (
                "Mentions tab default -> disabled",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy::default(),
                false,
            ),
            (
                "Mentions tab all mentions -> disabled",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy::default().with_all_mentions(),
                false,
            ),
            (
                "Mentions tab narrowed to @channel -> enabled",
                ActivityTab::Fixed(FixedTab::Mentions),
                FilterBy {
                    at_channel: true,
                    ..FilterBy::default()
                },
                true,
            ),
            (
                "Threads tab default -> disabled",
                ActivityTab::Fixed(FixedTab::Threads),
                FilterBy::default(),
                false,
            ),
            (
                "Threads tab + VIP -> enabled",
                ActivityTab::Fixed(FixedTab::Threads),
                FilterBy {
                    vip: true,
                    ..FilterBy::default()
                },
                true,
            ),
            (
                "Reactions added tab default -> disabled",
                ActivityTab::Added(AddedView::Reactions),
                FilterBy::default(),
                false,
            ),
            (
                "Reactions added tab + DMs -> enabled",
                ActivityTab::Added(AddedView::Reactions),
                dm_only.clone(),
                true,
            ),
            (
                "Custom tab with its own saved filters -> disabled",
                ActivityTab::Added(custom_view.clone()),
                custom_filters.clone(),
                false,
            ),
            (
                "Custom tab with modified filters -> enabled",
                ActivityTab::Added(custom_view.clone()),
                FilterBy {
                    threads: true,
                    ..custom_filters.clone()
                },
                true,
            ),
        ];
        for (name, tab, filters, expected) in enable_cases {
            assert_eq!(
                can_create_custom_view(tab, filters),
                *expected,
                "case: {name}"
            );
        }

        // 2. Custom view metadata helpers & active filter count.
        let sections = SectionIndex::default();
        assert_eq!(custom_view.label(&sections), "VIP DMs");
        assert_eq!(custom_view.tab_id(), "activity-tab-custom-cv-1");
        assert_eq!(custom_view.icon(), IconName::SlidersHorizontal);
        assert!(custom_view.same_view(&AddedView::Custom {
            id: "cv-1".into(),
            name: "Renamed".into(),
            filters: FilterBy::default(),
        }));
        assert!(!custom_view.same_view(&AddedView::Custom {
            id: "cv-2".into(),
            name: "VIP DMs".into(),
            filters: custom_filters.clone(),
        }));
        assert_eq!(
            active_filter_count(&ActivityTab::Added(custom_view.clone()), &custom_filters),
            4
        );

        // 3. Name clamping (80-char ASCII + Unicode + newlines).
        assert_eq!(CUSTOM_VIEW_NAME_DEFAULT.chars().count(), 8);
        let long_ascii = "a".repeat(95);
        let clamped_ascii = clamp_custom_view_name(&long_ascii);
        assert_eq!(clamped_ascii.chars().count(), 80);
        let long_unicode = "🚀".repeat(85);
        let clamped_unicode = clamp_custom_view_name(&long_unicode);
        assert_eq!(clamped_unicode.chars().count(), 80);
        assert_eq!(clamp_custom_view_name("Line 1\nLine 2"), "Line 1 Line 2");

        // 4. Serde round-trip + backward/forward compatibility + malformed skip.
        let encoded = serde_json::to_string(&[AddedView::Reactions, custom_view.clone()])
            .expect("serialize added views");
        let decoded = decode_added_views(&encoded).expect("decode added views");
        assert_eq!(decoded, vec![AddedView::Reactions, custom_view.clone()]);

        let mixed = r#"[
            {"kind":"custom","id":"min","name":"Minimal"},
            {"kind":"custom","id":"partial","name":"Partial","filters":{"dms":true,"unknown_future_flag":true}},
            {"kind":"custom","name":"Missing id"},
            {"kind":"custom","id":"no-name"},
            {"kind":"unreads"}
        ]"#;
        let decoded_mixed = decode_added_views(mixed).expect("decode mixed views");
        assert_eq!(
            decoded_mixed,
            vec![
                AddedView::Custom {
                    id: "min".into(),
                    name: "Minimal".into(),
                    filters: FilterBy::default(),
                },
                AddedView::Custom {
                    id: "partial".into(),
                    name: "Partial".into(),
                    filters: dm_only,
                },
                AddedView::Unreads,
            ]
        );
    }

    #[gpui::test]
    fn custom_view_dialog_save_cancel_add_menu_tab_filters_and_escape(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U99_ALICE");
        let bob = UserId::from("U99_BOB");
        let c_eng = ChannelId::from("C99_ENG");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: bob.clone(),
            name: "bob".into(),
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let views_changed_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let views_changed_sub = views_changed_count.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| {
                    if matches!(event, ActivityEvent::ViewsChanged) {
                        views_changed_sub.set(views_changed_sub.get() + 1);
                    }
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let mk = |kind, key: &str, actor: &UserId, ts: &str| ActivityItem {
            kind,
            unread: true,
            feed_ts: Ts::from(ts),
            key: key.into(),
            channel: c_eng.clone(),
            thread_ts: (kind == ActivityKind::Thread).then(|| Ts::from(ts)),
            ts: Ts::from(ts),
            actor: Some(actor.clone()),
            message: Some(Message {
                ts: Ts::from(ts),
                user: Some(actor.clone()),
                text: key.into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.set_vip_users("alice".into(), cx);
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            mk(ActivityKind::Dm, "dm-alice", &alice, "1795300040.000100"), // 0: VIP DM
                            mk(ActivityKind::Dm, "dm-bob", &bob, "1795300030.000100"), // 1: non-VIP DM
                            mk(
                                ActivityKind::Mention,
                                "at_user-alice",
                                &alice,
                                "1795300020.000100",
                            ), // 2: VIP Mention
                            mk(
                                ActivityKind::Thread,
                                "thread_v2-bob",
                                &bob,
                                "1795300010.000100",
                            ), // 3: non-VIP Thread
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let click_id = |vcx: &mut gpui_kit::VisualTestContext, id: &'static str| {
            let pt = vcx
                .debug_bounds(id)
                .unwrap_or_else(|| panic!("expected debug_bounds for {id}"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        let type_input = |vcx: &mut gpui_kit::VisualTestContext, text: &str| {
            vcx.simulate_input(text);
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        let select_all_dialog_input = |vcx: &mut gpui_kit::VisualTestContext| {
            vcx.update(|window, cx| {
                let input = feed
                    .read(cx)
                    .custom_view_name_input
                    .clone()
                    .expect("custom_view_name_input");
                input.update(cx, |state, cx| {
                    state.select_all(window, cx);
                    state.focus(window, cx);
                });
            });
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        // 1. Open Filter by popover on All tab: "Create Custom View" is disabled on default state.
        click_id(&mut vcx, "activity-filter-btn");
        assert!(
            vcx.debug_bounds("activity-filter-create-custom-view")
                .is_some(),
            "Create Custom View button must render at the bottom of the Filter by popover"
        );
        click_id(&mut vcx, "activity-filter-create-custom-view");
        vcx.update(|_, cx| {
            assert!(
                !feed.read(cx).custom_view_dialog_open,
                "disabled Create Custom View must not open the dialog on default filters"
            );
        });

        // 2. Check DMs + VIP: enables "Create Custom View"; clicking opens "Save this view" dialog
        //    with "New view" prefilled and fully selected so typing replaces it cleanly.
        click_id(&mut vcx, "activity-filter-dms");
        click_id(&mut vcx, "activity-filter-vip");
        click_id(&mut vcx, "activity-filter-create-custom-view");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.custom_view_dialog_open);
            assert!(f.filter_popover_open);
            assert_eq!(f.custom_view_name, "New view");
            let input = f.custom_view_name_input.as_ref().expect("input");
            assert_eq!(input.read(cx).value(), "New view");
            assert_eq!(
                input.read(cx).selected_range(),
                0..CUSTOM_VIEW_NAME_DEFAULT.len(),
                "prefilled 'New view' must be selected so typing replaces it instead of prepending"
            );
        });
        assert!(vcx.debug_bounds("activity-custom-view-dialog").is_some());
        assert!(
            vcx.debug_bounds("activity-custom-view-dialog-title")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-custom-view-dialog-subtitle")
                .is_some()
        );
        assert!(vcx.debug_bounds("activity-custom-view-smiley").is_some());
        assert!(vcx.debug_bounds("activity-custom-view-counter").is_some());
        assert!(vcx.debug_bounds("activity-custom-view-cancel").is_some());
        assert!(vcx.debug_bounds("activity-custom-view-save").is_some());
        assert!(vcx.debug_bounds("activity-custom-view-close").is_some());

        // 3. Escape closes the dialog first, leaving Filter by open; second Escape closes Filter by.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                !f.custom_view_dialog_open,
                "first Escape must close the Save this view dialog"
            );
            assert!(
                f.filter_popover_open,
                "first Escape must leave the Filter by popover open"
            );
            assert!(f.added_views().is_empty());
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                !feed.read(cx).filter_popover_open,
                "second Escape must close the Filter by popover"
            );
        });

        // 4. Cancel, X, and backdrop click all close the dialog without creating a custom view.
        click_id(&mut vcx, "activity-filter-btn");
        click_id(&mut vcx, "activity-filter-create-custom-view");
        click_id(&mut vcx, "activity-custom-view-cancel");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.custom_view_dialog_open);
            assert!(f.added_views().is_empty());
        });
        assert_eq!(views_changed_count.get(), 0);

        click_id(&mut vcx, "activity-filter-create-custom-view");
        click_id(&mut vcx, "activity-custom-view-close");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.custom_view_dialog_open);
            assert!(f.added_views().is_empty());
        });
        assert_eq!(views_changed_count.get(), 0);

        click_id(&mut vcx, "activity-filter-create-custom-view");
        let backdrop_bounds = vcx
            .debug_bounds("activity-custom-view-dialog-backdrop")
            .expect("backdrop bounds");
        let backdrop_corner = gpui::point(
            backdrop_bounds.origin.x + gpui::px(8.),
            backdrop_bounds.origin.y + gpui::px(8.),
        );
        vcx.simulate_click(backdrop_corner, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                !f.custom_view_dialog_open,
                "clicking outside the dialog card on the backdrop must close the dialog"
            );
            assert!(f.added_views().is_empty());
        });
        assert_eq!(views_changed_count.get(), 0);

        // 5. Real typing replaces "New view"; whitespace-only names cannot be saved (click or Enter);
        //    typing past 80 chars clamps to 80 and keeps the caret at the end (no front-teleport).
        click_id(&mut vcx, "activity-filter-create-custom-view");
        type_input(&mut vcx, "   ");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(
                f.custom_view_name, "   ",
                "typing into selected 'New view' must replace it rather than prepending"
            );
        });
        click_id(&mut vcx, "activity-custom-view-save");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                f.custom_view_dialog_open,
                "whitespace-only name must keep the dialog open on Save and Enter"
            );
            assert!(f.added_views().is_empty());
        });
        assert_eq!(views_changed_count.get(), 0);

        select_all_dialog_input(&mut vcx);
        let seventy_nine = "a".repeat(79);
        type_input(&mut vcx, &seventy_nine);
        type_input(&mut vcx, "b");
        let expected_80 = format!("{seventy_nine}b");
        // Type past the 80-char limit one char at a time: caret must stay at 80..80 and extra
        // chars must not be inserted at the front.
        type_input(&mut vcx, "Z");
        type_input(&mut vcx, "W");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.custom_view_name, expected_80);
            assert_eq!(f.custom_view_name.chars().count(), 80);
            let input = f.custom_view_name_input.as_ref().expect("input").read(cx);
            assert_eq!(input.value(), expected_80);
            assert_eq!(
                input.selected_range(),
                80..80,
                "80-char clamp must keep the caret at the end, not teleport it to 0..0"
            );
        });

        // 6. Save creates custom tab with entered name + current filters, selects it, emits
        //    ViewsChanged, closes dialog & filter popover, and persists through ACTIVITY_VIEWS.
        select_all_dialog_input(&mut vcx);
        type_input(&mut vcx, "  VIP DMs  ");
        click_id(&mut vcx, "activity-custom-view-save");
        let saved_view = vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.custom_view_dialog_open);
            assert!(!f.filter_popover_open);
            assert_eq!(f.added_views().len(), 1);
            let saved = f.added_views()[0].clone();
            let expected_filters = FilterBy {
                dms: true,
                vip: true,
                ..FilterBy::default()
            };
            match &saved {
                AddedView::Custom { id, name, filters } => {
                    assert!(!id.is_empty());
                    assert_eq!(name, "VIP DMs");
                    assert_eq!(*filters, expected_filters);
                }
                other => panic!("expected AddedView::Custom, got {other:?}"),
            }
            assert_eq!(f.active_tab, ActivityTab::Added(saved.clone()));
            assert_eq!(f.filters, expected_filters);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 2);
            assert_eq!(f.visible_cache, vec![0]);
            saved
        });
        assert_eq!(views_changed_count.get(), 1);

        // Round-trip persistence via ACTIVITY_VIEWS + restore_added_views.
        let mut local = std::collections::HashMap::new();
        local.insert(
            crate::bridge::ACTIVITY_VIEWS.name().to_owned(),
            serde_json::to_string(std::slice::from_ref(&saved_view)).expect("encode custom view"),
        );
        let decoded = crate::bridge::ACTIVITY_VIEWS
            .read(&local)
            .expect("decode ACTIVITY_VIEWS");
        assert_eq!(decoded, vec![saved_view.clone()]);

        // 7. Leaving a Custom tab restores pre-custom filters without leaking (both on select_tab
        //    and on remove_view); selecting a Custom tab reapplies its saved filters and count.
        let click_custom_view = AddedView::Custom {
            id: "vip".into(),
            name: "VIP Click".into(),
            filters: FilterBy {
                dms: true,
                vip: true,
                ..FilterBy::default()
            },
        };
        let threads_only = FilterBy {
            threads: true,
            ..FilterBy::default()
        };
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                // Leaving the newly created Custom tab for All restores FilterBy::default() directly.
                f.select_tab(ActivityTab::Fixed(FixedTab::All), cx);
                assert_eq!(
                    f.filters,
                    FilterBy::default(),
                    "leaving a newly created custom tab must not leak its filters onto All"
                );
                assert_eq!(f.visible_cache, vec![0, 1, 2, 3]);
                assert_eq!(active_filter_count(&f.active_tab, &f.filters), 0);

                // Re-restore from decoded payload + a static-id custom view so we can click its tab.
                let mut restored = decoded.clone();
                restored.push(click_custom_view.clone());
                f.restore_added_views(restored, cx);

                // Set a non-default filter on All, enter Custom tab, then leave -> pre-custom filter
                // must be preserved and restored rather than leaked or dropped.
                f.set_filters(threads_only.clone(), cx);
                assert_eq!(f.visible_cache, vec![3]);
                f.select_tab(ActivityTab::Added(saved_view.clone()), cx);
                assert_eq!(f.active_tab, ActivityTab::Added(saved_view.clone()));
                assert_eq!(
                    f.filters,
                    FilterBy {
                        dms: true,
                        vip: true,
                        ..FilterBy::default()
                    }
                );
                assert_eq!(active_filter_count(&f.active_tab, &f.filters), 2);
                assert_eq!(f.visible_cache, vec![0]);

                f.select_tab(ActivityTab::Fixed(FixedTab::All), cx);
                assert_eq!(
                    f.filters, threads_only,
                    "leaving a custom tab must restore the pre-custom filters"
                );
                assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
                assert_eq!(f.visible_cache, vec![3]);
            });
            let _ = window.draw(cx);
        });
        click_id(&mut vcx, "activity-tab-custom-vip");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.active_tab, ActivityTab::Added(click_custom_view.clone()));
            assert_eq!(
                f.filters,
                FilterBy {
                    dms: true,
                    vip: true,
                    ..FilterBy::default()
                }
            );
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 2);
            assert_eq!(f.visible_cache, vec![0]);
        });

        // Removing the active custom view falls back to All and restores pre-custom filters.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.remove_view(&click_custom_view, cx);
                assert_eq!(f.active_tab, ActivityTab::Fixed(FixedTab::All));
                assert_eq!(
                    f.filters, threads_only,
                    "removing an active custom tab must restore pre-custom filters"
                );
                assert_eq!(f.visible_cache, vec![3]);
                f.set_filters(FilterBy::default(), cx);
            });
            let _ = window.draw(cx);
        });

        // 8. "+" menu's "+ Create a custom view" opens the dialog (even when all default
        //    suggestions have already been added), and pressing Enter submits directly.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.add_view(AddedView::Unreads, cx);
                f.add_view(AddedView::Reactions, cx);
                f.select_tab(ActivityTab::Fixed(FixedTab::All), cx);
            });
            let _ = window.draw(cx);
        });
        let views_before_enter = views_changed_count.get();
        click_id(&mut vcx, "activity-add-view");
        assert!(vcx.debug_bounds("activity-add-view-popover").is_some());
        assert!(
            vcx.debug_bounds("activity-add-create-custom-view")
                .is_some(),
            "+ menu must always show + Create a custom view"
        );
        click_id(&mut vcx, "activity-add-create-custom-view");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.add_menu_open);
            assert!(f.custom_view_dialog_open);
            assert_eq!(f.custom_view_name, "New view");
        });
        type_input(&mut vcx, "Enter Saved");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(
                !f.custom_view_dialog_open,
                "pressing Enter in the single-line name input must save and close the dialog"
            );
            assert!(matches!(
                &f.active_tab,
                ActivityTab::Added(AddedView::Custom { name, filters, .. })
                    if name == "Enter Saved" && *filters == FilterBy::default()
            ));
        });
        assert_eq!(views_changed_count.get(), views_before_enter + 1);

        // 9. Saving from built-in filtered tabs (DMs, Mentions, Threads) folds their effective
        //    filters into the saved custom view.
        let tab_fold_cases: &[(FixedTab, &str, FilterBy, usize)] = &[
            (
                FixedTab::Dms,
                "VIP DMs Fold",
                FilterBy {
                    dms: true,
                    apps: true,
                    vip: true,
                    ..FilterBy::default()
                },
                3,
            ),
            (
                FixedTab::Mentions,
                "VIP Mentions Fold",
                FilterBy {
                    vip: true,
                    ..FilterBy::default().with_all_mentions()
                },
                5,
            ),
            (
                FixedTab::Threads,
                "VIP Threads Fold",
                FilterBy {
                    threads: true,
                    vip: true,
                    ..FilterBy::default()
                },
                2,
            ),
        ];
        for (fixed_tab, view_name, expected_filters, expected_count) in tab_fold_cases {
            vcx.update(|window, cx| {
                feed.update(cx, |f, cx| {
                    f.select_tab(ActivityTab::Fixed(*fixed_tab), cx);
                    f.set_filters(
                        FilterBy {
                            vip: true,
                            ..FilterBy::default()
                        },
                        cx,
                    );
                });
                let _ = window.draw(cx);
            });
            click_id(&mut vcx, "activity-filter-btn");
            click_id(&mut vcx, "activity-filter-create-custom-view");
            type_input(&mut vcx, view_name);
            vcx.simulate_keystrokes("enter");
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                let f = feed.read(cx);
                assert!(!f.custom_view_dialog_open);
                assert_eq!(f.filters, *expected_filters, "tab {fixed_tab:?} fold");
                assert_eq!(
                    active_filter_count(&f.active_tab, &f.filters),
                    *expected_count,
                    "tab {fixed_tab:?} count"
                );
                assert!(matches!(
                    &f.active_tab,
                    ActivityTab::Added(AddedView::Custom { name, filters, .. })
                        if name == view_name && filters == expected_filters
                ));
            });
        }

        // 10. clear_for_workspace resets open dialog, input entity, subscription, name, and
        //     pre-custom filter state.
        click_id(&mut vcx, "activity-add-view");
        click_id(&mut vcx, "activity-add-create-custom-view");
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                assert!(f.custom_view_dialog_open);
                assert!(f.custom_view_name_input.is_some());
                assert!(f._custom_view_name_subscription.is_some());
                f.clear_for_workspace(Arc::new(crate::fixtures::load()), cx);
                assert!(!f.custom_view_dialog_open);
                assert!(f.custom_view_name_input.is_none());
                assert!(f._custom_view_name_subscription.is_none());
                assert!(f.custom_view_name.is_empty());
                assert!(f.pre_custom_filters.is_none());
            });
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn activity_rows_span_the_full_list_width(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U97_ALICE");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        let c_eng = ChannelId::from("C97_ENG");
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![ActivityItem {
                            kind: ActivityKind::Mention,
                            unread: true,
                            feed_ts: Ts::from("1795200080.000100"),
                            key: "at_user-1".into(),
                            channel: c_eng.clone(),
                            ts: Ts::from("1795200080.000100"),
                            actor: Some(alice.clone()),
                            message: Some(Message {
                                ts: Ts::from("1795200080.000100"),
                                user: Some(alice.clone()),
                                text: "hello".into(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let bounds = vcx
            .debug_bounds("activity-row-0")
            .expect("row 0 must be laid out");
        assert!(
            bounds.size.width >= gpui::px(700.),
            "an Activity row must span the list width, not shrink to its content: {:?}",
            bounds.size.width
        );
    }

    #[test]
    fn additional_filters_count_enablement_serde_and_server_only_visibility() {
        let ch_a = ChannelId::from("C_ADD_A");
        let ch_b = ChannelId::from("C_ADD_B");
        let sec_eng = "L_ADD_ENG".to_owned();

        let cleared_only = FilterBy {
            cleared: true,
            ..FilterBy::default()
        };
        let channel_only = FilterBy {
            specific_target: Some(SpecificTarget::Channel { id: ch_a.clone() }),
            ..FilterBy::default()
        };
        let section_only = FilterBy {
            specific_target: Some(SpecificTarget::Section {
                id: sec_eng.clone(),
            }),
            ..FilterBy::default()
        };
        let combined = FilterBy {
            vip: true,
            cleared: true,
            specific_target: Some(SpecificTarget::Channel { id: ch_a.clone() }),
            ..FilterBy::default()
        };

        // 1. active_filter_count & is_active & feed_filter mapping.
        assert!(cleared_only.is_active());
        assert!(channel_only.is_active());
        assert!(section_only.is_active());
        assert_eq!(
            active_filter_count(&ActivityTab::Fixed(FixedTab::All), &cleared_only),
            1
        );
        assert_eq!(
            active_filter_count(&ActivityTab::Fixed(FixedTab::All), &channel_only),
            1
        );
        assert_eq!(
            active_filter_count(&ActivityTab::Fixed(FixedTab::All), &section_only),
            1
        );
        assert_eq!(
            active_filter_count(&ActivityTab::Fixed(FixedTab::All), &combined),
            3
        );
        assert_eq!(
            active_filter_count(&ActivityTab::Fixed(FixedTab::Threads), &combined),
            4
        );
        assert_eq!(
            cleared_only.feed_filter(),
            ActivityFeedFilter {
                archive_only: true,
                channel_ids: Vec::new(),
                channel_section_ids: Vec::new(),
            }
        );
        assert_eq!(
            channel_only.feed_filter(),
            ActivityFeedFilter {
                archive_only: false,
                channel_ids: vec![ch_a.clone()],
                channel_section_ids: Vec::new(),
            }
        );
        assert_eq!(
            section_only.feed_filter(),
            ActivityFeedFilter {
                archive_only: false,
                channel_ids: Vec::new(),
                channel_section_ids: vec![sec_eng.clone()],
            }
        );
        assert_eq!(
            combined.feed_filter(),
            ActivityFeedFilter {
                archive_only: true,
                channel_ids: vec![ch_a.clone()],
                channel_section_ids: Vec::new(),
            }
        );

        // 2. can_create_custom_view enablement for cleared & specific_target.
        assert!(can_create_custom_view(
            &ActivityTab::Fixed(FixedTab::All),
            &cleared_only
        ));
        assert!(can_create_custom_view(
            &ActivityTab::Fixed(FixedTab::All),
            &channel_only
        ));
        assert!(can_create_custom_view(
            &ActivityTab::Fixed(FixedTab::All),
            &section_only
        ));
        let saved_channel_view = AddedView::Custom {
            id: "cv-ch".into(),
            name: "Channel Cleared".into(),
            filters: combined.clone(),
        };
        assert!(!can_create_custom_view(
            &ActivityTab::Added(saved_channel_view.clone()),
            &combined
        ));
        assert!(can_create_custom_view(
            &ActivityTab::Added(saved_channel_view.clone()),
            &FilterBy {
                specific_target: Some(SpecificTarget::Channel { id: ch_b.clone() }),
                ..combined.clone()
            }
        ));

        // 3. AddedView::Custom serde round-trip with cleared + channel/section targets + legacy compat.
        let saved_section_view = AddedView::Custom {
            id: "cv-sec".into(),
            name: "Section View".into(),
            filters: section_only.clone(),
        };
        let encoded =
            serde_json::to_string(&[saved_channel_view.clone(), saved_section_view.clone()])
                .expect("serialize custom views");
        let decoded = decode_added_views(&encoded).expect("decode custom views");
        assert_eq!(decoded, vec![saved_channel_view, saved_section_view]);

        let legacy_json = r#"[{"kind":"custom","id":"old","name":"Old","filters":{"vip":true}}]"#;
        let legacy_decoded = decode_added_views(legacy_json).expect("decode legacy custom view");
        assert_eq!(
            legacy_decoded,
            vec![AddedView::Custom {
                id: "old".into(),
                name: "Old".into(),
                filters: FilterBy {
                    vip: true,
                    cleared: false,
                    specific_target: None,
                    ..FilterBy::default()
                },
            }]
        );

        // 4. Server-side only: visible_into must NOT filter out rows by cleared/specific_target.
        let mut fixtures = crate::fixtures::load();
        fixtures.channels.push(slackless_core::types::Conversation {
            id: ch_a.clone(),
            name: Some("project-unicorn".into()),
            is_channel: true,
            ..Default::default()
        });
        fixtures.channels.push(slackless_core::types::Conversation {
            id: ch_b.clone(),
            name: Some("archived-chan".into()),
            is_channel: true,
            is_archived: true,
            ..Default::default()
        });
        let sections = SectionIndex::from_sections(&[
            ChannelSection {
                id: "L_STARS".into(),
                name: String::new(),
                kind: SectionKind::Stars,
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![ch_a.clone()],
            },
            ChannelSection {
                id: sec_eng.clone(),
                name: "Engineering".into(),
                kind: SectionKind::Standard,
                emoji: String::new(),
                next_id: None,
                channel_ids: vec![ch_a.clone()],
            },
        ]);
        let mut row_a = item(ActivityKind::Mention, DAY_ONE, true);
        row_a.channel = ch_a.clone();
        let mut row_b = item(ActivityKind::Dm, DAY_ONE_LATER, false);
        row_b.channel = ch_b.clone();
        let items = vec![row_a, row_b];
        let vips = Vips::default();
        let mut out = Vec::new();
        for (label, filter) in [
            ("cleared", &cleared_only),
            ("specific channel", &channel_only),
            ("specific section", &section_only),
        ] {
            visible_into(
                &items,
                &ActivityTab::Fixed(FixedTab::All),
                false,
                filter,
                "",
                &sections,
                &vips,
                &fixtures,
                &mut out,
            );
            assert_eq!(
                out,
                vec![0, 1],
                "{label} must be server-side only (visible_into must not re-filter rows)"
            );
        }

        // Client-side kind filters still apply alongside server-side specific_target.
        visible_into(
            &items,
            &ActivityTab::Fixed(FixedTab::All),
            false,
            &FilterBy {
                dms: true,
                specific_target: Some(SpecificTarget::Channel { id: ch_a.clone() }),
                ..FilterBy::default()
            },
            "",
            &sections,
            &vips,
            &fixtures,
            &mut out,
        );
        assert_eq!(out, vec![1]);

        // 5. "In" picker query normalization and matching (strips '#', excludes archived channels).
        assert_eq!(
            normalize_in_picker_query("  #Project-Unicorn "),
            "project-unicorn"
        );
        let uni_matches = matching_in_picker_options(
            &normalize_in_picker_query("#unicorn"),
            &sections,
            &fixtures,
        );
        assert_eq!(
            uni_matches,
            vec![InPickerOption::Channel {
                id: ch_a,
                label: "project-unicorn".into(),
                is_private: false,
            }]
        );
        let archived_matches = matching_in_picker_options("archived-chan", &sections, &fixtures);
        assert!(
            archived_matches.is_empty(),
            "archived channels must not appear in the In picker"
        );
        let star_matches = matching_in_picker_options("star", &sections, &fixtures);
        assert_eq!(
            star_matches,
            vec![InPickerOption::Section {
                id: "L_STARS".into(),
                label: "Starred".into(),
                is_starred: true,
            }]
        );
    }

    #[gpui::test]
    fn additional_filters_cleared_specific_in_chip_and_empty_state_reset(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U98_ALICE");
        let c_unicorn = ChannelId::from("C98_UNICORN");
        let c_eng = ChannelId::from("C98_ENG");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_unicorn.clone(),
            name: Some("project-unicorn".into()),
            is_channel: true,
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng".into()),
            is_channel: true,
            is_private: true,
            ..Default::default()
        });
        fx.sections.push(ChannelSection {
            id: "L98_ENG".into(),
            name: "Engineering".into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![c_eng.clone()],
        });
        let fx = Arc::new(fx);

        let refresh_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let refresh_sub = refresh_count.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| {
                    if matches!(event, ActivityEvent::Refresh) {
                        refresh_sub.set(refresh_sub.get() + 1);
                    }
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let sample_item = ActivityItem {
            kind: ActivityKind::Mention,
            unread: true,
            feed_ts: Ts::from("1795300050.000100"),
            key: "at_user-unicorn-1".into(),
            channel: c_unicorn.clone(),
            ts: Ts::from("1795300050.000100"),
            actor: Some(alice.clone()),
            message: Some(Message {
                ts: Ts::from("1795300050.000100"),
                user: Some(alice.clone()),
                text: "hello unicorn".into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![sample_item.clone()],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let click_id = |vcx: &mut gpui_kit::VisualTestContext, id: &'static str| {
            let pt = vcx
                .debug_bounds(id)
                .unwrap_or_else(|| panic!("expected debug_bounds for {id}"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        // 1. Open Filter by popover: Additional Filters shows VIP, Cleared items, Specific channel or section.
        click_id(&mut vcx, "activity-filter-btn");
        assert!(vcx.debug_bounds("activity-filter-vip").is_some());
        assert!(vcx.debug_bounds("activity-filter-cleared").is_some());
        assert!(vcx.debug_bounds("activity-filter-specific-row").is_some());

        // 2. Check "Cleared items" -> sets cleared=true, count=1, emits Refresh.
        click_id(&mut vcx, "activity-filter-cleared");
        assert_eq!(refresh_count.get(), 1);
        vcx.update(|window, cx| {
            let f = feed.read(cx);
            assert!(f.filters.cleared);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
            assert!(f.feed_filter().archive_only);
            // Server answers with empty cleared feed -> empty state with "Show all activity".
            feed.update(cx, |f, cx| {
                f.close_all_popovers(cx);
                f.show_remote(
                    SlackFeed {
                        items: Vec::new(),
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("activity-empty-state").is_some());
        assert!(vcx.debug_bounds("activity-empty-title").is_some());
        assert!(vcx.debug_bounds("activity-empty-subtitle").is_some());
        assert!(vcx.debug_bounds("activity-empty-show-all").is_some());

        // 3. Click "Show all activity" -> resets filters back to default and emits Refresh.
        click_id(&mut vcx, "activity-empty-show-all");
        assert_eq!(refresh_count.get(), 2);
        vcx.update(|window, cx| {
            let f = feed.read(cx);
            assert_eq!(f.filters, FilterBy::default());
            assert_eq!(f.feed_filter(), ActivityFeedFilter::default());
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 0);
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![sample_item.clone()],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        // 4. Click "Specific channel or section" -> closes Filter popover, opens "In" chip + picker
        //    with search placeholder "Ex. #project-unicorn".
        click_id(&mut vcx, "activity-filter-btn");
        click_id(&mut vcx, "activity-filter-specific-row");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.filter_popover_open);
            assert!(f.in_picker_open);
            let input = f.in_picker_input.as_ref().expect("in_picker_input");
            assert_eq!(IN_PICKER_PLACEHOLDER, "Ex. #project-unicorn");
            assert!(input.read(cx).value().is_empty());
        });
        assert!(vcx.debug_bounds("activity-in-chip").is_some());
        assert!(vcx.debug_bounds("activity-in-picker-popover").is_some());
        assert!(vcx.debug_bounds("activity-in-picker-search").is_some());

        // 5. Type "#unicorn" and pick #project-unicorn -> sets target, keeps chip, emits Refresh.
        vcx.simulate_input("#unicorn");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("activity-in-option-channel-C98_UNICORN")
                .is_some()
        );
        assert!(
            vcx.debug_bounds("activity-in-option-section-L98_ENG")
                .is_none(),
            "search query '#unicorn' must filter out non-matching sections"
        );
        click_id(&mut vcx, "activity-in-option-channel-C98_UNICORN");
        assert_eq!(refresh_count.get(), 3);
        vcx.update(|window, cx| {
            let f = feed.read(cx);
            assert!(!f.in_picker_open);
            assert_eq!(
                f.filters.specific_target,
                Some(SpecificTarget::Channel {
                    id: c_unicorn.clone()
                })
            );
            assert_eq!(f.feed_filter().channel_ids, vec![c_unicorn.clone()]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
            // Server filter changed: stale unfiltered rows clear while the filtered page loads.
            assert!(f.items.is_empty());
            assert!(f.visible_cache.is_empty());
            assert!(matches!(f.load, Load::Loading));
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![sample_item.clone()],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            assert_eq!(feed.read(cx).visible_cache, vec![0]);
            let _ = window.draw(cx);
        });
        assert!(vcx.debug_bounds("activity-in-chip").is_some());
        assert!(vcx.debug_bounds("activity-in-chip-label").is_some());

        // 6. Click the "In" chip to reopen, search "Engineering", pick section -> emits Refresh.
        click_id(&mut vcx, "activity-in-chip");
        vcx.simulate_input("Engineering");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        click_id(&mut vcx, "activity-in-option-section-L98_ENG");
        assert_eq!(refresh_count.get(), 4);
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(
                f.filters.specific_target,
                Some(SpecificTarget::Section {
                    id: "L98_ENG".into()
                })
            );
            assert_eq!(f.feed_filter().channel_section_ids, vec!["L98_ENG"]);
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 1);
        });

        // 7. Click the "In" chip clear X button -> clears target, hides chip, emits Refresh.
        click_id(&mut vcx, "activity-in-chip-clear");
        assert_eq!(refresh_count.get(), 5);
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.filters.specific_target.is_none());
            assert!(!f.in_picker_open);
            assert_eq!(f.feed_filter(), ActivityFeedFilter::default());
            assert_eq!(active_filter_count(&f.active_tab, &f.filters), 0);
        });
        assert!(vcx.debug_bounds("activity-in-chip").is_none());

        // 8. Escape dismisses the "In" picker popover without changing filters.
        click_id(&mut vcx, "activity-filter-btn");
        click_id(&mut vcx, "activity-filter-specific-row");
        assert!(vcx.debug_bounds("activity-in-picker-popover").is_some());
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(!f.in_picker_open);
            assert!(f.filters.specific_target.is_none());
        });
        assert_eq!(refresh_count.get(), 5);
        assert!(vcx.debug_bounds("activity-in-chip").is_none());
    }

    #[gpui::test]
    fn a_filtered_page_keeps_the_unfiltered_activity_badge_count(cx: &mut gpui::TestAppContext) {
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        let me = fixtures.self_user.clone();
        let c1 = fixtures.channels[0].id.clone();
        let feed = cx.update(|cx| ActivityFeed::new(Arc::new(fixtures), cx));

        let item = |key: &str, unread: bool| ActivityItem {
            kind: ActivityKind::Mention,
            unread,
            feed_ts: Ts::from("1795176500.000100"),
            key: key.into(),
            channel: c1.clone(),
            ts: Ts::from(DAY_ONE),
            actor: Some(me.clone()),
            ..Default::default()
        };

        feed.update(cx, |f, cx| {
            f.show_remote(
                SlackFeed {
                    items: vec![item("a", true), item("b", true)],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.unread_count(), 2);

            f.filters.cleared = true;
            f.show_remote(
                SlackFeed {
                    items: vec![item("cleared", false)],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(
                f.unread_count(),
                2,
                "a filtered page must not shrink the rail badge"
            );

            f.filters.cleared = false;
            f.show_remote(
                SlackFeed {
                    items: vec![item("a", true)],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.unread_count(), 1);
        });
    }

    #[test]
    fn dense_snippet_and_kind_icon_helpers() {
        assert_eq!(dense_snippet_text(&[]), "");
        assert_eq!(
            dense_snippet_text(&[SharedString::from("single line")]),
            "single line"
        );
        let multi = snippet_preview_lines("First line\nSecond line\nThird line");
        assert_eq!(dense_snippet_text(&multi), "First line Second line\u{2026}");

        assert_eq!(
            dense_kind_icon(ActivityKind::Mention),
            Some(IconName::AtSign)
        );
        assert_eq!(
            dense_kind_icon(ActivityKind::Thread),
            Some(IconName::MessageSquareText)
        );
        assert_eq!(
            dense_kind_icon(ActivityKind::Dm),
            Some(IconName::MessageCircle)
        );
        assert_eq!(
            dense_kind_icon(ActivityKind::Reaction),
            Some(IconName::FaceSlightlySmiling)
        );
        assert_eq!(
            dense_kind_icon(ActivityKind::Invitation),
            Some(IconName::UserPlus)
        );
        assert_eq!(dense_kind_icon(ActivityKind::App), Some(IconName::Bot));
        assert_eq!(dense_kind_icon(ActivityKind::Channel), Some(IconName::Hash));
        assert_eq!(
            dense_kind_icon(ActivityKind::Reminder),
            Some(IconName::AlarmClock)
        );
        assert_eq!(dense_kind_icon(ActivityKind::Unknown), None);
    }

    #[gpui::test]
    fn density_toggle_renders_dense_rows_preserves_interactions_and_toggles_back(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U99_ALICE");
        let bob = UserId::from("U99_BOB");
        let c_eng = ChannelId::from("C99_ENG");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: bob.clone(),
            name: "bob".into(),
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let marks = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let opened_sub = opened.clone();
        let marks_sub = marks.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| match event {
                    ActivityEvent::Open {
                        channel,
                        thread_ts,
                        ts,
                    } => {
                        opened_sub.borrow_mut().push((
                            channel.clone(),
                            thread_ts.clone(),
                            ts.clone(),
                        ));
                    }
                    ActivityEvent::Mark { entries, read } => {
                        marks_sub.borrow_mut().push((entries.len(), *read));
                    }
                    _ => {}
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let ts_mention = Ts::from(DAY_TWO);
        let ts_reaction = Ts::from(DAY_ONE_LATER);
        let ts_thread_root = Ts::from(DAY_ONE);
        let ts_thread_reply = Ts::from("1795090000.000100");

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            ActivityItem {
                                kind: ActivityKind::Mention,
                                unread: true,
                                feed_ts: ts_mention.clone(),
                                key: "at_user-dense-k0".into(),
                                channel: c_eng.clone(),
                                ts: ts_mention.clone(),
                                actor: Some(alice.clone()),
                                message: Some(Message {
                                    ts: ts_mention.clone(),
                                    user: Some(alice.clone()),
                                    text: "Line one of mention\nLine two with details\nLine three"
                                        .into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Reaction,
                                unread: false,
                                feed_ts: ts_reaction.clone(),
                                key: "message_reaction-dense-k1".into(),
                                channel: c_eng.clone(),
                                ts: ts_reaction.clone(),
                                actor: Some(bob.clone()),
                                reaction: Some(slackless_core::api::ActivityReaction {
                                    name: "thumbsup".into(),
                                    user: Some(bob.clone()),
                                }),
                                message: Some(Message {
                                    ts: ts_reaction.clone(),
                                    user: Some(alice.clone()),
                                    text: "shipped the release".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Thread,
                                unread: true,
                                feed_ts: ts_thread_reply.clone(),
                                key: "dense-k2".into(),
                                channel: c_eng.clone(),
                                thread_ts: Some(ts_thread_root.clone()),
                                ts: ts_thread_reply.clone(),
                                actor: Some(bob.clone()),
                                message: Some(Message {
                                    ts: ts_thread_reply.clone(),
                                    thread_ts: Some(ts_thread_root.clone()),
                                    user: Some(bob.clone()),
                                    text: "Thread reply body".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        let click_id = |vcx: &mut gpui_kit::VisualTestContext, id: &'static str| {
            let pt = vcx
                .debug_bounds(id)
                .unwrap_or_else(|| panic!("expected debug_bounds for {id}"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        };

        // 1. Default density is Detailed: multi-line rows, toggle buttons rendered, no dense markers.
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.density_for_test(), ActivityDensity::Detailed);
            assert_eq!(f.unread_count(), 2);
            assert_eq!(
                f.visible_entries
                    .iter()
                    .filter(|e| matches!(e, VisibleEntry::DayHeader(_)))
                    .count(),
                1,
                "a calendar-day boundary between rows should produce one day header"
            );
        });
        assert!(vcx.debug_bounds("activity-density-toggle").is_some());
        assert!(vcx.debug_bounds("activity-density-dense").is_some());
        assert!(vcx.debug_bounds("activity-density-detailed").is_some());
        assert!(vcx.debug_bounds("activity-row-dense-0").is_none());
        let detailed_row0_h = vcx
            .debug_bounds("activity-row-0")
            .expect("detailed activity-row-0 bounds")
            .size
            .height;
        assert!(
            detailed_row0_h > px(DENSE_ROW_HEIGHT + 20.),
            "detailed multi-line row height ({detailed_row0_h:?}) should be noticeably taller than dense ({DENSE_ROW_HEIGHT}px)"
        );

        // 2. Click Dense toggle -> switches state, remeasures list to tight single-line rows,
        //    preserves unread counts and day headers.
        click_id(&mut vcx, "activity-density-dense");
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert_eq!(f.density_for_test(), ActivityDensity::Dense);
            assert_eq!(f.unread_count(), 2);
            assert_eq!(
                f.visible_entries
                    .iter()
                    .filter(|e| matches!(e, VisibleEntry::DayHeader(_)))
                    .count(),
                1,
                "day header must stay intact in dense mode"
            );
        });
        assert!(vcx.debug_bounds("activity-row-dense-0").is_some());
        assert!(vcx.debug_bounds("activity-row-dense-1").is_some());
        assert!(vcx.debug_bounds("activity-row-dense-2").is_some());
        let dense_row0_h = vcx
            .debug_bounds("activity-row-0")
            .expect("dense activity-row-0 bounds")
            .size
            .height;
        let dense_row1_h = vcx
            .debug_bounds("activity-row-1")
            .expect("dense activity-row-1 bounds")
            .size
            .height;
        assert!(
            (dense_row0_h - px(DENSE_ROW_HEIGHT)).abs() <= px(1.),
            "dense row 0 height ({dense_row0_h:?}) should match DENSE_ROW_HEIGHT ({DENSE_ROW_HEIGHT}px)"
        );
        assert!(
            (dense_row1_h - px(DENSE_ROW_HEIGHT)).abs() <= px(1.),
            "dense row 1 height ({dense_row1_h:?}) should match DENSE_ROW_HEIGHT ({DENSE_ROW_HEIGHT}px)"
        );
        assert!(dense_row0_h < detailed_row0_h);
        // Unread dot reflects exact unread semantics (row 0 & 2 unread, row 1 read).
        assert!(vcx.debug_bounds("activity-row-unread-0").is_some());
        assert!(vcx.debug_bounds("activity-row-unread-1").is_none());
        assert!(vcx.debug_bounds("activity-row-unread-2").is_some());

        // 3. Bulk-select checkbox works in dense mode without emitting Open.
        click_id(&mut vcx, "activity-select-all");
        assert!(vcx.debug_bounds("activity-row-select-0").is_some());
        let mut dense_visible_selected = 0;
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(f.bulk_mode);
            assert!(f.all_visible_selected());
            dense_visible_selected = f.selected_visible_count();
        });
        assert!(dense_visible_selected >= 2);
        click_id(&mut vcx, "activity-row-select-0");
        assert!(
            opened.borrow().is_empty(),
            "clicking per-row checkbox in dense mode must not emit ActivityEvent::Open"
        );
        vcx.update(|_, cx| {
            let f = feed.read(cx);
            assert!(!f.all_visible_selected());
            assert_eq!(f.selected_visible_count(), dense_visible_selected - 1);
        });
        // Exit bulk mode cleanly.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.clear_bulk_selection();
                cx.notify();
            });
            let _ = window.draw(cx);
        });

        // 4. Hover Mark read / unread button works in dense mode without emitting Open.
        let row0_pt = vcx
            .debug_bounds("activity-row-0")
            .expect("dense activity-row-0 bounds")
            .center();
        vcx.simulate_mouse_move(row0_pt, None, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        click_id(&mut vcx, "activity-read-0");
        assert!(
            opened.borrow().is_empty(),
            "clicking read toggle in dense mode must not emit ActivityEvent::Open"
        );
        assert_eq!(*marks.borrow(), vec![(1, true)]);
        assert!(vcx.debug_bounds("activity-row-unread-0").is_none());
        vcx.update(|_, cx| assert_eq!(feed.read(cx).unread_count(), 1));
        click_id(&mut vcx, "activity-read-0");
        assert_eq!(*marks.borrow(), vec![(1, true), (1, false)]);
        assert!(vcx.debug_bounds("activity-row-unread-0").is_some());
        vcx.update(|_, cx| assert_eq!(feed.read(cx).unread_count(), 2));

        // 5. Keyboard selection (step + open_selected) works in dense mode.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.step(true, cx);
                f.step(true, cx);
                f.open_selected(cx);
            });
            let _ = window.draw(cx);
        });
        assert_eq!(
            *opened.borrow(),
            vec![(c_eng.clone(), None, ts_reaction.clone())],
            "Enter/open_selected in dense mode must open the keyboard-selected row"
        );

        // 6. Clicking a dense row emits ActivityEvent::Open and marks it read.
        click_id(&mut vcx, "activity-row-0");
        assert_eq!(
            *opened.borrow(),
            vec![
                (c_eng.clone(), None, ts_reaction.clone()),
                (c_eng.clone(), None, ts_mention.clone()),
            ],
            "clicking dense row 0 must emit ActivityEvent::Open"
        );
        vcx.update(|_, cx| assert_eq!(feed.read(cx).unread_count(), 1));
        assert!(vcx.debug_bounds("activity-row-unread-0").is_none());

        // 7. Toggle back to Detailed -> restores multi-line rows and removes dense markers.
        click_id(&mut vcx, "activity-density-detailed");
        vcx.update(|_, cx| {
            assert_eq!(feed.read(cx).density_for_test(), ActivityDensity::Detailed);
        });
        assert!(vcx.debug_bounds("activity-row-dense-0").is_none());
        let restored_row0_h = vcx
            .debug_bounds("activity-row-0")
            .expect("restored detailed activity-row-0 bounds")
            .size
            .height;
        assert!(
            restored_row0_h > px(DENSE_ROW_HEIGHT + 20.),
            "toggling back to detailed must restore multi-line row height ({restored_row0_h:?})"
        );
    }

    #[gpui::test]
    fn cleared_items_interactions_do_not_mutate_unread_badge_and_server_filter_clears_stale_rows(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fixtures = crate::fixtures::load();
        fixtures.sample = false;
        let me = fixtures.self_user.clone();
        let c1 = fixtures.channels[0].id.clone();
        let feed = cx.update(|cx| ActivityFeed::new(Arc::new(fixtures), cx));

        let archived = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Vec<String>>::new()));
        let archived_sub = archived.clone();
        cx.update(|cx| {
            cx.subscribe(&feed, move |_, event: &ActivityEvent, _| {
                if let ActivityEvent::Archive { entries } = event {
                    archived_sub
                        .borrow_mut()
                        .push(entries.iter().map(|e| e.key.clone()).collect());
                }
            })
            .detach();
        });

        let item = |key: &str, ts: &str, unread: bool| ActivityItem {
            kind: ActivityKind::Mention,
            unread,
            feed_ts: Ts::from(ts),
            key: key.into(),
            channel: c1.clone(),
            ts: Ts::from(ts),
            actor: Some(me.clone()),
            ..Default::default()
        };

        feed.update(cx, |f, cx| {
            f.show_remote(
                SlackFeed {
                    items: vec![
                        item("a", "1795176502.000100", true),
                        item("b", "1795176501.000100", true),
                    ],
                    next_cursor: Some("cursor-p2".into()),
                },
                cx,
            );
            assert_eq!(f.unread_count(), 2);

            // Switching to Cleared items immediately drops stale unfiltered rows, resets paging,
            // enters Load::Loading, and preserves the active inbox unread badge.
            f.set_filters(
                FilterBy {
                    cleared: true,
                    ..FilterBy::default()
                },
                cx,
            );
            assert!(f.items.is_empty());
            assert!(f.visible_cache.is_empty());
            assert!(matches!(f.load, Load::Loading));
            assert!(f.next_cursor.is_none());
            assert!(f.in_flight_cursor.is_none());
            assert!(f.followed_cursors.is_empty());
            assert!(!f.has_appended_pages);
            assert_eq!(f.unread_count(), 2);

            // Server returns cleared items (some marked unread): no interaction on Cleared items
            // may alter the active inbox unread badge.
            f.show_remote(
                SlackFeed {
                    items: vec![
                        item("clr-1", "1795176505.000100", true),
                        item("clr-2", "1795176504.000100", true),
                        item("clr-3", "1795176503.000100", true),
                    ],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.unread_count(), 2);

            f.toggle_read(0, cx);
            assert_eq!(f.unread_count(), 2);
            f.toggle_read(0, cx);
            assert_eq!(f.unread_count(), 2);

            f.open(0, cx);
            assert_eq!(f.unread_count(), 2);

            f.clear_item(1, cx);
            assert_eq!(f.unread_count(), 2);

            f.apply_bulk_select(BulkSelectAction::All, cx);
            f.mark_selected_as_read(cx);
            assert_eq!(f.unread_count(), 2);

            // Flip remaining row back to unread and bulk-clear it; badge still stays 2.
            f.toggle_read(0, cx);
            f.apply_bulk_select(BulkSelectAction::All, cx);
            f.clear_selected(cx);
            assert_eq!(f.unread_count(), 2);
        });
        assert_eq!(
            archived.borrow()[0],
            vec!["clr-2".to_owned()],
            "single-row clear emits Archive for the cleared entry"
        );
    }

    #[gpui::test]
    fn per_row_clear_read_checkmark_dense_reaction_emoji_and_clear_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let alice = UserId::from("U97_ALICE");
        let c_eng = ChannelId::from("C97_ENG");
        fx.users_mut().push(User {
            id: alice.clone(),
            name: "alice".into(),
            ..Default::default()
        });
        fx.channels.push(slackless_core::types::Conversation {
            id: c_eng.clone(),
            name: Some("eng".into()),
            is_channel: true,
            ..Default::default()
        });
        let fx = Arc::new(fx);

        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Ts>::new()));
        let archived = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Vec<String>>::new()));
        let opened_sub = opened.clone();
        let archived_sub = archived.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| match event {
                    ActivityEvent::Open { ts, .. } => opened_sub.borrow_mut().push(ts.clone()),
                    ActivityEvent::Archive { entries } => archived_sub
                        .borrow_mut()
                        .push(entries.iter().map(|e| e.key.clone()).collect()),
                    _ => {}
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui_kit::VisualTestContext::from_window(win.into(), cx);

        let mention_item = ActivityItem {
            kind: ActivityKind::Mention,
            unread: true,
            feed_ts: Ts::from(DAY_TWO),
            key: "at_user-clear-0".into(),
            channel: c_eng.clone(),
            ts: Ts::from(DAY_TWO),
            actor: Some(alice.clone()),
            message: Some(Message {
                ts: Ts::from(DAY_TWO),
                user: Some(alice.clone()),
                text: "Ping".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let reaction_item = ActivityItem {
            kind: ActivityKind::Reaction,
            unread: false,
            feed_ts: Ts::from(DAY_ONE_LATER),
            key: "message_reaction-clear-1".into(),
            channel: c_eng.clone(),
            ts: Ts::from(DAY_ONE_LATER),
            actor: Some(alice.clone()),
            reaction: Some(slackless_core::api::ActivityReaction {
                name: "thumbsup".into(),
                user: Some(alice.clone()),
            }),
            message: Some(Message {
                ts: Ts::from(DAY_ONE_LATER),
                user: Some(alice.clone()),
                text: "Shipped".into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![mention_item.clone(), reaction_item],
                        next_cursor: None,
                    },
                    cx,
                );
            });
            let _ = window.draw(cx);
        });

        // Detailed mode: unread row 0 has no read checkmark; read row 1 shows the subtle checkmark.
        assert!(vcx.debug_bounds("activity-row-read-check-0").is_none());
        assert!(vcx.debug_bounds("activity-row-read-check-1").is_some());

        // Hover row 0 and click its per-row Clear button: removes row 0, decrements unread_count,
        // emits Archive, and never emits Open.
        let row0_pt = vcx
            .debug_bounds("activity-row-0")
            .expect("detailed activity-row-0 bounds")
            .center();
        vcx.simulate_mouse_move(row0_pt, None, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let clear0_pt = vcx
            .debug_bounds("activity-clear-0")
            .expect("detailed activity-clear-0 bounds")
            .center();
        vcx.simulate_click(clear0_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert_eq!(f.items.len(), 1);
            assert_eq!(f.unread_count(), 0);
        });
        assert!(
            opened.borrow().is_empty(),
            "clicking per-row Clear in detailed mode must not emit Open"
        );
        assert_eq!(*archived.borrow(), vec![vec!["at_user-clear-0".to_owned()]]);

        // Switch to Dense mode: reaction row renders the reaction emoji and per-row Clear works.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| f.set_density(ActivityDensity::Dense, cx));
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("activity-dense-reaction-emoji-0")
                .is_some(),
            "dense reaction row must render its reaction emoji"
        );
        let dense0_pt = vcx
            .debug_bounds("activity-row-0")
            .expect("dense activity-row-0 bounds")
            .center();
        vcx.simulate_mouse_move(dense0_pt, None, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let dense_clear0_pt = vcx
            .debug_bounds("activity-clear-0")
            .expect("dense activity-clear-0 bounds")
            .center();
        vcx.simulate_click(dense_clear0_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(feed.read(cx).items.is_empty());
        });
        assert!(
            opened.borrow().is_empty(),
            "clicking per-row Clear in dense mode must not emit Open"
        );
        assert_eq!(
            *archived.borrow(),
            vec![
                vec!["at_user-clear-0".to_owned()],
                vec!["message_reaction-clear-1".to_owned()],
            ]
        );

        // clear_selection clears active row selection cleanly.
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![mention_item],
                        next_cursor: None,
                    },
                    cx,
                );
                f.step(true, cx);
                assert_eq!(f.selected, Some(0));
                f.clear_selection(cx);
                assert_eq!(f.selected, None);
                f.clear_selection(cx);
                assert_eq!(f.selected, None);
            });
        });
    }

    #[test]
    fn dm_thread_and_mention_context_labels_use_direct_message() {
        let mut fx = crate::fixtures::load();
        let dm = ChannelId::from("D0ALICE");
        let eng = ChannelId::from("C0ENG");
        assert_eq!(context_destination_label(&fx, &dm), "Direct message");
        assert_eq!(context_destination_label(&fx, &eng), "# engineering");

        let mut dm_thread = from_remote(
            ActivityItem {
                kind: ActivityKind::Thread,
                channel: dm.clone(),
                ts: Ts::from(DAY_ONE_LATER),
                feed_ts: Ts::from(DAY_ONE_LATER),
                thread_ts: Some(Ts::from(DAY_ONE)),
                ..Default::default()
            },
            true,
            &fx,
        );
        assert_eq!(
            dm_thread.context,
            RowContext::Thread {
                label: "Direct message".into()
            }
        );
        assert_eq!(
            context_line_parts(&dm_thread.context),
            ContextLineParts {
                icon: Some(IconName::MessageSquareText),
                prefix: "Thread in",
                target: "Direct message",
                suffix: "",
            }
        );
        dm_thread.refresh_snapshot_derived(&fx);
        assert_eq!(
            dm_thread.context,
            RowContext::Thread {
                label: "Direct message".into()
            }
        );

        let mut dm_mention = from_remote(
            ActivityItem {
                kind: ActivityKind::Mention,
                channel: dm.clone(),
                ts: Ts::from(DAY_ONE_LATER),
                feed_ts: Ts::from(DAY_ONE_LATER),
                thread_ts: Some(Ts::from(DAY_ONE)),
                ..Default::default()
            },
            true,
            &fx,
        );
        assert_eq!(
            dm_mention.context,
            RowContext::Mention {
                label: "Direct message".into(),
                thread: true,
            }
        );
        dm_mention.refresh_snapshot_derived(&fx);
        assert_eq!(
            dm_mention.context,
            RowContext::Mention {
                label: "Direct message".into(),
                thread: true,
            }
        );

        // Fixture-derived DM thread and mention rows also use "Direct message".
        let self_user = fx.self_user.clone();
        let dm_root_ts = fx.messages.get(&dm).unwrap()[0].ts.clone();
        fx.messages.entry(dm.clone()).or_default().push(Message {
            ts: Ts::from("1795177000.000100"),
            user: Some(UserId::from("U0ALICE")),
            text: format!("<@{self_user}> check this"),
            ..Default::default()
        });
        fx.threads.insert(
            (dm.clone(), dm_root_ts.clone()),
            vec![
                Message {
                    ts: Ts::from("1795177001.000100"),
                    user: Some(self_user),
                    thread_ts: Some(dm_root_ts.clone()),
                    text: "replied".into(),
                    ..Default::default()
                },
                Message {
                    ts: Ts::from("1795177002.000100"),
                    user: Some(UserId::from("U0ALICE")),
                    thread_ts: Some(dm_root_ts),
                    text: "follow-up".into(),
                    ..Default::default()
                },
            ],
        );
        let derived = fixture_items(&fx);
        assert!(derived.iter().any(|item| {
            item.channel == dm
                && item.context
                    == RowContext::Thread {
                        label: "Direct message".into(),
                    }
        }));
        assert!(derived.iter().any(|item| {
            item.channel == dm
                && item.context
                    == RowContext::Mention {
                        label: "Direct message".into(),
                        thread: false,
                    }
        }));
    }

    #[gpui::test]
    fn activity_invitation_reminder_row_more_actions_and_setting_rollback(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        fx.activity_settings = slackless_core::ActivitySettings {
            show_dms: true,
            show_all_new_posts_channels: false,
            show_reminders: true,
        };
        let eng = fx.channels[0].id.clone();
        let fx_arc = Arc::new(fx);

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let slot: Rc<RefCell<Option<Entity<ActivityFeed>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let feed = ActivityFeed::new(fx_arc.clone(), cx);
            cx.subscribe(&feed, move |_, _, ev: &ActivityEvent, _| match ev {
                ActivityEvent::Open { channel, ts, .. } => {
                    ev_sub
                        .borrow_mut()
                        .push(format!("open:{channel}:{}", ts.as_str()));
                }
                ActivityEvent::SaveForLater { channel, ts, .. } => {
                    ev_sub
                        .borrow_mut()
                        .push(format!("save:{channel}:{}", ts.as_str()));
                }
                ActivityEvent::CopyLink { channel, ts, .. } => {
                    ev_sub
                        .borrow_mut()
                        .push(format!("copy:{channel}:{}", ts.as_str()));
                }
                ActivityEvent::OpenInNewWindow { channel } => {
                    ev_sub.borrow_mut().push(format!("window:{channel}"));
                }
                _ => {}
            })
            .detach();
            *slot_in.borrow_mut() = Some(feed.clone());
            gpui_kit::base::Root::new(feed, window, cx)
        });
        let feed = slot.borrow_mut().take().expect("mounted ActivityFeed");

        // P1-1: Invitation & Reminder items map to distinct RowContexts & filter cleanly.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.show_remote(
                    SlackFeed {
                        items: vec![
                            ActivityItem {
                                kind: ActivityKind::Invitation,
                                unread: true,
                                feed_ts: Ts::from("1795200020.000100"),
                                key: "internal_channel_invite-inv-1".into(),
                                channel: eng.clone(),
                                ts: Ts::from("1795200020.000100"),
                                message: Some(Message {
                                    ts: Ts::from("1795200020.000100"),
                                    text: "Invited you".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            ActivityItem {
                                kind: ActivityKind::Reminder,
                                unread: true,
                                feed_ts: Ts::from("1795200010.000100"),
                                key: "saved_reminder-rem-1".into(),
                                channel: eng.clone(),
                                ts: Ts::from("1795200010.000100"),
                                message: Some(Message {
                                    ts: Ts::from("1795200010.000100"),
                                    text: "Standup in 5m".into(),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ],
                        next_cursor: None,
                    },
                    cx,
                );
                assert!(matches!(f.items[0].context, RowContext::Invitation { .. }));
                assert!(matches!(f.items[1].context, RowContext::Reminder { .. }));
                let parts_inv = context_line_parts(&f.items[0].context);
                assert_eq!(parts_inv.icon, Some(IconName::UserPlus));
                let parts_rem = context_line_parts(&f.items[1].context);
                assert_eq!(parts_rem.icon, Some(IconName::AlarmClock));

                f.filters.invitations = true;
                f.rebuild_visible(false);
                assert_eq!(f.visible_cache, vec![0]);

                f.filters.invitations = false;
                f.filters.reminders = true;
                f.rebuild_visible(false);
                assert_eq!(f.visible_cache, vec![1]);

                f.filters.reminders = false;
                f.rebuild_visible(false);
                assert_eq!(f.visible_cache, vec![0, 1]);
            });
            let _ = window.draw(cx);
        });

        // P2-1 & P1-3: Per-row More actions button renders in both Detailed and Dense modes,
        // stops click propagation so clicking it does NOT emit ActivityEvent::Open, and emits
        // SaveForLater / CopyLink / OpenInNewWindow actions.
        let row0_pt = vcx
            .debug_bounds("activity-row-0")
            .expect("Detailed row 0 bounds")
            .center();
        vcx.simulate_mouse_move(row0_pt, None, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let more_bounds = vcx
            .debug_bounds("activity-more-0")
            .expect("Detailed row must render activity-more-0 kebab button");
        vcx.simulate_mouse_move(more_bounds.center(), None, gpui::Modifiers::default());
        vcx.simulate_click(more_bounds.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(
            events.borrow().is_empty(),
            "clicking activity-more-0 must not bubble to parent row and emit ActivityEvent::Open: {:?}",
            *events.borrow()
        );
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                let id0 = f.items[0].id.clone();
                f.save_item_by_id(&id0, cx);
                f.copy_link_by_id(&id0, cx);
                f.open_in_new_window_by_id(&id0, cx);
                f.set_density(ActivityDensity::Dense, cx);
            });
            let _ = window.draw(cx);
        });
        let dense_row0_pt = vcx
            .debug_bounds("activity-row-0")
            .expect("Dense row 0 bounds")
            .center();
        vcx.simulate_mouse_move(dense_row0_pt, None, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let dense_more_bounds = vcx
            .debug_bounds("activity-more-0")
            .expect("Dense row must render activity-more-0 kebab button");
        vcx.simulate_mouse_move(dense_more_bounds.center(), None, gpui::Modifiers::default());
        vcx.simulate_click(dense_more_bounds.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            *events.borrow(),
            vec![
                format!("save:{eng}:1795200020.000100"),
                format!("copy:{eng}:1795200020.000100"),
                format!("window:{eng}"),
            ],
            "clicking Dense activity-more-0 must not emit ActivityEvent::Open"
        );

        // P2-2: clear_pending_setting rolls back only the failed pref while keeping other pending toggles;
        // clear_all_pending_settings rolls back every remaining pending toggle (e.g. on AuthExpired).
        vcx.update(|_, cx| {
            feed.update(cx, |f, cx| {
                f.toggle_activity_setting(ActivitySettingToggle::Dms, Some(false), cx);
                f.toggle_activity_setting(
                    ActivitySettingToggle::AllNewPostsChannels,
                    Some(true),
                    cx,
                );
                assert!(!f.settings.show_dms);
                assert!(f.settings.show_all_new_posts_channels);
                assert_eq!(f.pending_settings.show_dms, Some(false));
                assert_eq!(f.pending_settings.show_all_new_posts_channels, Some(true));

                f.clear_pending_setting("activity_dms_opt_out", cx);
                assert!(
                    f.settings.show_dms,
                    "failed Dms pref must snap back to fixtures.activity_settings.show_dms"
                );
                assert_eq!(f.pending_settings.show_dms, None);
                assert!(
                    f.settings.show_all_new_posts_channels,
                    "unrelated in-flight pref toggle must remain intact"
                );

                f.clear_all_pending_settings(cx);
                assert_eq!(f.pending_settings, PendingActivitySettings::default());
                assert!(
                    !f.settings.show_all_new_posts_channels,
                    "clear_all_pending_settings must snap remaining pending toggles back to confirmed snapshot"
                );
            });
        });
    }

    #[gpui::test]
    fn clear_for_workspace_and_restore_unread_count_preserve_badge_until_fetch(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx_live = crate::fixtures::load();
        fx_live.sample = false;
        let fx_live = Arc::new(fx_live);
        let feed = cx.update(|cx| ActivityFeed::new(fx_live.clone(), cx));

        feed.update(cx, |f, cx| {
            f.clear_for_workspace(fx_live.clone(), cx);
            assert_eq!(f.unread_count(), 0);
            f.restore_unread_count(7, cx);
            assert_eq!(f.unread_count(), 7);
            // Clamping large counts saturates at u32::MAX without panicking.
            f.restore_unread_count(usize::MAX, cx);
            assert_eq!(f.unread_count(), u32::MAX);
            f.restore_unread_count(0, cx);
            assert_eq!(f.unread_count(), 0);
        });
    }

    #[gpui::test]
    fn show_remote_for_filter_ignores_stale_responses_when_cleared_filter_active(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx_live = crate::fixtures::load();
        fx_live.sample = false;
        let ch = fx_live.channels[0].id.clone();
        let fx_live = Arc::new(fx_live);
        let feed = cx.update(|cx| ActivityFeed::new(fx_live, cx));

        let mk = |key: &str, ts: &str, unread: bool| ActivityItem {
            kind: ActivityKind::Mention,
            unread,
            feed_ts: Ts::from(ts),
            key: key.into(),
            channel: ch.clone(),
            ts: Ts::from(ts),
            message: Some(Message {
                ts: Ts::from(ts),
                text: format!("body {key}"),
                ..Default::default()
            }),
            ..Default::default()
        };

        let cleared_filter = ActivityFeedFilter {
            archive_only: true,
            ..ActivityFeedFilter::default()
        };

        feed.update(cx, |f, cx| {
            // 1. Default page one establishes 2 unread items on the badge.
            f.show_remote_for_filter(
                &ActivityFeedFilter::default(),
                SlackFeed {
                    items: vec![
                        mk("m1", "1795200020.000100", true),
                        mk("m2", "1795200010.000100", true),
                    ],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.items.len(), 2);
            assert_eq!(f.unread_count(), 2);
            assert!(matches!(f.load, Load::Idle));

            // 2. Switch to Cleared filter: live rows clear and load enters Loading while badge stays 2.
            f.filters.cleared = true;
            f.on_server_filter_changed(cx);
            assert_eq!(f.feed_filter(), cleared_filter);
            assert!(f.items.is_empty());
            assert!(matches!(f.load, Load::Loading));
            assert_eq!(f.unread_count(), 2);

            // 3. Stale default-filter page-one response and error must be ignored completely.
            f.show_remote_for_filter(
                &ActivityFeedFilter::default(),
                SlackFeed {
                    items: vec![mk("stale", "1795200030.000100", true)],
                    next_cursor: Some("stale_c2".into()),
                },
                cx,
            );
            assert!(
                f.items.is_empty(),
                "stale default-filter page must not populate Cleared view rows"
            );
            assert!(
                matches!(f.load, Load::Loading),
                "stale default-filter page must leave load state untouched"
            );
            assert_eq!(
                f.unread_count(),
                2,
                "stale default-filter page must leave unread count untouched"
            );

            f.show_error_for_filter(&ActivityFeedFilter::default(), "stale boom", cx);
            assert!(
                matches!(f.load, Load::Loading),
                "stale default-filter error must not overwrite Cleared view load state"
            );

            // 4. Matching Cleared page lands and stale continuation responses are also ignored.
            f.show_remote_for_filter(
                &cleared_filter,
                SlackFeed {
                    items: vec![mk("cleared-1", "1795200005.000100", false)],
                    next_cursor: Some("cleared_c2".into()),
                },
                cx,
            );
            assert_eq!(f.items.len(), 1);
            assert!(matches!(f.load, Load::Idle));
            assert_eq!(f.unread_count(), 2);

            assert!(f.request_next_page(cx));
            f.append_remote_for_filter(
                &ActivityFeedFilter::default(),
                "cleared_c2",
                SlackFeed {
                    items: vec![mk("stale-p2", "1795200001.000100", true)],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.items.len(), 1);
            assert!(matches!(f.more_load, MoreLoad::Loading));

            f.show_more_error_for_filter(
                &ActivityFeedFilter::default(),
                "cleared_c2",
                "stale p2 err",
                cx,
            );
            assert!(matches!(f.more_load, MoreLoad::Loading));

            f.append_remote_for_filter(
                &cleared_filter,
                "cleared_c2",
                SlackFeed {
                    items: vec![mk("cleared-2", "1795200001.000100", false)],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.items.len(), 2);
            assert!(matches!(f.more_load, MoreLoad::Idle));
            assert_eq!(f.unread_count(), 2);
        });
    }

    #[gpui::test]
    fn open_marks_empty_channel_invitation_and_reminder_read_without_emitting_open(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx_live = crate::fixtures::load();
        fx_live.sample = false;
        let feed = cx.update(|cx| ActivityFeed::new(Arc::new(fx_live), cx));

        let opens = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
        let marks = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(String, bool)>::new()));
        let opens_sub = opens.clone();
        let marks_sub = marks.clone();
        cx.update(|cx| {
            cx.subscribe(&feed, move |_, ev: &ActivityEvent, _| match ev {
                ActivityEvent::Open { channel, .. } => {
                    opens_sub.borrow_mut().push(channel.clone());
                }
                ActivityEvent::Mark { entries, read } => {
                    for e in entries {
                        marks_sub.borrow_mut().push((e.key.clone(), *read));
                    }
                }
                _ => {}
            })
            .detach();
        });

        feed.update(cx, |f, cx| {
            f.show_remote(
                SlackFeed {
                    items: vec![
                        ActivityItem {
                            kind: ActivityKind::Invitation,
                            unread: true,
                            feed_ts: Ts::from("1795200020.000100"),
                            key: "invite-empty-ch".into(),
                            channel: ChannelId::from(""),
                            ts: Ts::from("1795200020.000100"),
                            ..Default::default()
                        },
                        ActivityItem {
                            kind: ActivityKind::Reminder,
                            unread: true,
                            feed_ts: Ts::from("1795200010.000100"),
                            key: "reminder-empty-ch".into(),
                            channel: ChannelId::from(""),
                            ts: Ts::from("1795200010.000100"),
                            ..Default::default()
                        },
                    ],
                    next_cursor: None,
                },
                cx,
            );
            assert_eq!(f.unread_count(), 2);

            f.open(0, cx);
            f.open(1, cx);

            assert!(!f.items[0].unread);
            assert!(!f.items[1].unread);
            assert_eq!(f.unread_count(), 0);
        });

        assert!(
            opens.borrow().is_empty(),
            "opening Invitation/Reminder with empty channel must not emit ActivityEvent::Open: {:?}",
            *opens.borrow()
        );
        assert_eq!(
            *marks.borrow(),
            vec![
                ("invite-empty-ch".to_owned(), true),
                ("reminder-empty-ch".to_owned(), true),
            ],
            "opening unread empty-channel rows must still emit ActivityEvent::Mark read"
        );
    }

    #[gpui::test]
    fn step_and_open_selected_noop_while_popover_or_custom_view_dialog_open(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx_live = crate::fixtures::load();
        fx_live.sample = false;
        let ch = fx_live.channels[0].id.clone();
        let feed = cx.update(|cx| ActivityFeed::new(Arc::new(fx_live), cx));

        let opens = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ChannelId>::new()));
        let opens_sub = opens.clone();
        cx.update(|cx| {
            cx.subscribe(&feed, move |_, ev: &ActivityEvent, _| {
                if let ActivityEvent::Open { channel, .. } = ev {
                    opens_sub.borrow_mut().push(channel.clone());
                }
            })
            .detach();
        });

        feed.update(cx, |f, cx| {
            f.show_remote(
                SlackFeed {
                    items: vec![
                        ActivityItem {
                            kind: ActivityKind::Mention,
                            unread: true,
                            feed_ts: Ts::from("1795200020.000100"),
                            key: "row-0".into(),
                            channel: ch.clone(),
                            ts: Ts::from("1795200020.000100"),
                            ..Default::default()
                        },
                        ActivityItem {
                            kind: ActivityKind::Mention,
                            unread: true,
                            feed_ts: Ts::from("1795200010.000100"),
                            key: "row-1".into(),
                            channel: ch.clone(),
                            ts: Ts::from("1795200010.000100"),
                            ..Default::default()
                        },
                    ],
                    next_cursor: None,
                },
                cx,
            );

            // Baseline: stepping selects row 0.
            f.step(true, cx);
            assert_eq!(f.selected, Some(0));

            // Every popover and the custom view dialog must block `step` and `open_selected`.
            type OverlaySetter = (&'static str, fn(&mut ActivityFeed, bool));
            let setters: [OverlaySetter; 7] = [
                ("filter_popover_open", |f, v| f.filter_popover_open = v),
                ("notifications_from_menu_open", |f, v| {
                    f.notifications_from_menu_open = v
                }),
                ("in_picker_open", |f, v| f.in_picker_open = v),
                ("add_menu_open", |f, v| f.add_menu_open = v),
                ("select_menu_open", |f, v| f.select_menu_open = v),
                ("settings_menu_open", |f, v| f.settings_menu_open = v),
                ("custom_view_dialog_open", |f, v| {
                    f.custom_view_dialog_open = v
                }),
            ];
            for (name, set_flag) in setters {
                set_flag(f, true);
                f.step(true, cx);
                assert_eq!(
                    f.selected,
                    Some(0),
                    "step(true) must no-op while {name} is open"
                );
                f.open_selected(cx);
                assert!(
                    opens.borrow().is_empty(),
                    "open_selected must no-op while {name} is open"
                );
                set_flag(f, false);
            }

            // Once all overlays are closed, navigation and opening work again.
            f.step(true, cx);
            assert_eq!(f.selected, Some(1));
            f.open_selected(cx);
        });

        assert_eq!(*opens.borrow(), vec![ch]);
    }

    #[gpui::test]
    fn in_picker_popover_virtualizes_250_plus_channels_and_applies_filter(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.sample = false;
        fx.channels.clear();
        fx.sections.clear();
        let target_channel = ChannelId::from("C_PICK_259");
        for i in 0..260 {
            fx.channels.push(slackless_core::types::Conversation {
                id: ChannelId::from(format!("C_PICK_{i:03}")),
                name: Some(format!("channel-{i:03}")),
                is_channel: true,
                is_private: i % 5 == 0,
                ..Default::default()
            });
        }
        fx.sections.push(ChannelSection {
            id: "L_PICK_SEC".into(),
            name: "Core".into(),
            kind: SectionKind::Standard,
            emoji: String::new(),
            next_id: None,
            channel_ids: vec![ChannelId::from("C_PICK_000")],
        });
        let fx = Arc::new(fx);

        let refresh_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let refresh_sub = refresh_count.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(
            gpui::size(gpui::px(760.), gpui::px(720.)),
            move |window, cx| {
                let entity = ActivityFeed::new(fx.clone(), cx);
                cx.subscribe(&entity, move |_, _, event: &ActivityEvent, _| {
                    if matches!(event, ActivityEvent::Refresh) {
                        refresh_sub.set(refresh_sub.get() + 1);
                    }
                })
                .detach();
                *slot.borrow_mut() = Some(entity.clone());
                gpui_kit::component::Root::new(entity, window, cx)
            },
        );
        let feed = mounted.borrow_mut().take().expect("mounted ActivityFeed");
        let mut vcx = gpui::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // Open "Filter by" -> "Specific channel or section" to open the "In" picker popover.
        for selector in ["activity-filter-btn", "activity-filter-specific-row"] {
            let pt = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("expected debug_bounds for {selector}"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }

        // 1. All 260 channels + section + headers + divider are backed by `in_picker_list`,
        //    yet only visible rows + overdraw are built per frame.
        vcx.update(|window, cx| {
            feed.read(cx).in_picker_row_builds.set(0);
            feed.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(f.in_picker_open);
            assert_eq!(
                f.in_picker_list.item_count(),
                264,
                "virtualized In picker must include all 260 channels plus section, headers, and divider"
            );
            let builds = f.in_picker_row_builds.get();
            assert!(
                builds > 0 && builds < 30,
                "In picker with 260 channels must build only visible rows + overdraw; built {builds}"
            );
        });
        assert!(
            vcx.debug_bounds("activity-in-option-channel-C_PICK_000")
                .is_some(),
            "leading channel row must render at top of virtualized In picker"
        );
        assert!(
            vcx.debug_bounds("activity-in-option-channel-C_PICK_259")
                .is_none(),
            "offscreen channel 259 must not be built while scrolled at top"
        );

        // 2. Scroll the virtualized picker to the bottom and click channel 259 -> applies filter.
        vcx.update(|window, cx| {
            feed.update(cx, |f, cx| {
                f.in_picker_list.scroll_to_end();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            feed.read(cx).in_picker_row_builds.set(0);
            feed.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            let builds = feed.read(cx).in_picker_row_builds.get();
            assert!(
                builds > 0 && builds < 30,
                "scrolled In picker must remain O(visible); built {builds}"
            );
        });
        assert!(
            vcx.debug_bounds("activity-in-option-channel-C_PICK_000")
                .is_none(),
            "leading channel row must virtualize out once scrolled to bottom"
        );
        let pick_pt = vcx
            .debug_bounds("activity-in-option-channel-C_PICK_259")
            .expect("channel 259 must render after scrolling to bottom")
            .center();
        vcx.simulate_click(pick_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let f = feed.read(cx);
            assert!(!f.in_picker_open);
            assert!(f.in_picker_cache.is_none());
            assert_eq!(f.in_picker_list.item_count(), 0);
            assert_eq!(
                f.filters.specific_target,
                Some(SpecificTarget::Channel {
                    id: target_channel.clone()
                })
            );
            assert_eq!(f.feed_filter().channel_ids, vec![target_channel.clone()]);
        });
        assert_eq!(
            refresh_count.get(),
            1,
            "selecting a channel from the virtualized In picker must emit Refresh"
        );
    }
}
