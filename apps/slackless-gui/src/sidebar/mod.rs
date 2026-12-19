//! Left sidebar: Slack's workspace switcher column, the tab rail with the nav stack (Home /
//! DMs / Activity / Files / To-dos / Admin) and control strip (create, focus mode, avatar),
//! which the root places itself ([`Sidebar::workspace_switcher`], [`Sidebar::tab_rail`]), and
//! this view's list column: collapsible Channels / Direct messages sections with unread and
//! mention count pills (gpui-kit-guide section 3). In focus mode the list drops its bolding
//! and counts for Slack's subtle dots. Counts are derived from the fixture
//! history so fixture mode renders exactly what live mode will feed it.
//!
//! The rail's DMs destination swaps the list for the DM inbox (a "Direct
//! messages" header with Slack's Unreads filter toggle and a "Find a DM…" field over every
//! DM with its presence/group avatar, bold name, relative stamp and latest-message preview);
//! the Activity destination is a full-width page the root renders beside the rail, so the
//! sidebar shows only the rail while it is active ([`crate::activity`]); the Files
//! destination swaps the list for Slack's Files list column (a "Files" header over the All
//! files, Canvases and Lists rows), whose pages the root renders in the main area
//! ([`crate::files_page`]); Home shows the
//! Unreads, Threads, Huddles, Drafts & sent, Saved and Directories rows above the sections
//! and an "Add channels" row that asks the root to open the channel browser.
//! [`Sidebar::badge_count`] is the dock badge: unread activity (pushed by the root from the
//! live feed) plus unread DMs.
//!
//! Slack's floating "More unreads" pill rides the list's bottom (or top) edge whenever
//! unread rows sit outside the scrolled view: the sidebar's primary colors while any hidden
//! row carries mentions, otherwise a neutral raised chip; a click scrolls the next hidden
//! unread row into view.
//!
//! Everything visual comes from the theme's sidebar palette (`sidebar*` tokens); selected
//! rows use `sidebar_accent`, hover rows the theme's neutral hover wash (`accent`). The only
//! derived colors are opacity steps of `sidebar_foreground` for idle rows and icons.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::component::WindowExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::gpui::{
    AppContext as _, Context, Entity, EventEmitter, Pixels, Point, ScrollHandle, SharedString,
    Subscription, Task, Window, point, px,
};
use slackless_core::NotifyLevel;
use slackless_core::types::{ChannelId, ChannelSection, Conversation, Message};

use crate::files_page::FilesSection;
use crate::fixtures::Fixtures;
use crate::sidebar_menu::{SectionFilter, SectionFormEvent, SectionNameForm, SectionSort};
use crate::status::SelfState;

mod dms;
mod helpers;
mod home;
mod rail;
mod render;
mod sections;
#[cfg(test)]
mod tests;
mod types;
mod unread;

use helpers::*;
pub(crate) use helpers::{count_pill, mentions_user, team_initials, tooltip_arrow};
pub(crate) use types::NavItem;
use types::Unread;
pub use types::{HomePage, HomePrefs, NavPrefs, SidebarEvent, WorkspaceBadge};

pub(crate) const SWITCHER_WIDTH: f32 = 60.;
/// Slack's tab rail.
pub(super) const TAB_RAIL_WIDTH: f32 = 70.;

pub struct Sidebar {
    pub(super) fixtures: Arc<Fixtures>,
    pub(super) selected: ChannelId,
    /// When a Home shortcut page (Unreads, Threads, Huddles, Drafts, Saved, Directories) is
    /// open, that row carries the sidebar selection highlight instead of `selected`.
    pub(super) active_home_page: Option<HomePage>,
    pub(super) active_workspace: usize,
    pub(super) active_nav: NavItem,
    /// The Files list column's selected row: the page the Files view shows.
    pub(super) files_section: FilesSection,
    /// Each rail destination's list scroll, restored when the reader comes back to it.
    pub(super) nav_offsets: HashMap<NavItem, Point<Pixels>>,
    /// Keys of the collapsed sidebar sections.
    pub(super) collapsed: HashSet<SharedString>,
    /// Conversations read in this session since Slack's counts were taken.
    pub(super) read: HashSet<ChannelId>,
    /// Conversations explicitly marked unread while open, so [`Self::unread_in`] does not
    /// suppress their unread state until they are re-selected, marked read, or workspace-switched.
    pub(super) explicit_unread: HashSet<ChannelId>,
    /// The "Find a conversation…" field above the sections.
    pub(super) find: Entity<InputState>,
    /// The "Find a conversation…" query, trimmed and lowercased; empty lists everything.
    pub(super) find_query: String,
    /// The DM list's "Find a DM…" field.
    pub(super) dm_find: Entity<InputState>,
    /// The DM list's "Find a DM…" query, trimmed and lowercased; empty lists every DM.
    pub(super) dm_find_query: String,
    /// Live mode: DMs' newest messages read from the store since the last snapshot (a send,
    /// an arrival, an edit or a deletion), fresher than the snapshot's `latest`; `None`: the
    /// DM has no message left.
    pub(super) fresh_latest: HashMap<ChannelId, Option<Message>>,
    /// Slack's thread state (`client.counts`): whether followed threads have unread replies,
    /// and how many of those mention you.
    pub(super) threads_unread: (bool, u32),
    /// The DM list's "Unreads" toggle: only DMs with unread messages.
    pub(super) dm_unreads_only: bool,
    /// Channels joined from the channel browser this session, listed after the fixtures'.
    pub(super) joined: Vec<Conversation>,
    /// Conversations with a live huddle and their active participants; their rows carry
    /// Slack's avatar + headphones count pill.
    pub(super) huddles: HashMap<ChannelId, Vec<slackless_core::types::UserId>>,
    /// Whether the signed-in user is currently in a live huddle (draws the rail avatar capsule).
    pub(super) self_in_huddle: bool,
    /// Saved drafts, shown on the "Drafts & sent" row.
    pub(super) draft_count: usize,
    /// In-progress Later items, shown on the "Later" row.
    pub(super) later_count: usize,
    /// The gear menu is open (a scrim covers the sidebar list under it).
    pub(super) settings_menu_open: bool,
    /// Slack's "Active only" sidebar filter (Slack's default): hide dormant conversations.
    pub(super) active_only: bool,
    /// Per-section list filters and sorts (Slack keeps them per section too, in its
    /// `channel_sections` pref); a section without an entry follows [`Self::active_only`]
    /// and the built-in sort. Session-local, like Slack's until it syncs them.
    pub(super) section_filters: HashMap<SharedString, SectionFilter>,
    pub(super) section_sorts: HashMap<SharedString, SectionSort>,
    /// Fixture mode's section overlay: sections renamed, moved into, created or deleted
    /// locally this session, seeded from the fixtures on first change (`None`: pristine).
    /// Live sections arrive via the store and never touch this.
    pub(super) local_sections: Option<Vec<ChannelSection>>,
    /// Monotonic counter for locally created fixture section IDs (`LLOCAL1`, `LLOCAL2`, …)
    /// so create -> create -> delete -> create never reuses or collides an ID.
    pub(super) next_local_section_id: u64,
    /// Locally starred conversations when the workspace has no server `SectionKind::Stars` (`F-CORE-019`).
    pub(super) local_starred: HashSet<ChannelId>,
    /// Stars asked of Slack (`stars.add` / `stars.remove`): the person's last click, shown at
    /// once, and how many of the channel's star writes Slack has not answered yet.
    pub(super) pending_star: HashMap<ChannelId, (bool, u32)>,
    /// Fixture mode's notification-level overrides (a live write lands through the store's
    /// prefs on the next snapshot).
    pub(super) notify_override: HashMap<ChannelId, NotifyLevel>,
    /// The Home list's conversation rows as last laid out, top to bottom, each with whether
    /// it is unread: what Opt+Up/Down and Opt+Shift+Up/Down step through ([`Self::step`]).
    pub(super) rows: RefCell<Vec<(ChannelId, bool)>>,
    /// The first actually rendered conversation ID of each non-empty visible Home section,
    /// in exact top-to-bottom visual order: what [`Self::step_section`] steps across.
    pub(super) section_heads: RefCell<Vec<ChannelId>>,
    /// Monotonic revision bumped whenever state driving the rail's unread dots changes,
    /// paired with a cached `(rev, home_dot, dm_dot)` tuple so `tab_rail(&self)` stays O(1).
    pub(super) unread_rev: u64,
    pub(super) rail_dots_cache: Cell<Option<(u64, bool, bool)>>,
    /// The open "More conversations" popover.
    pub(in crate::sidebar) section_search: Option<SectionSearch>,
    /// Whether the press on a "More conversations" button found its popover open: the press
    /// closes it, so the click that follows must not open it again.
    pub(super) search_was_open: bool,
    /// What the "Create a channel section" dialog builds when it confirms: a plain
    /// section, a rename of `id`, or a new section that `channel` moves into.
    pub(in crate::sidebar) section_form_mode: SectionFormMode,
    /// The "Create a channel section" dialog body.
    pub(super) section_form: Entity<SectionNameForm>,
    /// Tracks the sidebar list's scroll state; the "More unreads" pills read which unread
    /// rows the scroll offset carries out of view.
    pub(super) scroll: ScrollHandle,
    /// Last rendered unread row indices & hidden-unread pill pair, so scroll events only
    /// trigger a full sidebar re-render when a pill actually appears, changes, or disappears.
    pub(super) last_unread_rows: Vec<(usize, bool)>,
    pub(in crate::sidebar) last_hidden_pills: (Option<HiddenUnreads>, Option<HiddenUnreads>),
    /// The "More unreads" scroll in flight, eased one frame per render.
    pub(in crate::sidebar) scroll_anim: Option<ScrollAnim>,
    /// The Slack Connect row whose organizations tooltip is showing, and the row whose
    /// tooltip waits out the hover delay (dropping the task cancels it).
    pub(super) org_tip: Option<ChannelId>,
    pub(super) org_tip_delay: Option<(ChannelId, Task<()>)>,
    /// Unread Activity rows (the root pushes the live feed's count; fixture mode derives
    /// it), for the rail tile and the dock badge.
    pub(super) activity_unread: u32,
    /// Per-workspace unread / mention badges shown on the workspace switcher rail tiles.
    pub(super) workspace_badges: Vec<WorkspaceBadge>,
    /// Navigation rail visibility and label style from Preferences -> Navigation.
    pub(super) nav_prefs: NavPrefs,
    /// Home sidebar filter, sort, photo, and row-density preferences from Preferences -> Home.
    pub(super) home_prefs: HomePrefs,
    /// Comma-separated VIP handles/names/IDs from Preferences -> Notifications (`F-SHELL-058`).
    pub(super) vip_users: String,
    /// The signed-in user's status and presence, for the rail avatar.
    pub(super) self_state: SelfState,
    /// The pointer is over the focus button / the focus card.
    pub(super) focus_hover: (bool, bool),
    /// Debounced hover-prefetch timer for inactive conversation rows (dropping cancels it).
    pub(super) hover_prefetch: Option<Task<()>>,
    pub(super) _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SidebarEvent> for Sidebar {}

impl Sidebar {
    pub fn new(
        fixtures: Arc<Fixtures>,
        selected: ChannelId,
        window: &mut Window,
        cx: &mut gpui_kit::gpui::App,
    ) -> Entity<Sidebar> {
        cx.new(|cx| {
            let find = cx.new(|cx| InputState::new(window, cx));
            let dm_find = cx.new(|cx| InputState::new(window, cx));
            let section_form = SectionNameForm::new(window, cx);
            let collapsed = fixtures
                .collapsed_sections
                .iter()
                .cloned()
                .map(SharedString::from)
                .collect();
            let subscriptions = vec![
                cx.subscribe(
                    &find,
                    |this: &mut Sidebar, find, event: &InputEvent, cx| match event {
                        InputEvent::Change => {
                            let next = find.read(cx).value().trim().to_lowercase();
                            if this.find_query != next {
                                this.find_query = next;
                                cx.notify();
                            }
                        }
                        InputEvent::PressEnter {
                            secondary: false, ..
                        } => {
                            if let Some(top) = this.top_find_match(false) {
                                this.select_row(top, cx);
                            }
                        }
                        _ => {}
                    },
                ),
                cx.subscribe(
                    &dm_find,
                    |this: &mut Sidebar, find, event: &InputEvent, cx| match event {
                        InputEvent::Change => {
                            let next = find.read(cx).value().trim().to_lowercase();
                            if this.dm_find_query != next {
                                this.dm_find_query = next;
                                cx.notify();
                            }
                        }
                        InputEvent::PressEnter {
                            secondary: false, ..
                        } => {
                            if let Some(top) = this.top_find_match(true) {
                                this.select_row(top, cx);
                            }
                        }
                        _ => {}
                    },
                ),
                cx.subscribe_in(
                    &section_form,
                    window,
                    |sidebar: &mut Sidebar, _, event: &SectionFormEvent, window, cx| {
                        let SectionFormEvent::Create(name) = event;
                        window.close_dialog(cx);
                        match std::mem::replace(
                            &mut sidebar.section_form_mode,
                            SectionFormMode::Create,
                        ) {
                            SectionFormMode::Create => {
                                cx.emit(SidebarEvent::CreateSection { name: name.clone() });
                            }
                            SectionFormMode::Rename(section) => {
                                cx.emit(SidebarEvent::RenameSection {
                                    section,
                                    name: name.clone(),
                                });
                            }
                            SectionFormMode::CreateWithChannel(channel) => {
                                cx.emit(SidebarEvent::CreateSectionWithChannel {
                                    name: name.clone(),
                                    channel,
                                });
                            }
                        }
                    },
                ),
            ];
            Sidebar {
                fixtures,
                selected,
                active_home_page: None,
                active_workspace: 0,
                active_nav: NavItem::Home,
                files_section: FilesSection::All,
                nav_offsets: HashMap::new(),
                collapsed,
                read: HashSet::new(),
                explicit_unread: HashSet::new(),
                find_query: String::new(),
                find,
                dm_find,
                dm_find_query: String::new(),
                fresh_latest: HashMap::new(),
                threads_unread: (false, 0),
                dm_unreads_only: false,
                joined: Vec::new(),
                huddles: HashMap::new(),
                self_in_huddle: false,
                draft_count: 0,
                later_count: 0,
                settings_menu_open: false,
                active_only: true,
                section_filters: HashMap::new(),
                section_sorts: HashMap::new(),
                local_sections: None,
                next_local_section_id: 1,
                local_starred: HashSet::new(),
                pending_star: HashMap::new(),
                notify_override: HashMap::new(),
                rows: RefCell::default(),
                section_heads: RefCell::default(),
                unread_rev: 0,
                rail_dots_cache: Cell::new(None),
                section_search: None,
                search_was_open: false,
                section_form_mode: SectionFormMode::Create,
                section_form,
                scroll: ScrollHandle::new(),
                last_unread_rows: Vec::new(),
                last_hidden_pills: (None, None),
                scroll_anim: None,
                org_tip: None,
                org_tip_delay: None,
                activity_unread: 0,
                workspace_badges: Vec::new(),
                nav_prefs: NavPrefs::default(),
                home_prefs: HomePrefs::default(),
                vip_users: String::new(),
                self_state: SelfState::default(),
                focus_hover: (false, false),
                hover_prefetch: None,
                _subscriptions: subscriptions,
            }
        })
    }

    /// Live refresh: draw `fixtures` while keeping the reader's scroll, collapsed sections and
    /// read marks. A changed collapse pref from Slack still lands.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        // Slack's sections as they now are settle every star it has answered; one still waiting
        // for Slack keeps showing the person's last click. Once Slack returns a server Stars
        // section, drop any fallback local_starred entries so server state is authoritative.
        self.pending_star.retain(|_, (_, in_flight)| *in_flight > 0);
        if fixtures
            .sections
            .iter()
            .any(|s| s.kind == slackless_core::types::SectionKind::Stars)
        {
            self.local_starred.clear();
        }
        if fixtures.collapsed_sections != self.fixtures.collapsed_sections {
            for added in fixtures
                .collapsed_sections
                .difference(&self.fixtures.collapsed_sections)
            {
                self.collapsed.insert(SharedString::from(added.clone()));
            }
            for removed in self
                .fixtures
                .collapsed_sections
                .difference(&fixtures.collapsed_sections)
            {
                self.collapsed.remove(removed.as_str());
            }
        }
        // The snapshot read the store after every fresher read kept here.
        self.fresh_latest.clear();
        self.fixtures = fixtures;
        self.bump_unread_rev();
        cx.notify();
    }

    pub(super) fn bump_unread_rev(&mut self) {
        self.unread_rev = self.unread_rev.wrapping_add(1);
    }

    /// Clear the Home or DM sidebar filter box and its cached query.
    pub(super) fn clear_find(&mut self, is_dm: bool, window: &mut Window, cx: &mut Context<Self>) {
        if is_dm {
            self.dm_find_query.clear();
            self.dm_find
                .update(cx, |state, cx| state.set_value("", window, cx));
        } else {
            self.find_query.clear();
            self.find
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Update the configured VIP list driving the top-level VIPs sidebar section (`F-SHELL-058`).
    pub fn set_vip_users(&mut self, vip_users: String, cx: &mut Context<Self>) {
        if self.vip_users != vip_users {
            self.vip_users = vip_users;
            cx.notify();
        }
    }

    /// Live mode: Slack's thread counts (unread replies in followed threads, mentions among
    /// them) for the Threads row.
    pub fn set_thread_counts(&mut self, has_unreads: bool, mentions: u32, cx: &mut Context<Self>) {
        if self.threads_unread != (has_unreads, mentions) {
            self.threads_unread = (has_unreads, mentions);
            cx.notify();
        }
    }

    pub fn has_thread_unreads(&self) -> bool {
        self.threads_unread.0 || self.threads_unread.1 > 0
    }

    pub fn thread_mentions(&self) -> u32 {
        self.threads_unread.1
    }

    /// Live mode: `channel`'s newest message as just re-read from the store, so the DM list's
    /// preview, stamp and order follow it before the next snapshot.
    pub fn set_latest(
        &mut self,
        channel: ChannelId,
        latest: Option<Message>,
        cx: &mut Context<Self>,
    ) {
        self.fresh_latest.insert(channel, latest);
        cx.notify();
    }

    /// Mark `channel` selected without emitting (the root opened it from elsewhere).
    pub fn set_selected(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        let cleared_explicit = self.explicit_unread.remove(&channel);
        if self.selected != channel || self.active_home_page.is_some() || cleared_explicit {
            self.selected = channel;
            self.active_home_page = None;
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Highlight one of the Home shortcut rows (Unreads, Threads, …) instead of a channel.
    pub fn set_home_page(&mut self, page: Option<HomePage>, cx: &mut Context<Self>) {
        if self.active_home_page != page {
            self.active_home_page = page;
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Highlight workspace `index` in the rail (the root built this sidebar for it).
    pub fn set_workspace(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.active_workspace != index {
            self.active_workspace = index;
            self.explicit_unread.clear();
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Show a rail destination (keyboard shortcuts; the rail tile and the Unreads row route
    /// Activity through the root, which owns the page).
    pub(crate) fn show_nav(&mut self, item: NavItem, cx: &mut Context<Self>) {
        let leaving_activity = self.active_nav == NavItem::Activity && item != NavItem::Activity;
        self.switch_nav(item, cx);
        if leaving_activity {
            cx.emit(SidebarEvent::LeftActivity);
        }
    }

    /// Move the rail to `item` without announcing it: the root drives this and sets the page
    /// itself, so no deferred `LeftActivity` can pull the column back after a page that
    /// re-entered Activity has already set it.
    fn switch_nav(&mut self, item: NavItem, cx: &mut Context<Self>) {
        // One scroll container serves every destination: each keeps its own position, and a
        // first visit starts at the top.
        self.nav_offsets
            .insert(self.active_nav, self.scroll.offset());
        let offset = self.nav_offsets.get(&item).copied();
        self.scroll
            .set_offset(offset.unwrap_or_else(|| point(px(0.), px(0.))));
        if self.active_nav != item {
            self.bump_unread_rev();
        }
        self.active_nav = item;
        cx.notify();
    }

    /// Leave the Activity or Files destination, whose page owns the main area (a
    /// conversation or another full-column view takes over); nothing to do from any other
    /// destination.
    pub(crate) fn leave_pages(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.active_nav,
            NavItem::Activity | NavItem::Files | NavItem::Agents | NavItem::Todos
        ) {
            self.switch_nav(NavItem::Home, cx);
        }
    }

    /// Current unread Activity count displayed on the rail tile.
    pub fn activity_unread(&self) -> u32 {
        self.activity_unread
    }

    /// Unread Activity rows (the root pushes the live feed's count; fixture mode derives
    /// it), for the rail tile and the dock badge.
    pub fn set_activity_unread(&mut self, count: u32, cx: &mut Context<Self>) {
        if self.activity_unread != count {
            self.activity_unread = count;
            cx.notify();
        }
    }

    pub fn set_draft_count(&mut self, count: usize, cx: &mut Context<Self>) {
        if self.draft_count != count {
            self.draft_count = count;
            cx.notify();
        }
    }

    pub fn set_later_count(&mut self, count: usize, cx: &mut Context<Self>) {
        if self.later_count != count {
            self.later_count = count;
            cx.notify();
        }
    }

    /// Show `channel` as read (the root just marked it read in Slack).
    pub fn mark_read(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        let removed_explicit = self.explicit_unread.remove(&channel);
        let inserted_read = self.read.insert(channel);
        if inserted_read || removed_explicit {
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Allow `channel` to display as unread again (e.g. a new message arrived or it was marked unread).
    pub fn mark_unread(&mut self, channel: &ChannelId, cx: &mut Context<Self>) {
        let removed_read = self.read.remove(channel);
        let inserted_explicit = self.explicit_unread.insert(channel.clone());
        if removed_read || inserted_explicit {
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// The signed-in user's status and presence shown on the rail avatar.
    pub fn set_self_state(&mut self, state: SelfState, cx: &mut Context<Self>) {
        let changed = self.self_state.away != state.away
            || self.self_state.paused_until != state.paused_until
            || self.self_state.focus_until != state.focus_until
            || self.self_state.focus_preset != state.focus_preset
            || self.self_state.paused() != state.paused()
            || self.self_state.focused() != state.focused()
            || self.self_state.status != state.status;
        self.self_state = state;
        if changed {
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Open the workspace gear menu (the demo capture hook; a click does the same).
    pub fn show_settings_menu(&mut self, cx: &mut Context<Self>) {
        if !self.settings_menu_open {
            self.settings_menu_open = true;
            cx.notify();
        }
    }

    /// Update per-workspace unread/mention badges on the workspace switcher rail.
    pub fn set_workspace_badges(&mut self, badges: Vec<WorkspaceBadge>, cx: &mut Context<Self>) {
        if self.workspace_badges != badges {
            self.workspace_badges = badges;
            cx.notify();
        }
    }

    /// Apply Preferences -> Navigation visibility and label style to the left nav rail.
    pub fn set_nav_prefs(&mut self, prefs: NavPrefs, cx: &mut Context<Self>) {
        if self.nav_prefs != prefs {
            self.nav_prefs = prefs;
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Apply Preferences -> Home display, density, and sorting preferences.
    pub fn set_home_prefs(&mut self, prefs: HomePrefs, cx: &mut Context<Self>) {
        if self.home_prefs != prefs {
            self.home_prefs = prefs;
            cx.notify();
        }
    }

    /// Cycle through visible navigation rail tabs (`Ctrl+Tab` / `Ctrl+Shift+Tab`), respecting the
    /// user's configured tab order (`NavPrefs::order`).
    pub fn cycle_nav(&mut self, forward: bool, cx: &mut Context<Self>) {
        let visible: Vec<NavItem> = self
            .nav_prefs
            .ordered_items()
            .into_iter()
            .filter(|&item| {
                !matches!(item, NavItem::Agents | NavItem::Admin) && self.nav_prefs.shows(item)
            })
            .collect();
        if visible.len() < 2 {
            return;
        }
        let pos = visible
            .iter()
            .position(|&item| item == self.active_nav)
            .unwrap_or(0);
        let next = if forward {
            (pos + 1) % visible.len()
        } else {
            (pos + visible.len() - 1) % visible.len()
        };
        let target = visible[next];
        self.show_nav(target, cx);
        match target {
            NavItem::Activity => cx.emit(SidebarEvent::OpenActivity),
            NavItem::Files => cx.emit(SidebarEvent::OpenFiles),
            NavItem::Todos => cx.emit(SidebarEvent::OpenLater),
            NavItem::Agents => cx.emit(SidebarEvent::OpenTools),
            NavItem::Admin => cx.emit(SidebarEvent::OpenAdmin),
            _ => {}
        }
    }

    /// Switch the sidebar back to the Home navigation tab (`Cmd+Shift+H`).
    pub fn show_home(&mut self, cx: &mut Context<Self>) {
        self.show_nav(NavItem::Home, cx);
    }

    /// Replace the map of conversations currently running a live huddle and their participants.
    pub fn set_huddles(
        &mut self,
        huddles: HashMap<ChannelId, Vec<slackless_core::types::UserId>>,
        cx: &mut Context<Self>,
    ) {
        if self.huddles != huddles {
            self.huddles = huddles;
            cx.notify();
        }
    }

    /// Whether the signed-in user is currently inside an active huddle (renders the rail
    /// headphones capsule above the self-avatar, matching official Slack).
    pub fn set_self_in_huddle(&mut self, in_huddle: bool, cx: &mut Context<Self>) {
        if self.self_in_huddle != in_huddle {
            self.self_in_huddle = in_huddle;
            cx.notify();
        }
    }

    /// List a channel joined from the browser under Channels.
    pub fn add_channel(&mut self, conversation: Conversation, cx: &mut Context<Self>) {
        if !self.joined.iter().any(|c| c.id == conversation.id) {
            self.joined.push(conversation);
            self.bump_unread_rev();
            cx.notify();
        }
    }

    /// Clear optimistically joined channels after a `conversations.join` failure.
    pub fn rollback_joins(&mut self, cx: &mut Context<Self>) {
        if !self.joined.is_empty() {
            self.joined.clear();
            self.bump_unread_rev();
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn has_joined(&self, id: &ChannelId) -> bool {
        self.joined.iter().any(|c| c.id == *id)
    }

    pub(crate) fn select_row(&mut self, id: ChannelId, cx: &mut Context<Self>) {
        self.hover_prefetch = None;
        let cleared_explicit = self.explicit_unread.remove(&id);
        if self.selected != id || self.active_home_page.is_some() || cleared_explicit {
            self.bump_unread_rev();
        }
        self.selected = id.clone();
        self.active_home_page = None;
        cx.emit(SidebarEvent::SelectConversation(id));
        cx.notify();
    }

    /// Debounce pointer hover on an inactive conversation row (75ms) before asking the root
    /// to speculatively warm its local history page and author avatars off the UI thread.
    pub(super) fn schedule_hover_prefetch(
        &mut self,
        channel: ChannelId,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if !hovered || self.fixtures.sample || channel == self.selected {
            self.hover_prefetch = None;
            return;
        }
        self.hover_prefetch = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(75))
                .await;
            let _ = this.update(cx, |sidebar, cx| {
                sidebar.hover_prefetch = None;
                if sidebar.selected != channel {
                    cx.emit(SidebarEvent::PrefetchConversation(channel));
                }
            });
        }));
    }

    /// The rail destination the list column shows.
    pub(crate) fn active_nav(&self) -> NavItem {
        self.active_nav
    }
}
