//! The workspace directory (the sidebar's "Directories" row): Slack's People, Channels, and
//! User groups tabs with a search over each. A person opens their profile panel; a channel opens,
//! or offers the channel browser's local Join for one not joined yet; user groups support
//! browsing, searching, viewing/editing members, editing details, and disabling/enabling. The
//! filters and rows live in [`crate::directory_rows`].
//!
//! `DirectoryView::new(Arc<Fixtures>, &mut Window, &mut App) -> Entity<DirectoryView>`
//! `DirectoryView::set_fixtures(&mut self, Arc<Fixtures>, &mut Context<Self>)` (live reloads)
//! emits `DirectoryEvent::OpenProfile(UserId)` / `Open(ChannelId)` / `Join(ChannelId)` /
//! `CreateUsergroup` / `Close`, and dispatches user-group management actions (`Members`, `Edit`,
//! `Disable`, `Enable`) through [`dispatch_usergroup_action`].

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FontWeight, Global,
    InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, list,
    px,
};
use slackless_core::types::{ChannelId, Conversation, TeamId, UserId, Usergroup, UsergroupId};

use crate::directory_rows::{
    channel_row, filter_channels, people, person_row, usergroup_row, usergroups,
};
use crate::fixtures::Fixtures;

/// Rows revealed per page in each Directory tab.
const PAGE_SIZE: usize = 50;

/// Overdraw past the virtualized directory list's viewport edges (in px) so scrolling and
/// variable-height expanded user groups measure smoothly without clipping.
const LIST_OVERDRAW: f32 = 200.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectoryTab {
    People,
    Channels,
    UserGroups,
}

pub enum DirectoryEvent {
    /// A person row: open their profile panel.
    OpenProfile(UserId),
    /// A joined channel row: open it.
    Open(ChannelId),
    /// An unjoined channel's Join (already marked joined here).
    Join(ChannelId),
    Close,
}

/// User-group management actions triggered from the Directory's User groups tab.
#[derive(Clone, Debug)]
pub enum UsergroupAction {
    /// Open the create user group modal with default channels & initial members (`F-COLLAB-1161..1165`).
    Create,
    /// Open the member viewer/editor modal (`usergroups.users.list` / `usergroups.users.update`).
    InspectMembers(Usergroup),
    /// Open the edit details modal (`usergroups.update`, including default channels).
    Edit(Usergroup),
    /// Bulk-invite every member of this user group into a chosen channel (`F-COLLAB-1167`).
    AddToChannel(Usergroup),
    /// Disable an active user group (`usergroups.disable`).
    Disable(Usergroup),
    /// Re-enable a disabled user group (`usergroups.enable`).
    Enable(Usergroup),
}

type UsergroupActionCallback = Rc<dyn Fn(UsergroupAction, &mut Window, &mut App)>;

struct UsergroupActionRouter(UsergroupActionCallback);

impl Global for UsergroupActionRouter {}

/// Register the root [`App`] handler for user-group management actions (`Members`, `Edit`,
/// `Disable`, `Enable`).
pub(crate) fn set_usergroup_action_handler(
    handler: impl Fn(UsergroupAction, &mut Window, &mut App) + 'static,
    cx: &mut App,
) {
    cx.set_global(UsergroupActionRouter(Rc::new(handler)));
}

/// Dispatch a user-group management action to the root [`App`] handler.
pub(crate) fn dispatch_usergroup_action(
    action: UsergroupAction,
    window: &mut Window,
    cx: &mut App,
) {
    let handler = cx
        .try_global::<UsergroupActionRouter>()
        .map(|router| Rc::clone(&router.0));
    if let Some(handler) = handler {
        handler(action, window, cx);
    }
}

/// Optimistic local overrides for user-group detail edits until the next `Event::Usergroups`
/// refresh arrives from Slack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UsergroupLocalEdit {
    pub name: String,
    pub handle: String,
    pub description: Option<String>,
}

/// Live client-side user-group membership cache and session disable/edit state shared between the
/// Directory view and user-group modals, strictly scoped by workspace `TeamId`.
#[derive(Default)]
struct UsergroupLiveState {
    /// Fresh member lists returned by `usergroups.users.list` / `usergroups.users.update`.
    members: HashMap<(slackless_core::types::TeamId, UsergroupId), Vec<UserId>>,
    /// Groups disabled during this session (kept visible under "Show disabled" so they can be
    /// re-enabled even when `usergroups.list` omits disabled groups).
    disabled_groups: HashMap<slackless_core::types::TeamId, HashMap<UsergroupId, Usergroup>>,
    /// Optimistic detail edits applied locally before the next `usergroups.list` round-trip.
    edited_groups: HashMap<slackless_core::types::TeamId, HashMap<UsergroupId, UsergroupLocalEdit>>,
    /// Groups re-enabled locally before the next `usergroups.list` round-trip (overrides fixture `date_delete > 0`).
    enabled_groups: HashMap<slackless_core::types::TeamId, HashSet<UsergroupId>>,
}

impl Global for UsergroupLiveState {}

fn ensure_live_state(cx: &mut App) -> &mut UsergroupLiveState {
    if !cx.has_global::<UsergroupLiveState>() {
        cx.set_global(UsergroupLiveState::default());
    }
    cx.global_mut::<UsergroupLiveState>()
}

/// Record a fresh member list for `(workspace, id)` (from `Event::UsergroupUsersLoaded` or local save).
pub(crate) fn record_usergroup_members(
    workspace: slackless_core::types::TeamId,
    id: UsergroupId,
    users: Vec<UserId>,
    cx: &mut App,
) {
    ensure_live_state(cx).members.insert((workspace, id), users);
}

/// Return the cached fresh member list for `(workspace, id)`, if already loaded this session.
pub(crate) fn cached_usergroup_members(
    workspace: &slackless_core::types::TeamId,
    id: &UsergroupId,
    cx: &App,
) -> Option<Vec<UserId>> {
    cx.try_global::<UsergroupLiveState>()
        .and_then(|s| s.members.get(&(workspace.clone(), id.clone())).cloned())
}

/// Record a user group as disabled locally so it immediately appears under "Show disabled" with an
/// Enable action for `workspace` only.
pub(crate) fn record_usergroup_disabled(
    workspace: slackless_core::types::TeamId,
    mut group: Usergroup,
    cx: &mut App,
) {
    if group.date_delete == 0 {
        group.date_delete = 1;
    }
    let state = ensure_live_state(cx);
    if let Some(enabled) = state.enabled_groups.get_mut(&workspace) {
        enabled.remove(&group.id);
    }
    state
        .disabled_groups
        .entry(workspace)
        .or_default()
        .insert(group.id.clone(), group);
}

/// Clear any local disabled override and mark `id` active locally when a group is re-enabled in `workspace`.
pub(crate) fn record_usergroup_enabled(
    workspace: &slackless_core::types::TeamId,
    id: &UsergroupId,
    cx: &mut App,
) {
    let state = ensure_live_state(cx);
    if let Some(ws_map) = state.disabled_groups.get_mut(workspace) {
        ws_map.remove(id);
    }
    state
        .enabled_groups
        .entry(workspace.clone())
        .or_default()
        .insert(id.clone());
}

/// Record an optimistic detail edit (`name`, `handle`, `description`) for instant feedback in `workspace`.
pub(crate) fn record_usergroup_edit(
    workspace: slackless_core::types::TeamId,
    id: UsergroupId,
    name: String,
    handle: String,
    description: Option<String>,
    cx: &mut App,
) {
    let state = ensure_live_state(cx);
    if let Some(disabled) = state
        .disabled_groups
        .get_mut(&workspace)
        .and_then(|m| m.get_mut(&id))
    {
        disabled.name = name.clone();
        if !handle.is_empty() {
            disabled.handle = handle.clone();
        }
        disabled.description = description.clone();
    }
    state.edited_groups.entry(workspace).or_default().insert(
        id,
        UsergroupLocalEdit {
            name,
            handle,
            description,
        },
    );
}

/// Reconcile local optimistic overrides after a fresh `Event::Usergroups` list lands from Slack.
pub(crate) fn reconcile_usergroups_from_server(
    workspace: &slackless_core::types::TeamId,
    groups: &[Usergroup],
    cx: &mut App,
) {
    if cx.has_global::<UsergroupLiveState>() {
        let state = cx.global_mut::<UsergroupLiveState>();
        let mut disabled = state.disabled_groups.get_mut(workspace);
        let mut edited = state.edited_groups.get_mut(workspace);
        let mut enabled = state.enabled_groups.get_mut(workspace);
        for group in groups {
            if !group.is_deleted()
                && let Some(map) = disabled.as_mut()
            {
                map.remove(&group.id);
            }
            if let Some(set) = enabled.as_mut() {
                set.remove(&group.id);
            }
            if let Some(map) = edited.as_mut() {
                map.remove(&group.id);
            }
        }
    }
}

/// The active tab's matches, computed when the tab, the query, the "Show disabled" toggle,
/// the workspace data or the session's user-group overrides change (a counts-only snapshot
/// shares the data, so it keeps the matches); rows render from it each frame.
/// The user-group overrides the list was computed with.
type UsergroupOverrides = (
    HashMap<UsergroupId, Usergroup>,
    HashMap<UsergroupId, UsergroupLocalEdit>,
    HashSet<UsergroupId>,
);

struct DirectoryMemo {
    tab: DirectoryTab,
    needle: String,
    show_disabled: bool,
    fixtures: Arc<Fixtures>,
    /// The user-group overrides the list was computed with.
    overrides: Option<UsergroupOverrides>,
    list: TabList,
    /// Disabled groups the User groups tab's query matched (its summary line).
    disabled_count: usize,
}

enum TabList {
    People(Vec<UserId>),
    Channels(Vec<Conversation>),
    UserGroups(Vec<Usergroup>),
}

fn live_overrides(
    workspace: &slackless_core::types::TeamId,
    cx: &App,
) -> Option<UsergroupOverrides> {
    cx.try_global::<UsergroupLiveState>().map(|s| {
        (
            s.disabled_groups
                .get(workspace)
                .cloned()
                .unwrap_or_default(),
            s.edited_groups.get(workspace).cloned().unwrap_or_default(),
            s.enabled_groups.get(workspace).cloned().unwrap_or_default(),
        )
    })
}

fn workspace_identity(fixtures: &Fixtures) -> (Option<TeamId>, UserId) {
    (fixtures.own_team_id().cloned(), fixtures.self_user.clone())
}

pub struct DirectoryView {
    fixtures: Arc<Fixtures>,
    /// Workspace identity (`own_team_id`, `self_user`) so same-workspace live snapshot reloads
    /// preserve pagination/scroll while switching workspaces resets them.
    workspace: (Option<TeamId>, UserId),
    tab: DirectoryTab,
    filter: Entity<InputState>,
    /// Channels joined from this directory during the session.
    joined: HashSet<ChannelId>,
    /// Expanded user group id showing clickable member and default channel chips.
    expanded_group: Option<String>,
    /// Whether disabled user groups are shown in the User groups tab.
    show_disabled_groups: bool,
    /// Maximum rows currently shown in the active tab; increments by [`PAGE_SIZE`] on "Show more".
    visible_limit: usize,
    /// Virtualized GPUI `ListState` backing the active tab's rows (plus optional "Show more" footer).
    list_state: ListState,
    /// Number of data rows currently synchronized into `list_state`.
    synced_shown: usize,
    /// Whether `list_state` currently includes the trailing "Show more" footer item.
    synced_has_more: bool,
    /// Deferred full reset for `list_state` after tab/filter/workspace changes.
    list_needs_reset: bool,
    /// The active tab's matches (see [`DirectoryMemo`]).
    memo: Option<DirectoryMemo>,
    #[cfg(test)]
    rendered_row_builds: std::cell::Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DirectoryEvent> for DirectoryView {}

impl DirectoryView {
    pub fn new(
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<DirectoryView> {
        cx.new(|cx| {
            let filter =
                cx.new(|cx| InputState::new(window, cx).placeholder("Search the directory"));
            let subscriptions = vec![cx.subscribe(
                &filter,
                |this: &mut DirectoryView, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.reset_paging();
                    }
                    cx.notify()
                },
            )];
            let workspace = workspace_identity(&fixtures);
            DirectoryView {
                fixtures,
                workspace,
                tab: DirectoryTab::People,
                filter,
                joined: HashSet::new(),
                expanded_group: None,
                show_disabled_groups: false,
                visible_limit: PAGE_SIZE,
                list_state: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                synced_shown: 0,
                synced_has_more: false,
                list_needs_reset: true,
                memo: None,
                #[cfg(test)]
                rendered_row_builds: std::cell::Cell::new(0),
                _subscriptions: subscriptions,
            }
        })
    }

    fn reset_paging(&mut self) {
        self.visible_limit = PAGE_SIZE;
        self.synced_shown = 0;
        self.synced_has_more = false;
        self.list_needs_reset = true;
        self.list_state.reset(0);
    }

    /// Clear workspace-scoped filter text, expanded user group, disabled-group toggle, optimistic
    /// joins, memoized matches, and pagination/scroll when switching workspaces so outgoing state
    /// never leaks into the incoming workspace.
    pub fn clear_for_workspace(
        &mut self,
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = workspace_identity(&fixtures);
        self.fixtures = fixtures;
        self.joined.clear();
        self.expanded_group = None;
        self.show_disabled_groups = false;
        self.memo = None;
        self.reset_paging();
        self.filter
            .update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    /// Live refresh: search the directory in `fixtures`, keeping the typed filter.
    /// Clears session-local `joined` overrides when the snapshot data changes (e.g. workspace
    /// switch or live membership reload) so leaving a channel never stays stuck as "Joined",
    /// while preserving expanded pagination/scroll across same-workspace snapshot reloads.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        let next_workspace = workspace_identity(&fixtures);
        if !self.fixtures.shares_data(&fixtures) {
            self.joined.clear();
        }
        if self.workspace != next_workspace {
            self.workspace = next_workspace;
            self.reset_paging();
        }
        self.fixtures = fixtures;
        cx.notify();
    }

    /// The active tab's matches for the current query, recomputed only when an input changed.
    /// Returns `true` when the memoized list was recomputed.
    fn refresh_memo(&mut self, cx: &Context<Self>) -> bool {
        let needle = self.needle(cx);
        let ws_id = self
            .fixtures
            .own_team()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        let overrides = live_overrides(&ws_id, cx);
        let current_workspace = workspace_identity(&self.fixtures);
        if self.memo.as_ref().is_some_and(|memo| {
            memo.tab != self.tab
                || memo.needle != needle
                || workspace_identity(&memo.fixtures) != current_workspace
        }) {
            self.reset_paging();
        }
        let up_to_date = self.memo.as_ref().is_some_and(|memo| {
            memo.tab == self.tab
                && memo.needle == needle
                && memo.show_disabled == self.show_disabled_groups
                && memo.fixtures.shares_data(&self.fixtures)
                && overrides == memo.overrides
        });
        if !up_to_date {
            let (disabled, edited, enabled) = overrides.as_ref().map_or(
                (HashMap::new(), HashMap::new(), HashSet::new()),
                |(disabled, edited, enabled)| (disabled.clone(), edited.clone(), enabled.clone()),
            );
            let fixtures = self.fixtures.clone();
            let (list, disabled_count) = match self.tab {
                DirectoryTab::People => (TabList::People(people(&fixtures, &needle)), 0),
                DirectoryTab::Channels => {
                    (TabList::Channels(filter_channels(&fixtures, &needle)), 0)
                }
                DirectoryTab::UserGroups => {
                    let (groups, disabled_count) = usergroups(
                        &fixtures,
                        &disabled,
                        &edited,
                        &enabled,
                        &needle,
                        self.show_disabled_groups,
                    );
                    (TabList::UserGroups(groups), disabled_count)
                }
            };
            self.memo = Some(DirectoryMemo {
                tab: self.tab,
                needle,
                show_disabled: self.show_disabled_groups,
                fixtures,
                overrides,
                list,
                disabled_count,
            });
        }
        !up_to_date
    }

    fn sync_list_state(&mut self, memo_changed: bool, shown: usize, has_more: bool) {
        let new_total = shown + usize::from(has_more);
        let old_total = self.list_state.item_count();
        let old_shown = self.synced_shown;
        if self.list_needs_reset {
            self.list_state.reset(new_total);
            self.list_needs_reset = false;
        } else if memo_changed {
            // Same-workspace snapshot/override update or "Show disabled" toggle:
            // keep scroll position, adjust tail length, and remeasure surviving rows.
            let common = old_total.min(new_total);
            if new_total != old_total {
                self.list_state
                    .splice(common..old_total, new_total - common);
            }
            if common > 0 {
                self.list_state.remeasure_items(0..common);
            }
        } else if shown != old_shown || has_more != self.synced_has_more {
            // Only `visible_limit` changed (e.g. clicking "Show more"):
            // rows before `stable` are unchanged; splice only the tail.
            let stable = old_shown.min(shown).min(old_total);
            self.list_state
                .splice(stable..old_total, new_total - stable);
        }
        self.synced_shown = shown;
        self.synced_has_more = has_more;
    }

    fn render_list_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(test)]
        self.rendered_row_builds
            .set(self.rendered_row_builds.get() + 1);

        let Some(memo) = self.memo.as_ref() else {
            return div().into_any_element();
        };
        let count = match &memo.list {
            TabList::People(people) => people.len(),
            TabList::Channels(channels) => channels.len(),
            TabList::UserGroups(groups) => groups.len(),
        };
        let shown = count.min(self.visible_limit);
        if ix == shown && count > shown {
            return h_flex()
                .w_full()
                .justify_center()
                .py_3()
                .child(
                    Button::new("directory-show-more")
                        .debug_selector(|| "directory-show-more".to_owned())
                        .outline()
                        .with_size(Size::Small)
                        .label("Show more")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.visible_limit = this.visible_limit.saturating_add(PAGE_SIZE);
                            cx.notify();
                        })),
                )
                .into_any_element();
        }
        if ix >= shown {
            return div().into_any_element();
        }
        let row = match &memo.list {
            TabList::People(people) => person_row(self, ix, &people[ix], cx),
            TabList::Channels(channels) => channel_row(ix, &channels[ix], &self.joined, cx),
            TabList::UserGroups(groups) => usergroup_row(self, ix, &groups[ix], cx),
        };
        v_flex().w_full().child(row).into_any_element()
    }

    /// The snapshot the rows read.
    pub(super) fn fixtures(&self) -> &Arc<Fixtures> {
        &self.fixtures
    }

    fn needle(&self, cx: &Context<Self>) -> String {
        self.filter.read(cx).value().trim().to_lowercase()
    }

    /// Mark `channel` joined here and hand the join to the root.
    pub(super) fn join(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        self.joined.insert(channel.clone());
        cx.emit(DirectoryEvent::Join(channel));
        cx.notify();
    }

    /// Clear optimistic session-local channel joins (called when `conversations.join` fails).
    pub fn rollback_joins(&mut self, cx: &mut Context<Self>) {
        self.joined.clear();
        cx.notify();
    }

    pub(super) fn is_group_expanded(&self, id: &str) -> bool {
        self.expanded_group.as_deref() == Some(id)
    }

    pub(super) fn toggle_group(&mut self, id: String, cx: &mut Context<Self>) {
        let prev = self.expanded_group.take();
        let next = if prev.as_deref() == Some(id.as_str()) {
            None
        } else {
            Some(id)
        };
        self.expanded_group = next.clone();
        if let Some(memo) = self.memo.as_ref()
            && let TabList::UserGroups(groups) = &memo.list
        {
            let limit = self.synced_shown.min(self.list_state.item_count());
            for target in prev.as_deref().into_iter().chain(next.as_deref()) {
                if let Some(ix) = groups
                    .iter()
                    .take(limit)
                    .position(|g| g.id.as_str() == target)
                {
                    self.list_state.remeasure_items(ix..ix + 1);
                }
            }
        }
        cx.notify();
    }

    fn toggle_show_disabled_groups(&mut self, cx: &mut Context<Self>) {
        self.show_disabled_groups = !self.show_disabled_groups;
        cx.notify();
    }

    fn summary_label(&self, count: usize, disabled_count: usize, show_disabled: bool) -> String {
        let shown = count.min(self.visible_limit);
        let has_more = count > shown;
        if has_more {
            if self.tab == DirectoryTab::UserGroups && disabled_count > 0 {
                if show_disabled {
                    format!("Showing {shown} of {count} groups ({disabled_count} disabled)")
                } else {
                    format!("Showing {shown} of {count} active · {disabled_count} disabled hidden")
                }
            } else {
                format!("Showing {shown} of {count}")
            }
        } else if self.tab == DirectoryTab::UserGroups && disabled_count > 0 {
            if show_disabled {
                format!("{count} groups ({disabled_count} disabled)")
            } else {
                format!("{count} active · {disabled_count} disabled hidden")
            }
        } else {
            format!("{count} results")
        }
    }
}

impl Render for DirectoryView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, foreground, link, secondary, secondary_hover) = (
            theme.border,
            theme.muted_foreground,
            theme.foreground,
            theme.link,
            theme.secondary,
            theme.secondary_hover,
        );
        let memo_changed = self.refresh_memo(cx);
        let tab = self.tab;
        let (count, needle_empty, show_disabled, disabled_count) =
            if let Some(memo) = self.memo.as_ref() {
                let count = match &memo.list {
                    TabList::People(people) => people.len(),
                    TabList::Channels(channels) => channels.len(),
                    TabList::UserGroups(groups) => groups.len(),
                };
                (
                    count,
                    memo.needle.is_empty(),
                    memo.show_disabled,
                    memo.disabled_count,
                )
            } else {
                (0, true, self.show_disabled_groups, 0)
            };
        let shown = count.min(self.visible_limit);
        let has_more = count > shown;
        self.sync_list_state(memo_changed, shown, has_more);
        let tab_row = [
            (DirectoryTab::People, "People", "directory-tab-People"),
            (DirectoryTab::Channels, "Channels", "directory-tab-Channels"),
            (
                DirectoryTab::UserGroups,
                "User groups",
                "directory-tab-UserGroups",
            ),
        ]
        .map(|(tab, label, id)| {
            let active = tab == self.tab;
            div()
                .id(SharedString::from(id))
                .debug_selector(move || id.to_owned())
                .h_full()
                .flex()
                .items_center()
                .px_1()
                .cursor_pointer()
                .text_sm()
                .text_color(if active { foreground } else { muted })
                .when(active, |tab| {
                    tab.font_weight(FontWeight::SEMIBOLD)
                        .border_b_2()
                        .border_color(link)
                })
                .hover(|el| el.text_color(foreground))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.tab != tab {
                        this.tab = tab;
                        this.reset_paging();
                    }
                    cx.notify();
                }))
        });

        let summary_label = self.summary_label(count, disabled_count, show_disabled);

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .h(px(46.))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .font_weight(FontWeight::BOLD)
                            .child(
                                Icon::new(IconName::BookUser)
                                    .text_color(foreground)
                                    .size(px(16.)),
                            )
                            .child("Directory"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .when(tab == DirectoryTab::UserGroups, |row| {
                                row.child(
                                    Button::new("directory-new-usergroup")
                                        .primary()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::Plus)
                                        .label("New user group")
                                        .on_click(move |_, window, cx| {
                                            dispatch_usergroup_action(
                                                UsergroupAction::Create,
                                                window,
                                                cx,
                                            );
                                        }),
                                )
                            })
                            .child(
                                Button::new("directory-close")
                                    .ghost()
                                    .with_size(Size::Small)
                                    .icon(IconName::X)
                                    .tooltip("Close")
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(DirectoryEvent::Close)),
                                    ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .items_stretch()
                    .flex_none()
                    .px_4()
                    .gap_5()
                    .h(px(38.))
                    .border_b_1()
                    .border_color(border)
                    .children(tab_row),
            )
            .child(
                crate::ui::forms::single_line_search_box(&self.filter, cx)
                    .flex_none()
                    .mx_4()
                    .my_2(),
            )
            .child(
                h_flex()
                    .px_4()
                    .pb_1()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().text_color(muted).child(summary_label))
                    .when(
                        tab == DirectoryTab::UserGroups && (disabled_count > 0 || show_disabled),
                        |bar| {
                            bar.child(
                                h_flex()
                                    .id("directory-toggle-disabled-groups")
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .cursor_pointer()
                                    .text_xs()
                                    .bg(if show_disabled {
                                        link.opacity(0.16)
                                    } else {
                                        secondary
                                    })
                                    .text_color(if show_disabled { link } else { muted })
                                    .hover(move |el| {
                                        el.bg(if show_disabled {
                                            link.opacity(0.24)
                                        } else {
                                            secondary_hover
                                        })
                                    })
                                    .child(if show_disabled {
                                        "Hide disabled".to_owned()
                                    } else {
                                        format!("Show disabled ({disabled_count})")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_show_disabled_groups(cx);
                                    })),
                            )
                        },
                    ),
            )
            .child(if count == 0 {
                div()
                    .id("directory-list")
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .debug_selector(|| "directory-empty-state".to_owned())
                            .p_6()
                            .text_sm()
                            .text_color(muted)
                            .child(empty_state_label(tab, needle_empty)),
                    )
                    .into_any_element()
            } else {
                v_flex()
                    .id("directory-list")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_scroll(|_, _, _| crate::perf::record_scroll_activity())
                    .child(
                        list(
                            self.list_state.clone(),
                            cx.processor(|this, ix, _window, cx| this.render_list_row(ix, cx)),
                        )
                        .flex_1()
                        .min_h_0()
                        .w_full(),
                    )
                    .into_any_element()
            })
    }
}

fn empty_state_label(tab: DirectoryTab, needle_empty: bool) -> &'static str {
    if !needle_empty {
        return "Nothing matches your search.";
    }
    match tab {
        DirectoryTab::People => "No people in this workspace yet.",
        DirectoryTab::Channels => "No channels available.",
        DirectoryTab::UserGroups => "No user groups yet.",
    }
}

#[cfg(test)]
mod tests {
    use slackless_core::types::{Conversation, Profile, Team, TeamId, User, Usergroup};

    use super::*;

    #[gpui_kit::gpui::test]
    fn directory_usergroup_overrides_reenable_fixture_disabled_and_prune_joined_on_refresh(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let ws1 = TeamId::from("T1");
        let ws2 = TeamId::from("T2");
        let g_disabled = Usergroup {
            id: UsergroupId::from("S_DIS"),
            handle: "legacy".into(),
            name: "Legacy Team".into(),
            date_delete: 1_700_000_000,
            ..Default::default()
        };
        let g_active = Usergroup {
            id: UsergroupId::from("S_ACT"),
            handle: "infra".into(),
            name: "Infra".into(),
            date_delete: 0,
            ..Default::default()
        };

        let mut fx = crate::fixtures::load();
        fx.teams = vec![Team {
            id: ws1.clone(),
            name: "One".into(),
            domain: "one".into(),
            ..Default::default()
        }];
        fx.set_rail_workspaces(fx.teams.clone());
        fx.usergroups = vec![g_disabled.clone(), g_active.clone()];
        let c_unjoined = ChannelId::from("C_DIR_ONLY");
        fx.directory.push(Conversation {
            id: c_unjoined.clone(),
            name: Some("dir-only".into()),
            is_channel: true,
            is_member: false,
            ..Default::default()
        });
        fx.users_mut().push(User {
            id: UserId::from("U_SEARCH"),
            name: "sara".into(),
            real_name: Some("Sara Search".into()),
            profile: Profile {
                title: Some("Staff Reliability Engineer".into()),
                email: Some("sara@acme.test".into()),
                ..Default::default()
            },
            ..Default::default()
        });

        // 1. `people()` matches title/email and `filter_channels()` includes directory channels.
        assert!(people(&fx, "reliability").contains(&UserId::from("U_SEARCH")));
        assert!(people(&fx, "sara@acme.test").contains(&UserId::from("U_SEARCH")));
        assert!(
            filter_channels(&fx, "dir-only")
                .iter()
                .any(|c| c.id == c_unjoined)
        );

        // 2. Re-enabling a fixture-disabled group (`date_delete > 0`) makes it active immediately,
        //    and disabling in ws2 never leaks into ws1.
        cx.update(|cx| {
            record_usergroup_enabled(&ws1, &g_disabled.id, cx);
            record_usergroup_disabled(ws2.clone(), g_active.clone(), cx);
            let (disabled, edited, enabled) = live_overrides(&ws1, cx).unwrap();
            let (groups, disabled_count) = usergroups(&fx, &disabled, &edited, &enabled, "", false);
            assert_eq!(disabled_count, 0);
            assert!(
                groups
                    .iter()
                    .any(|g| g.id == g_disabled.id && g.date_delete == 0),
                "re-enabled fixture-disabled group must immediately become active"
            );
            assert!(
                groups
                    .iter()
                    .any(|g| g.id == g_active.id && g.date_delete == 0),
                "disabling S_ACT in ws2 must not affect ws1"
            );

            // Reconciling from server clears local enabled/disabled overrides.
            let mut active_from_server = g_disabled.clone();
            active_from_server.date_delete = 0;
            reconcile_usergroups_from_server(&ws1, &[active_from_server], cx);
            let (_, _, enabled_after) = live_overrides(&ws1, cx).unwrap();
            assert!(!enabled_after.contains(&g_disabled.id));
        });

        // 3. `DirectoryView::set_fixtures` clears session-local `joined` when snapshot data changes
        //    so a channel later left never stays stuck as "Joined".
        let fx_arc = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = DirectoryView::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().unwrap();
        view.update(vcx, |v, cx| {
            v.join(c_unjoined.clone(), cx);
            assert!(v.joined.contains(&c_unjoined));

            // Fresh snapshot with distinct data (e.g. after leaving the channel) clears `joined`.
            let next_fx = Arc::new(crate::fixtures::load());
            v.set_fixtures(next_fx, cx);
            assert!(!v.joined.contains(&c_unjoined));
        });

        // 4. Clicking each Directory tab button updates `tab` via its click handler and renders
        //    its corresponding rows; expanding a user group reveals member/channel chips and
        //    clicking chips & action buttons emits OpenProfile, Open, and UsergroupActions.
        let events: std::rc::Rc<std::cell::RefCell<Vec<String>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let ug_actions: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let ug_sub = ug_actions.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&view, move |_, ev: &DirectoryEvent, _| match ev {
                DirectoryEvent::OpenProfile(u) => {
                    ev_sub.borrow_mut().push(format!("profile:{}", u.as_str()));
                }
                DirectoryEvent::Open(c) => {
                    ev_sub.borrow_mut().push(format!("open:{}", c.as_str()));
                }
                _ => {}
            })
            .detach();
            set_usergroup_action_handler(
                move |action, _, _| {
                    let tag = match action {
                        UsergroupAction::Create => "create",
                        UsergroupAction::InspectMembers(_) => "members",
                        UsergroupAction::Edit(_) => "edit",
                        UsergroupAction::AddToChannel(_) => "add_ch",
                        UsergroupAction::Disable(_) => "disable",
                        UsergroupAction::Enable(_) => "enable",
                    };
                    ug_sub.borrow_mut().push(tag);
                },
                cx,
            );
            view.update(cx, |v, cx| {
                let mut fx_ug = crate::fixtures::load();
                let ch0 = fx_ug.channels[0].id.clone();
                let mut g_rich = g_active.clone();
                g_rich.description = Some("On-call engineering".into());
                g_rich.extra.insert(
                    "users".into(),
                    serde_json::json!(["U1", "U2", "U3", "U4", "U5", "U6"]),
                );
                g_rich.extra.insert(
                    "prefs".into(),
                    serde_json::json!({ "channels": [ch0.as_str()] }),
                );
                fx_ug.usergroups = vec![g_rich, g_disabled.clone()];
                v.set_fixtures(Arc::new(fx_ug), cx);
                v.show_disabled_groups = true;
            });
            let _ = window.draw(cx);
        });
        for (selector, expected_tab) in [
            ("directory-tab-Channels", DirectoryTab::Channels),
            ("directory-tab-UserGroups", DirectoryTab::UserGroups),
        ] {
            let pt = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("Directory tab {selector:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
                assert!(
                    view.read(cx).tab == expected_tab,
                    "clicking {selector:?} must switch Directory tab"
                );
            });
        }

        // Expand active user group row -> member & default-channel chips appear and emit events.
        let ug_row_pt = vcx
            .debug_bounds("directory-usergroup-0")
            .expect("active usergroup row must render")
            .center();
        vcx.simulate_click(ug_row_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let mem_pt = vcx
            .debug_bounds("ug-member-0-0")
            .expect("expanded usergroup member chip must render")
            .center();
        vcx.simulate_click(mem_pt, gpui::Modifiers::default());
        let ch_pt = vcx
            .debug_bounds("ug-channel-0-0")
            .expect("expanded usergroup default channel chip must render")
            .center();
        vcx.simulate_click(ch_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(
            events.borrow().iter().any(|e| e.starts_with("profile:")),
            "clicking usergroup member chip must emit OpenProfile, got {:?}",
            events.borrow()
        );
        assert!(
            events.borrow().iter().any(|e| e.starts_with("open:")),
            "clicking usergroup channel chip must emit Open, got {:?}",
            events.borrow()
        );

        // Click all usergroup row action buttons across active + disabled groups.
        for (sel, expected) in [
            ("ug-members-S_ACT", "members"),
            ("ug-edit-S_ACT", "edit"),
            ("ug-add-ch-S_ACT", "add_ch"),
            ("ug-disable-S_ACT", "disable"),
            ("ug-enable-S_DIS", "enable"),
        ] {
            let pt = vcx
                .debug_bounds(sel)
                .unwrap_or_else(|| panic!("usergroup button {sel:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            assert!(
                ug_actions.borrow().contains(&expected),
                "clicking {sel:?} must dispatch {expected}, got {:?}",
                ug_actions.borrow()
            );
        }

        let people_pt = vcx
            .debug_bounds("directory-tab-People")
            .expect("People tab")
            .center();
        vcx.simulate_click(people_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(view.read(cx).tab == DirectoryTab::People);
        });
    }

    #[gpui_kit::gpui::test]
    fn reconcile_usergroups_from_server_clears_enabled_override_when_deleted(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let ws1 = TeamId::from("T1");
        let g_deleted = Usergroup {
            id: UsergroupId::from("S_DEL"),
            handle: "deprecated".into(),
            name: "Deprecated".into(),
            date_delete: 1_700_000_000,
            ..Default::default()
        };
        let mut fx = crate::fixtures::load();
        fx.usergroups = vec![g_deleted.clone()];

        cx.update(|cx| {
            record_usergroup_enabled(&ws1, &g_deleted.id, cx);
            let (_, _, enabled_before) = live_overrides(&ws1, cx).expect("live overrides");
            assert!(enabled_before.contains(&g_deleted.id));

            // Server confirms the group is still deleted (`date_delete > 0`): optimistic override clears.
            reconcile_usergroups_from_server(&ws1, std::slice::from_ref(&g_deleted), cx);
            let (disabled, edited, enabled_after) =
                live_overrides(&ws1, cx).expect("live overrides");
            assert!(
                !enabled_after.contains(&g_deleted.id),
                "reconciling a server-deleted usergroup must clear stale enabled_groups override"
            );
            let (visible, disabled_count) =
                usergroups(&fx, &disabled, &edited, &enabled_after, "", false);
            assert!(visible.is_empty());
            assert_eq!(disabled_count, 1);
        });
    }

    #[gpui_kit::gpui::test]
    fn directory_channel_join_does_not_bubble_and_archived_hides_join(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let c_pub = ChannelId::from("C_DIR_PUB");
        let c_arch = ChannelId::from("C_DIR_ARCH");
        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.directory = vec![
            Conversation {
                id: c_pub.clone(),
                name: Some("aaa-dir-public".into()),
                is_channel: true,
                is_member: false,
                is_archived: false,
                ..Default::default()
            },
            Conversation {
                id: c_arch.clone(),
                name: Some("bbb-dir-archived".into()),
                is_channel: true,
                is_member: false,
                is_archived: true,
                ..Default::default()
            },
        ];

        let fx_arc = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = DirectoryView::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DirectoryView");

        let events: std::rc::Rc<std::cell::RefCell<Vec<String>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        vcx.update(|window, cx| {
            cx.subscribe(&view, move |_, ev: &DirectoryEvent, _| match ev {
                DirectoryEvent::Join(c) => {
                    ev_sub.borrow_mut().push(format!("join:{}", c.as_str()));
                }
                DirectoryEvent::Open(c) => {
                    ev_sub.borrow_mut().push(format!("open:{}", c.as_str()));
                }
                _ => {}
            })
            .detach();
            view.update(cx, |v, cx| {
                v.tab = DirectoryTab::Channels;
                cx.notify();
            });
            let _ = window.draw(cx);
        });

        assert!(
            vcx.debug_bounds("directory-join-C_DIR_ARCH").is_none(),
            "archived unjoined channel must render no Join button in Directory"
        );
        assert!(
            vcx.debug_bounds("directory-join-C_DIR_ARCH-archived")
                .is_some(),
            "archived channel must render Archived badge in Directory"
        );

        let join_pt = vcx
            .debug_bounds("directory-join-C_DIR_PUB")
            .expect("public unjoined channel must render Join button in Directory")
            .center();
        vcx.simulate_click(join_pt, gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            &["join:C_DIR_PUB"],
            "clicking Directory Join button must emit only Join and not bubble to Open"
        );
    }

    #[gpui_kit::gpui::test]
    fn directory_people_excludes_deleted_bots_apps_and_paginates_with_show_more(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.users_mut().clear();
        let deleted_id = UserId::from("U_DELETED");
        let bot_id = UserId::from("U_BOT");
        let app_id = UserId::from("U_APP");
        fx.users_mut().extend([
            User {
                id: deleted_id.clone(),
                name: "former".into(),
                real_name: Some("Former Employee".into()),
                deleted: true,
                ..Default::default()
            },
            User {
                id: bot_id.clone(),
                name: "opsbot".into(),
                real_name: Some("Ops Bot".into()),
                is_bot: true,
                ..Default::default()
            },
            User {
                id: app_id.clone(),
                name: "syncapp".into(),
                real_name: Some("Sync App".into()),
                is_app_user: true,
                ..Default::default()
            },
        ]);
        for i in 0..65 {
            fx.users_mut().push(User {
                id: UserId::from(format!("U_ACT_{i:02}")),
                name: format!("person{i:02}"),
                real_name: Some(format!("Active Person {i:02}")),
                ..Default::default()
            });
        }

        let matched = people(&fx, "");
        assert_eq!(
            matched.len(),
            65,
            "people() must include all 65 active users and exclude deleted/bot/app accounts"
        );
        assert!(!matched.contains(&deleted_id));
        assert!(!matched.contains(&bot_id));
        assert!(!matched.contains(&app_id));

        let fx_arc = Arc::new(fx);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let win = cx.open_window(::gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = DirectoryView::new(fx_arc.clone(), window, cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DirectoryView");
        let mut vcx = ::gpui::VisualTestContext::from_window(win.into(), cx);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert_eq!(v.visible_limit, PAGE_SIZE);
            assert_eq!(v.summary_label(65, 0, false), "Showing 50 of 65");
            assert_eq!(v.list_state.item_count(), PAGE_SIZE + 1);
        });
        assert!(
            vcx.debug_bounds("directory-person-0").is_some(),
            "first person row must render at top"
        );
        assert!(
            vcx.debug_bounds("directory-person-50").is_none(),
            "51st person row must not render before clicking Show more"
        );

        // Scroll to the bottom so row 49 and "Show more" sit inside the viewport, then click it.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.list_state.scroll_to_end();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("directory-person-49").is_some(),
            "50th person row must render before clicking Show more"
        );
        assert!(
            vcx.debug_bounds("directory-person-50").is_none(),
            "51st person row must not render before clicking Show more"
        );
        let show_more_pt = vcx
            .debug_bounds("directory-show-more")
            .expect("Show more button bounds after scroll")
            .center();
        vcx.simulate_click(show_more_pt, gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert_eq!(v.visible_limit, PAGE_SIZE * 2);
            assert_eq!(v.summary_label(65, 0, false), "65 results");
            assert_eq!(v.list_state.item_count(), 65);
        });
        assert!(
            vcx.debug_bounds("directory-person-50").is_some(),
            "clicking Show more must expand past row 50"
        );
        assert!(
            vcx.debug_bounds("directory-show-more").is_none(),
            "Show more button must hide once all results are visible"
        );
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.list_state.scroll_to_end();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("directory-person-64").is_some(),
            "clicking Show more must reveal all 65 active users"
        );

        // Switching tabs resets visible_limit back to PAGE_SIZE.
        let ch_tab_pt = vcx
            .debug_bounds("directory-tab-Channels")
            .expect("Channels tab")
            .center();
        vcx.simulate_click(ch_tab_pt, gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).visible_limit, PAGE_SIZE);
        });
    }

    #[gpui_kit::gpui::test]
    fn directory_live_reload_preserves_paging_for_same_workspace_and_resets_on_team_switch(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let build_workspace = |team_id: &str, count: usize| {
            let mut fx = crate::fixtures::load();
            fx.teams = vec![Team {
                id: TeamId::from(team_id),
                name: team_id.into(),
                domain: team_id.to_lowercase(),
                ..Default::default()
            }];
            fx.set_rail_workspaces(fx.teams.clone());
            fx.users_mut().clear();
            for i in 0..count {
                fx.users_mut().push(User {
                    id: UserId::from(format!("U_{team_id}_{i:02}")),
                    name: format!("person{i:02}"),
                    real_name: Some(format!("Person {i:02}")),
                    ..Default::default()
                });
            }
            Arc::new(fx)
        };

        let fx_t1_initial = build_workspace("T1", 65);
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let initial_in = fx_t1_initial.clone();
        let win = cx.open_window(::gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = DirectoryView::new(initial_in.clone(), window, cx);
            *slot.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        });
        let view = mounted.borrow_mut().take().expect("DirectoryView");
        let mut vcx = ::gpui::VisualTestContext::from_window(win.into(), cx);

        // Expand past the first page of 50 rows.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.visible_limit = PAGE_SIZE * 2;
                cx.notify();
            });
            let _ = window.draw(cx);
            assert_eq!(view.read(cx).visible_limit, PAGE_SIZE * 2);
        });

        // Reloading a brand-new `Arc<Fixtures>` for the same workspace team (e.g. after a live
        // snapshot update or channel Join) must recompute rows WITHOUT collapsing `visible_limit`.
        let fx_t1_reloaded = build_workspace("T1", 66);
        assert!(
            !fx_t1_initial.shares_data(&fx_t1_reloaded),
            "reloaded snapshot must have distinct WorkspaceData Arc"
        );
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.set_fixtures(fx_t1_reloaded.clone(), cx));
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert_eq!(
                v.visible_limit,
                PAGE_SIZE * 2,
                "same-workspace snapshot reload must preserve expanded visible_limit"
            );
            assert_eq!(v.list_state.item_count(), 66);
            view.update(cx, |v, cx| {
                v.list_state.scroll_to_end();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("directory-person-65").is_some(),
            "reloaded same-workspace snapshot must render newly added 66th person without collapsing"
        );

        // Switching to a different workspace team resets paging back to PAGE_SIZE.
        let fx_t2 = build_workspace("T2", 65);
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| v.set_fixtures(fx_t2.clone(), cx));
            let _ = window.draw(cx);
            assert_eq!(
                view.read(cx).visible_limit,
                PAGE_SIZE,
                "switching to a different workspace team must reset visible_limit to PAGE_SIZE"
            );
        });
        assert!(
            vcx.debug_bounds("directory-person-50").is_none(),
            "workspace switch must reset rendered rows back to the first page"
        );
    }

    #[gpui_kit::gpui::test]
    fn directory_filter_does_not_insert_newline_on_enter(cx: &mut gpui_kit::TestAppContext) {
        use ::gpui::Focusable as _;
        use gpui_kit::component::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let fx = Arc::new(crate::fixtures::load());
        let slot: Rc<RefCell<Option<Entity<DirectoryView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = DirectoryView::new(fx.clone(), window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("DirectoryView");

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let focus = view.read(cx).filter.read(cx).focus_handle(cx);
            focus.focus(window, cx);
            let _ = window.draw(cx);
        });
        vcx.simulate_input("alice");
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        vcx.read(|cx| {
            let val = view.read(cx).filter.read(cx).value();
            assert_eq!(val, "alice");
            assert!(
                !val.contains('\n'),
                "pressing Enter in DirectoryView filter must not insert a newline; got {val:?}"
            );
        });
    }

    #[gpui_kit::gpui::test]
    fn directory_rollback_joins_clears_joined_and_empty_usergroups_uses_tab_empty_label(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::component::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let c_unjoined = ChannelId::from("C_ROLLBACK");
        let mut fx = crate::fixtures::load();
        fx.channels.clear();
        fx.usergroups.clear();
        fx.directory = vec![Conversation {
            id: c_unjoined.clone(),
            name: Some("rollback-channel".into()),
            is_channel: true,
            is_member: false,
            is_archived: false,
            ..Default::default()
        }];
        let fx_arc = Arc::new(fx);

        let slot: Rc<RefCell<Option<Entity<DirectoryView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let view = DirectoryView::new(fx_arc.clone(), window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("DirectoryView");

        // 1. Optimistic join marks the channel joined; rollback_joins clears it and restores Join button.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.tab = DirectoryTab::Channels;
                v.join(c_unjoined.clone(), cx);
                assert!(v.joined.contains(&c_unjoined));
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("directory-join-C_ROLLBACK").is_none(),
            "optimistically joined channel should hide Join button before rollback"
        );

        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.rollback_joins(cx);
                assert!(v.joined.is_empty());
            });
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("directory-join-C_ROLLBACK").is_some(),
            "rollback_joins must restore the Join button"
        );

        // 2. Empty UserGroups tab with empty query uses tab-appropriate empty copy (not search copy).
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.tab = DirectoryTab::UserGroups;
                cx.notify();
            });
            let _ = window.draw(cx);
            let v = view.read(cx);
            let memo = v.memo.as_ref().expect("DirectoryMemo computed");
            assert!(memo.needle.is_empty());
            assert!(matches!(&memo.list, TabList::UserGroups(groups) if groups.is_empty()));
        });
        assert!(
            vcx.debug_bounds("directory-empty-state").is_some(),
            "empty UserGroups tab must render empty state"
        );
        assert_eq!(
            empty_state_label(DirectoryTab::People, true),
            "No people in this workspace yet."
        );
        assert_eq!(
            empty_state_label(DirectoryTab::Channels, true),
            "No channels available."
        );
        assert_eq!(
            empty_state_label(DirectoryTab::UserGroups, true),
            "No user groups yet."
        );
        assert_eq!(
            empty_state_label(DirectoryTab::UserGroups, false),
            "Nothing matches your search."
        );
    }

    #[gpui_kit::gpui::test]
    fn directory_clear_for_workspace_resets_filter_group_state_joins_and_paging(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::component::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let build_workspace = |team_id: &str, count: usize| {
            let mut fx = crate::fixtures::load();
            fx.teams = vec![Team {
                id: TeamId::from(team_id),
                name: team_id.into(),
                domain: team_id.to_lowercase(),
                ..Default::default()
            }];
            fx.set_rail_workspaces(fx.teams.clone());
            fx.users_mut().clear();
            for i in 0..count {
                fx.users_mut().push(User {
                    id: UserId::from(format!("U_{team_id}_{i:02}")),
                    name: format!("person{i:02}"),
                    real_name: Some(format!("Person {i:02}")),
                    ..Default::default()
                });
            }
            Arc::new(fx)
        };

        let fx_t1 = build_workspace("T_CLEAR_1", 65);
        let fx_t2 = build_workspace("T_CLEAR_2", 65);

        let slot: Rc<RefCell<Option<Entity<DirectoryView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let fx_in = fx_t1.clone();
        let win = cx.open_window(::gpui::size(px(800.), px(640.)), move |window, cx| {
            let view = DirectoryView::new(fx_in, window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("DirectoryView");
        let mut vcx = ::gpui::VisualTestContext::from_window(win.into(), cx);

        // Dirty every workspace-scoped UI field in workspace 1.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.filter
                    .update(cx, |s, cx| s.set_value("person", window, cx));
                v.expanded_group = Some("S_LEAK".into());
                v.show_disabled_groups = true;
                v.join(ChannelId::from("C_LEAK"), cx);
                cx.notify();
            });
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.visible_limit = PAGE_SIZE * 2;
                cx.notify();
            });
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.list_state.scroll_to_end();
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert_eq!(v.filter.read(cx).value(), "person");
            assert_eq!(v.expanded_group.as_deref(), Some("S_LEAK"));
            assert!(v.show_disabled_groups);
            assert!(v.joined.contains(&ChannelId::from("C_LEAK")));
            assert!(v.memo.is_some());
            assert_eq!(v.visible_limit, PAGE_SIZE * 2);
            assert!(v.list_state.logical_scroll_top().item_ix > 0);
        });

        // Switching workspace via `clear_for_workspace` must reset all workspace-scoped state.
        vcx.update(|window, cx| {
            view.update(cx, |v, cx| {
                v.clear_for_workspace(fx_t2.clone(), window, cx);
            });
            let v = view.read(cx);
            assert_eq!(v.filter.read(cx).value(), "");
            assert_eq!(v.expanded_group, None);
            assert!(!v.show_disabled_groups);
            assert!(v.joined.is_empty());
            assert!(v.memo.is_none());
            assert_eq!(v.visible_limit, PAGE_SIZE);
            assert_eq!(
                v.list_state.logical_scroll_top(),
                gpui::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                }
            );
            assert_eq!(v.workspace, workspace_identity(&fx_t2));

            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("directory-person-0").is_some(),
            "first person row of incoming workspace must render at top"
        );
        assert!(
            vcx.debug_bounds("directory-person-50").is_none(),
            "clear_for_workspace must reset pagination back to first page"
        );
    }

    #[gpui::test]
    fn directory_virtualizes_large_people_channels_and_preserves_scroll_on_usergroup_expand(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::component::Root;
        use std::cell::RefCell;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        fx.users_mut().clear();
        for i in 0..260 {
            fx.users_mut().push(User {
                id: UserId::from(format!("U_V_{i:03}")),
                name: format!("user{i:03}"),
                real_name: Some(format!("Virtual User {i:03}")),
                ..Default::default()
            });
        }
        fx.channels.clear();
        fx.directory.clear();
        for i in 0..260 {
            fx.channels.push(Conversation {
                id: ChannelId::from(format!("C_V_{i:03}")),
                name: Some(format!("chan-{i:03}")),
                is_channel: true,
                is_member: true,
                ..Default::default()
            });
        }
        fx.usergroups.clear();
        for i in 0..60 {
            let mut g = Usergroup {
                id: UsergroupId::from(format!("S_V_{i:03}")),
                handle: format!("team-{i:03}"),
                name: format!("Team {i:03}"),
                date_delete: 0,
                ..Default::default()
            };
            if i == 15 {
                g.description = Some("Variable-height expanded group".into());
                g.extra.insert(
                    "users".into(),
                    serde_json::json!([
                        "U_V_000", "U_V_001", "U_V_002", "U_V_003", "U_V_004", "U_V_005",
                        "U_V_006", "U_V_007"
                    ]),
                );
                g.extra.insert(
                    "prefs".into(),
                    serde_json::json!({ "channels": ["C_V_000", "C_V_001", "C_V_002"] }),
                );
            }
            fx.usergroups.push(g);
        }

        let fx_arc = Arc::new(fx);
        let slot: Rc<RefCell<Option<Entity<DirectoryView>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let win = cx.open_window(gpui::size(px(800.), px(520.)), move |window, cx| {
            let view = DirectoryView::new(fx_arc.clone(), window, cx);
            *slot_in.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let view = slot.borrow_mut().take().expect("DirectoryView");
        let mut vcx = gpui::VisualTestContext::from_window(win.into(), cx);

        // 1. People tab with 260 visible users builds only visible rows + overdraw per frame.
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.visible_limit = 300;
                cx.notify();
            });
            let _ = window.draw(cx);
            view.read(cx).rendered_row_builds.set(0);
            view.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert_eq!(v.list_state.item_count(), 260);
            let builds = v.rendered_row_builds.get();
            assert!(
                builds > 0 && builds < 40,
                "People list with 260 rows must stay O(visible); built {builds} rows"
            );
            assert!(v.list_state.bounds_for_item(0).is_some());
            assert!(v.list_state.bounds_for_item(259).is_none());
        });
        assert!(vcx.debug_bounds("directory-person-0").is_some());
        assert!(vcx.debug_bounds("directory-person-259").is_none());

        // 2. Channels tab with 260 visible channels also builds only visible rows per frame.
        let ch_tab_pt = vcx
            .debug_bounds("directory-tab-Channels")
            .expect("Channels tab")
            .center();
        vcx.simulate_click(ch_tab_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.visible_limit = 300;
                cx.notify();
            });
            let _ = window.draw(cx);
            view.read(cx).rendered_row_builds.set(0);
            view.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert_eq!(v.list_state.item_count(), 260);
            let builds = v.rendered_row_builds.get();
            assert!(
                builds > 0 && builds < 40,
                "Channels list with 260 rows must stay O(visible); built {builds} rows"
            );
            assert!(v.list_state.bounds_for_item(0).is_some());
            assert!(v.list_state.bounds_for_item(259).is_none());
        });

        // 3. User groups tab: scroll down, expand group 15 -> variable-height details render
        //    cleanly without losing scroll position.
        let ug_tab_pt = vcx
            .debug_bounds("directory-tab-UserGroups")
            .expect("UserGroups tab")
            .center();
        vcx.simulate_click(ug_tab_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        let (top_before, collapsed_height) = vcx.update(|window, cx| {
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.visible_limit = 100;
                cx.notify();
            });
            let _ = window.draw(cx);
            view.update(cx, |v, cx| {
                v.list_state.scroll_to(gpui::ListOffset {
                    item_ix: 12,
                    offset_in_item: px(10.),
                });
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            let v = view.read(cx);
            let top = v.list_state.logical_scroll_top();
            assert_eq!(top.item_ix, 12);
            let bounds = v
                .list_state
                .bounds_for_item(15)
                .expect("group 15 must be visible after scrolling to item 12");
            (top, bounds.size.height)
        });

        let ug15_bounds = vcx
            .debug_bounds("directory-usergroup-15")
            .expect("group 15 header bounds");
        let ug15_pt = gpui::point(ug15_bounds.origin.x + px(80.), ug15_bounds.center().y);
        vcx.simulate_click(ug15_pt, gpui::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let v = view.read(cx);
            assert!(
                v.is_group_expanded("S_V_015"),
                "clicking group 15 must expand it"
            );
            let top_after = v.list_state.logical_scroll_top();
            assert_eq!(
                top_after, top_before,
                "expanding a user group must preserve scroll position"
            );
            let expanded_bounds = v
                .list_state
                .bounds_for_item(15)
                .expect("expanded group 15 must remain measured and visible");
            assert!(
                expanded_bounds.size.height > collapsed_height,
                "expanded user group must grow beyond collapsed height ({:?} vs {:?})",
                expanded_bounds.size.height,
                collapsed_height
            );
        });
        assert!(
            vcx.debug_bounds("ug-member-15-0").is_some(),
            "expanded user group member chips must render without clipping"
        );
        assert!(
            vcx.debug_bounds("ug-channel-15-0").is_some(),
            "expanded user group default channel chips must render without clipping"
        );
    }
}
