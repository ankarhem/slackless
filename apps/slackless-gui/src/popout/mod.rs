//! Popped-out secondary GPUI windows for a conversation, thread, Activity feed, Saved/Later,
//! Canvas, Files, or native Huddle (`F-CORE-010`, `F-CORE-026`, `F-CORE-109`, `F-SHELL-149`):
//! lightweight native window that observes the main window's live entities for real-time updates
//! and jumps back to the main window when an Activity or Saved item is clicked.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gpui_kit::component::TitleBar;
use gpui_kit::component::input::TextareaState;
use gpui_kit::component::{ActiveTheme as _, ResizableState, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Bounds, Context, DisplayId, Entity, EventEmitter, FocusHandle, Focusable,
    Global, InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _,
    Pixels, Point, Render, ScrollHandle, SharedString, Styled as _, Subscription, WeakEntity,
    Window, WindowBounds, WindowOptions, canvas, div, point, px, size,
};
use gpui_kit::open_window;
use slackless_core::types::{ChannelId, Message, TeamId, Ts};
use slackless_core::{Command, SharedStore};

use crate::activity::{ActivityFeed, ActivityPopoutGuard};
use crate::blockkit::BlockKitState;
use crate::composer::{self, Composer, ComposerEvent};
use crate::emoji::{EmojiPicker, EmojiPickerEvent, PickerTab};
use crate::fixtures::Fixtures;
use crate::huddle_state::{HuddlePopoutGuard, HuddleState, HuddleVideoStore};
use crate::image_viewer::ImageViewer;
use crate::later::{LaterItem, LaterView};
use crate::messages::{BodyCache, LinkHandler, LinkTarget};

mod actions;
pub mod floating_controls;
mod huddle;
mod render;
mod sync;
#[cfg(test)]
mod tests;

pub use floating_controls::open_huddle_floating_panel;

/// Summary row for a popped-out Activity window (`F-SHELL-149`).
#[derive(Clone)]
pub struct PopoutActivityRow {
    pub channel: ChannelId,
    pub thread_ts: Option<Ts>,
    pub title: String,
    pub body: String,
    pub context: String,
    pub unread: bool,
}

/// Callback invoked when clicking a row in a popped-out Activity or Saved window:
/// activates the main window and navigates to `(channel, ts, is_thread)`.
pub type JumpHandler = Rc<dyn Fn(ChannelId, Option<Ts>, bool, &mut App)>;

/// Callback invoked when opening a huddle's attached notes canvas from a popped-out Huddle window.
pub type CanvasOpenHandler = Rc<dyn Fn(String, &mut App)>;

/// What this popped-out native window displays.
#[derive(Clone)]
pub enum PopoutKind {
    Conversation {
        channel: ChannelId,
        on_jump: JumpHandler,
    },
    Thread {
        channel: ChannelId,
        thread_ts: Ts,
        on_jump: JumpHandler,
    },
    Activity {
        source: WeakEntity<ActivityFeed>,
        on_jump: JumpHandler,
    },
    Later {
        source: WeakEntity<LaterView>,
        on_jump: JumpHandler,
    },
    /// Popped-out Slack Canvas window (`F-COLLAB-128`, `F-SHELL-148`).
    Canvas {
        doc: crate::canvas::CanvasDoc,
        file_id: Option<String>,
        channel: Option<ChannelId>,
        open_browser_url: Option<String>,
        on_jump: JumpHandler,
    },
    /// Popped-out Files browser window (`F-COLLAB-127`, `F-SHELL-150`).
    Files {
        source: WeakEntity<crate::files_page::FilesPage>,
        on_jump: JumpHandler,
    },
    /// Popped-out native Huddle window (`F-COLLAB-001..059`): observes [`HuddleState`] directly
    /// for live participant tiles, active speaker rings, audio controls, device switcher, invite
    /// picker, thread & notes canvas links.
    Huddle {
        source: WeakEntity<HuddleState>,
        on_jump: JumpHandler,
        on_open_canvas: CanvasOpenHandler,
    },
}

/// Callback that forwards commands (`SendMessage`, etc.) to the workspace's live `CoreBridge`.
pub type CommandForward = Arc<dyn Fn(Command) + Send + Sync>;

/// A conversation whose stored messages changed (the core's `StoreChanged`) in workspace
/// `team`: the popped-out windows showing it reload.
struct StoreChange {
    team: TeamId,
    channel: ChannelId,
}

/// Where [`StoreChange`]s reach the popped-out windows.
struct StoreChanges;

impl EventEmitter<StoreChange> for StoreChanges {}

struct StoreChangesHub(Entity<StoreChanges>);

impl Global for StoreChangesHub {}

/// Tell the popped-out windows that `channel`'s stored messages in workspace `team` changed
/// (nothing to do before the first one opens).
pub fn store_changed(team: &TeamId, channel: &ChannelId, cx: &mut App) {
    let Some(hub) = cx.try_global::<StoreChangesHub>().map(|hub| hub.0.clone()) else {
        return;
    };
    hub.update(cx, |_, cx| {
        cx.emit(StoreChange {
            team: team.clone(),
            channel: channel.clone(),
        });
    });
}

/// The [`StoreChanges`] hub, made when the first popped-out window subscribes.
fn store_changes(cx: &mut App) -> Entity<StoreChanges> {
    if let Some(hub) = cx.try_global::<StoreChangesHub>() {
        return hub.0.clone();
    }
    let hub = cx.new(|_| StoreChanges);
    cx.set_global(StoreChangesHub(hub.clone()));
    hub
}

/// GIF search results received from core (`Event::GifResults`), broadcast to interactive popouts.
struct GifResultsEvent {
    query: String,
    gifs: Vec<slackless_core::api::GifItem>,
}

/// Where [`GifResultsEvent`]s reach popped-out windows' emoji/GIF pickers.
struct GifResultsChannel;

impl EventEmitter<GifResultsEvent> for GifResultsChannel {}

struct GifResultsHub(Entity<GifResultsChannel>);

impl Global for GifResultsHub {}

/// Broadcast GIF search results to every open interactive popout window (no-op before any opens).
pub(crate) fn notify_gif_results(
    query: String,
    gifs: Vec<slackless_core::api::GifItem>,
    cx: &mut App,
) {
    let Some(hub) = cx.try_global::<GifResultsHub>().map(|hub| hub.0.clone()) else {
        return;
    };
    hub.update(cx, |_, cx| {
        cx.emit(GifResultsEvent { query, gifs });
    });
}

/// The [`GifResultsHub`] entity, created lazily when the first interactive popout subscribes.
fn gif_results_hub(cx: &mut App) -> Entity<GifResultsChannel> {
    if let Some(hub) = cx.try_global::<GifResultsHub>() {
        return hub.0.clone();
    }
    let hub = cx.new(|_| GifResultsChannel);
    cx.set_global(GifResultsHub(hub.clone()));
    hub
}

/// Hydrated `calls.info` payload received from core (`Event::CallInfoLoaded`), broadcast to live
/// popout windows so `call` blocks refresh in place.
struct CallInfoEvent {
    call_id: String,
    call_info: slackless_core::api::CallInfo,
}

/// Where [`CallInfoEvent`]s reach popped-out windows' Block Kit state.
struct CallInfoChannel;

impl EventEmitter<CallInfoEvent> for CallInfoChannel {}

struct CallInfoHub(Entity<CallInfoChannel>);

impl Global for CallInfoHub {}

/// Broadcast hydrated `calls.info` metadata to every open popout window (no-op before any opens).
pub fn notify_call_info_loaded(
    call_id: String,
    call_info: slackless_core::api::CallInfo,
    cx: &mut App,
) {
    let Some(hub) = cx.try_global::<CallInfoHub>().map(|hub| hub.0.clone()) else {
        return;
    };
    hub.update(cx, |_, cx| {
        cx.emit(CallInfoEvent { call_id, call_info });
    });
}

/// The [`CallInfoHub`] entity, created lazily when the first popout subscribes.
fn call_info_hub(cx: &mut App) -> Entity<CallInfoChannel> {
    if let Some(hub) = cx.try_global::<CallInfoHub>() {
        return hub.0.clone();
    }
    let hub = cx.new(|_| CallInfoChannel);
    cx.set_global(CallInfoHub(hub.clone()));
    hub
}

/// Tracks every live [`PopoutWindow`] by its window handle and weak entity so the main window can
/// resync popouts on RTM reconnect, push fresh [`Fixtures`], and close workspace-pinned popouts
/// when a workspace signs out.
#[derive(Default)]
struct PopoutRegistry {
    entries: Vec<(gpui_kit::gpui::AnyWindowHandle, WeakEntity<PopoutWindow>)>,
}

impl Global for PopoutRegistry {}

fn register_popout(
    handle: gpui_kit::gpui::AnyWindowHandle,
    entity: WeakEntity<PopoutWindow>,
    cx: &mut App,
) {
    let registry = cx.default_global::<PopoutRegistry>();
    registry
        .entries
        .retain(|(h, w)| *h != handle && w.upgrade().is_some());
    registry.entries.push((handle, entity));
}

fn unregister_popout(win_id: gpui_kit::gpui::WindowId, cx: &mut App) {
    if cx.try_global::<PopoutRegistry>().is_none() {
        return;
    }
    let registry = cx.default_global::<PopoutRegistry>();
    registry
        .entries
        .retain(|(h, w)| h.window_id() != win_id && w.upgrade().is_some());
}

fn live_popouts(cx: &mut App) -> Vec<(gpui_kit::gpui::AnyWindowHandle, Entity<PopoutWindow>)> {
    if cx.try_global::<PopoutRegistry>().is_none() {
        return Vec::new();
    }
    let registry = cx.default_global::<PopoutRegistry>();
    let mut live = Vec::with_capacity(registry.entries.len());
    registry.entries.retain(|(handle, weak)| {
        if let Some(entity) = weak.upgrade() {
            live.push((*handle, entity));
            true
        } else {
            false
        }
    });
    live
}

/// Resync all open workspace-pinned popout windows belonging to `(workspace, team)` after an RTM
/// reconnect.
pub(crate) fn resync_on_reconnect(workspace: usize, team: Option<&TeamId>, cx: &mut App) {
    for (_, popout) in live_popouts(cx) {
        if popout.read(cx).belongs_to_workspace(workspace, team) {
            popout.update(cx, |win, cx| win.resync_on_reconnect(cx));
        }
    }
}

/// Reload all open workspace-pinned popout windows belonging to `(workspace, team)` from SQLite
/// (or fixtures in sample mode) so failed optimistic edits, deletes, reactions, or pins roll back
/// on `Event::Error`.
pub(crate) fn reload_from_store_for_workspace(
    workspace: usize,
    team: Option<&TeamId>,
    cx: &mut App,
) {
    for (_, popout) in live_popouts(cx) {
        if popout.read(cx).belongs_to_workspace(workspace, team) {
            popout.update(cx, |win, cx| win.reload_from_store(cx));
        }
    }
}

/// Close all workspace-pinned popout windows belonging to a signed-out workspace.
pub(crate) fn close_popouts_for_workspace(workspace: usize, team: Option<&TeamId>, cx: &mut App) {
    let to_close: Vec<gpui_kit::gpui::AnyWindowHandle> = live_popouts(cx)
        .into_iter()
        .filter_map(|(handle, popout)| {
            popout
                .read(cx)
                .belongs_to_workspace(workspace, team)
                .then_some(handle)
        })
        .collect();
    for handle in to_close {
        let win_id = handle.window_id();
        unregister_popout(win_id, cx);
        let _ = handle.update(cx, |_, window, cx| {
            crate::media::stop_inline_video_for_window(win_id, cx);
            crate::media::stop_inline_audio_for_window(win_id, cx);
            window.remove_window();
        });
    }
}

/// Push fresh [`Fixtures`] (newly resolved users, emoji, bots, channels, presence) to every open
/// popout window belonging to `(workspace, team)` as well as active-following popouts (`Activity`,
/// `Later`, `Files`).
pub(crate) fn update_fixtures_for_workspace(
    workspace: usize,
    team: Option<&TeamId>,
    fixtures: Arc<Fixtures>,
    cx: &mut App,
) {
    for (_, popout) in live_popouts(cx) {
        let matches = {
            let win = popout.read(cx);
            win.is_active_following() || win.belongs_to_workspace(workspace, team)
        };
        if matches {
            popout.update(cx, |win, cx| win.update_fixtures(fixtures.clone(), cx));
        }
    }
}

/// Repaint open popout windows belonging to `(workspace, team)` after in-place shared fixture
/// updates (`Event::Presence`, `Event::BotProfileLoaded`).
pub(crate) fn notify_workspace_popouts(workspace: usize, team: Option<&TeamId>, cx: &mut App) {
    for (_, popout) in live_popouts(cx) {
        let matches = {
            let win = popout.read(cx);
            win.is_active_following() || win.belongs_to_workspace(workspace, team)
        };
        if matches {
            popout.update(cx, |_, cx| cx.notify());
        }
    }
}

static CASCADE_STEP: AtomicUsize = AtomicUsize::new(0);

/// The huddle's channel and explicit thread root, read from its [`HuddleState`].
fn huddle_session_of(state: &Entity<HuddleState>, cx: &App) -> (ChannelId, Option<Ts>) {
    let session = state.read(cx).session();
    (session.channel.clone(), session.thread_root_ts.clone())
}

fn popout_window_options(
    title: &str,
    is_huddle: bool,
    display_id: Option<DisplayId>,
    cascade_slot: usize,
    cx: &App,
) -> WindowOptions {
    let dim = if is_huddle {
        size(px(900.), px(620.))
    } else {
        size(px(720.), px(640.))
    };
    let mut bounds = Bounds::centered(display_id, dim, cx);
    let offset = px((cascade_slot % 5) as f32 * 28.);
    bounds.origin.x += offset;
    bounds.origin.y += offset;
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id,
        titlebar: Some(crate::ui::titlebar_options(
            Some(SharedString::from(title.to_owned())),
            point(px(12.), px(14.)),
        )),
        ..TitleBar::window_options()
    }
}

/// Parameters for opening a popped-out secondary GPUI window.
pub struct PopoutRequest {
    pub kind: PopoutKind,
    pub title: String,
    pub fixtures: Arc<Fixtures>,
    pub store: Option<SharedStore>,
    pub team: Option<TeamId>,
    pub send: CommandForward,
    pub later_sync: Option<(WeakEntity<LaterView>, usize)>,
    pub display_id: Option<DisplayId>,
}

/// Open a new native GPUI window showing `req.kind`, centered (with cascade offset) on
/// `req.display_id` (the main window's display) or the primary display if `None`. The window is
/// built on a later tick; the task resolves to its handle.
pub fn open_popout(
    req: PopoutRequest,
    cx: &mut App,
) -> gpui_kit::gpui::Task<anyhow::Result<gpui_kit::gpui::AnyWindowHandle>> {
    let slot = CASCADE_STEP.fetch_add(1, Ordering::Relaxed);
    let is_huddle = matches!(req.kind, PopoutKind::Huddle { .. });
    let options = popout_window_options(&req.title, is_huddle, req.display_id, slot, cx);
    let opening = open_window(options, cx, move |window, cx| {
        window.set_window_title(&format!("{} — slackless", req.title));
        window.activate_window();
        cx.new(|cx| PopoutWindow::new(req, window, cx))
    });
    cx.spawn(async move |_| Ok(opening.await?.0))
}

pub(super) enum PopoutPickerTarget {
    Composer,
    Message { channel: ChannelId, ts: Ts },
}

/// Side-by-side right-hand drawer inside the Pop-out Huddle Window (`PopoutKind::Huddle`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HuddleDrawer {
    Thread,
    Notes,
    Captions,
    Diagnostics,
}

/// Number of invitee chips rendered per page in the huddle Invite popover so large workspaces
/// remain O(1) per frame while keeping every teammate reachable via "Show more".
pub(in crate::popout) const HUDDLE_INVITE_PAGE_SIZE: usize = 30;

/// Active popover or modal inside the Pop-out Huddle Window (mutually exclusive).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HuddlePopover {
    Invite,
    Devices,
    Camera,
    Share,
    Reactions,
    Theme,
    More,
    Music,
}

/// Overdraw px for `PopoutWindow`'s virtualized GPUI `ListState`.
const LIST_OVERDRAW: f32 = 400.;

/// Flattened virtualized row descriptors for [`PopoutWindow`]'s message list (`ListState`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PopoutRow {
    /// Inline message editor replacing the message at `index`.
    Edit { index: usize, ts: Ts },
    /// Collapsed placeholder for a locally preserved deleted message.
    DeletedCollapsed { index: usize, ts: Ts },
    /// Standard (or expanded deleted-ghost) message card.
    Message {
        index: usize,
        ts: Ts,
        grouped: bool,
        deleted_expanded: bool,
    },
}

impl PopoutRow {
    pub(super) fn ts(&self) -> &Ts {
        match self {
            Self::Edit { ts, .. }
            | Self::DeletedCollapsed { ts, .. }
            | Self::Message { ts, .. } => ts,
        }
    }

    /// Compare logical row identity for surgical `ListState` splicing.
    ///
    /// Ignores `index` so deleting/inserting an earlier message only splices the changed slot
    /// while preserving later rows' measured heights and scroll anchor. Any variant, grouping, or
    /// collapsed/expanded transition changes identity so the affected row is remeasured.
    fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Edit { ts: a, .. }, Self::Edit { ts: b, .. })
            | (Self::DeletedCollapsed { ts: a, .. }, Self::DeletedCollapsed { ts: b, .. }) => {
                a == b
            }
            (
                Self::Message {
                    ts: a_ts,
                    grouped: a_g,
                    deleted_expanded: a_d,
                    ..
                },
                Self::Message {
                    ts: b_ts,
                    grouped: b_g,
                    deleted_expanded: b_d,
                    ..
                },
            ) => a_ts == b_ts && a_g == b_g && a_d == b_d,
            _ => false,
        }
    }
}

/// Build flattened virtualized row descriptors for [`PopoutWindow`]'s conversation/thread list.
fn build_popout_rows(
    messages: &[Message],
    editing_ts: Option<&Ts>,
    toggled_deleted: &HashSet<Ts>,
    show_deleted_messages: bool,
) -> Vec<PopoutRow> {
    let mut rows = Vec::with_capacity(messages.len());
    let mut prev_msg: Option<&Message> = None;
    for (index, msg) in messages.iter().enumerate() {
        let deleted_ghost = crate::messages::is_deleted_ghost(msg);
        if deleted_ghost && !show_deleted_messages && msg.reply_count.unwrap_or(0) == 0 {
            continue;
        }
        if editing_ts.is_some_and(|ts| *ts == msg.ts) {
            rows.push(PopoutRow::Edit {
                index,
                ts: msg.ts.clone(),
            });
            prev_msg = None;
            continue;
        }
        let deleted_expanded =
            !deleted_ghost || (show_deleted_messages ^ toggled_deleted.contains(&msg.ts));
        if deleted_ghost && !deleted_expanded {
            rows.push(PopoutRow::DeletedCollapsed {
                index,
                ts: msg.ts.clone(),
            });
            prev_msg = None;
            continue;
        }
        let grouped = prev_msg.is_some_and(|prev| crate::messages::same_group(prev, msg));
        rows.push(PopoutRow::Message {
            index,
            ts: msg.ts.clone(),
            grouped,
            deleted_expanded: deleted_ghost,
        });
        prev_msg = Some(msg);
    }
    rows
}

fn diff_popout_rows(old: &[PopoutRow], new: &[PopoutRow]) -> Vec<(Range<usize>, usize)> {
    if old.len() == new.len() && old.iter().zip(new.iter()).all(|(a, b)| a.same_identity(b)) {
        return Vec::new();
    }
    let start = old
        .iter()
        .zip(new.iter())
        .take_while(|(a, b)| a.same_identity(b))
        .count();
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
        vec![(start..old_end, new_end - start)]
    } else {
        Vec::new()
    }
}

/// Test-only scroll offset probe backed directly by [`PopoutWindow::list_state`].
#[cfg(test)]
pub(super) struct PopoutScrollProbe(ListState);

#[cfg(test)]
impl PopoutScrollProbe {
    pub(super) fn offset(&self) -> Point<Pixels> {
        let top = self.0.logical_scroll_top();
        point(px(top.item_ix as f32), top.offset_in_item)
    }
}

/// Layout-affecting [`crate::preferences::DisplayPrefs`] fields that can change virtualized
/// message row heights in [`PopoutWindow`].
type DisplayLayoutKey = (bool, bool, bool, bool, bool, bool);

fn layout_key_of(prefs: crate::preferences::DisplayPrefs) -> DisplayLayoutKey {
    (
        prefs.compact,
        prefs.inline_media,
        prefs.large_files,
        prefs.link_previews,
        prefs.jumbomoji,
        prefs.emoji_text_mode,
    )
}

/// Active tab inside the Screen Sharing picker modal (`Share entire screen` vs `Window`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HuddleShareTab {
    Screen,
    Window,
}

pub struct PopoutWindow {
    kind: PopoutKind,
    title: String,
    fixtures: Arc<Fixtures>,
    store: Option<SharedStore>,
    team: Option<TeamId>,
    send: CommandForward,
    later_sync: Option<(WeakEntity<LaterView>, usize)>,
    messages: Vec<Message>,
    saved: HashSet<Ts>,
    activity_rows: Vec<PopoutActivityRow>,
    _activity_popout_guard: Option<ActivityPopoutGuard>,
    later_items: Vec<LaterItem>,
    files_items: Vec<(String, String, Option<String>)>,
    /// The huddle's channel and explicit thread root as its [`HuddleState`] observer last saw
    /// them: a change to either resets or re-queries the thread caches below.
    huddle_session_key: Option<(ChannelId, Option<Ts>)>,
    huddle_video: Option<WeakEntity<HuddleVideoStore>>,
    _huddle_popout_guard: Option<HuddlePopoutGuard>,
    reload_gen: u64,
    huddle_popover: Option<HuddlePopover>,
    huddle_invite_limit: usize,
    huddle_share_tab: HuddleShareTab,
    huddle_share_selected: Option<String>,
    huddle_share_audio: bool,
    huddle_stage_expanded: bool,
    huddle_draw_mode: bool,
    huddle_draw_hue: i32,
    huddle_drawing_active: bool,
    huddle_draw_points: Vec<(f64, f64)>,
    huddle_draw_local_segments: Vec<slackless_core::huddle::HuddleDrawSegment>,
    huddle_draw_local_item: String,
    huddle_draw_last_cursor_ms: u64,
    huddle_stage_bounds: Arc<Mutex<Bounds<Pixels>>>,
    huddle_focused_screen: Option<usize>,
    huddle_topic_editing: Option<(Entity<TextareaState>, Subscription)>,
    huddle_drawer: Option<HuddleDrawer>,
    /// Live widths of the huddle drawer's resizable panel group, read when sizing tiles.
    huddle_drawer_resizable: Entity<ResizableState>,
    huddle_trace_status: Option<&'static str>,
    huddle_thread_fetched: Option<Ts>,
    huddle_thread_root_cache: Option<Ts>,
    huddle_thread_store_msgs: Vec<Message>,
    huddle_thread_local: Vec<Message>,
    huddle_thread_scroll: ScrollHandle,
    huddle_thread_drawer_open: bool,
    huddle_devices: slackless_core::huddle::AudioDevices,
    huddle_cameras: Vec<slackless_core::huddle::CameraDeviceInfo>,
    huddle_selected_camera: Option<usize>,
    huddle_screens: Vec<slackless_core::huddle::ScreenSource>,
    huddle_screen_thumbs: std::collections::HashMap<String, Arc<gpui_kit::gpui::RenderImage>>,
    /// Allocated only for interactive popouts (`Conversation`, `Thread`, `Huddle`).
    composer: Option<Entity<Composer>>,
    /// Allocated only for interactive popouts (`Conversation`, `Thread`, `Huddle`).
    emoji_picker: Option<Entity<EmojiPicker>>,
    /// Most recently picked GIF, preserved across canceled secret/`@channel` dialogs.
    last_staged_gif: Option<slackless_core::api::GifItem>,
    picker: Option<(PopoutPickerTarget, Point<Pixels>)>,
    editing: Option<(ChannelId, Ts, Entity<TextareaState>, Subscription)>,
    show_deleted_messages: bool,
    display_layout_key: DisplayLayoutKey,
    toggled_deleted: HashSet<Ts>,
    body_cache: RefCell<BodyCache>,
    message_rcs: RefCell<HashMap<Ts, Rc<Message>>>,
    /// Interactive Block Kit control state for messages rendered in this popout window.
    kit: Entity<BlockKitState>,
    /// Virtualized GPUI `ListState` backing the conversation/thread message list.
    list_state: ListState,
    /// Flattened virtualized row descriptors backing `list_state`.
    rows: Vec<PopoutRow>,
    /// O(1) snapshot of `(messages.len(), first_ts, last_ts, editing_ts, show_deleted)` from the
    /// last [`Self::sync_rows`] call so out-of-band mutations resync before layout.
    rows_fingerprint: (usize, Option<Ts>, Option<Ts>, Option<Ts>, bool),
    /// Cached quick-reaction list refreshed once per render frame for virtualized rows.
    quick_reactions: Rc<Vec<String>>,
    /// Cached link handler refreshed once per render frame for virtualized rows.
    active_links: Option<LinkHandler>,
    #[cfg(test)]
    scroll: PopoutScrollProbe,
    focus: FocusHandle,
    image_viewer: Option<Entity<ImageViewer>>,
    _viewer_sub: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

/// Resolve the destination channel for `LinkTarget::EditHistory` in a popout window, falling back
/// to the popout's own channel and returning `None` rather than forwarding an empty `ChannelId`.
pub(super) fn resolve_edit_history_channel(
    channel: ChannelId,
    own_channel: Option<&ChannelId>,
) -> Option<ChannelId> {
    if !channel.as_str().is_empty() {
        Some(channel)
    } else {
        own_channel.filter(|c| !c.as_str().is_empty()).cloned()
    }
}

/// Resolve a profile click (`LinkTarget::Profile(uid)` or `MessageAction::OpenProfile(uid)`)
/// inside a popout window: prefer an existing DM conversation with `uid`, otherwise fall back
/// to `(fallback_channel, fallback_ts)` if non-empty.
pub(super) fn resolve_profile_jump_target(
    fixtures: &Fixtures,
    uid: &slackless_core::types::UserId,
    fallback_channel: Option<ChannelId>,
    fallback_ts: Option<Ts>,
) -> Option<(ChannelId, Option<Ts>)> {
    if let Some(dm) = fixtures
        .channels
        .iter()
        .chain(&fixtures.dms)
        .find(|c| c.is_im && c.user.as_ref() == Some(uid))
    {
        return Some((dm.id.clone(), None));
    }
    fallback_channel
        .filter(|ch| !ch.as_str().is_empty())
        .map(|ch| (ch, fallback_ts))
}

impl Focusable for PopoutWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PopoutWindow {
    fn new(req: PopoutRequest, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let PopoutRequest {
            kind,
            title,
            fixtures,
            store,
            team,
            send,
            later_sync,
            display_id: _,
        } = req;
        let has_composer = matches!(
            &kind,
            PopoutKind::Conversation { .. } | PopoutKind::Thread { .. }
        );
        let is_huddle = matches!(&kind, PopoutKind::Huddle { .. });
        let interactive = has_composer || is_huddle;
        let mut subscriptions = Vec::new();
        let win_handle = window.window_handle();
        let win_id = win_handle.window_id();
        let weak_close = cx.weak_entity();
        register_popout(win_handle, weak_close.clone(), cx);
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_close.update(cx, |this, cx| {
                this.close_image_viewer(window, cx);
            });
            crate::media::stop_inline_video_for_window(win_id, cx);
            crate::media::stop_inline_audio_for_window(win_id, cx);
            true
        });
        cx.on_release(move |this: &mut PopoutWindow, cx| {
            unregister_popout(win_id, cx);
            this.image_viewer = None;
            this._viewer_sub = None;
            this.body_cache.borrow_mut().clear();
            this.message_rcs.borrow_mut().clear();
            crate::media::stop_inline_video_for_window(win_id, cx);
            crate::media::stop_inline_audio_for_window(win_id, cx);
        })
        .detach();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && window.focused(cx).is_none() {
                window.focus(&this.focus, cx);
            }
        }));
        let (composer, emoji_picker) = if interactive {
            let placeholder = match &kind {
                PopoutKind::Conversation { .. } => format!("Message {title}"),
                PopoutKind::Thread { .. } => "Reply in thread…".to_owned(),
                PopoutKind::Huddle { .. } => "Reply…".to_owned(),
                _ => String::new(),
            };
            let composer = Composer::new(placeholder.into(), fixtures.clone(), window, cx);
            let enter_sends = crate::preferences::enter_sends_pref(cx);
            composer.update(cx, |c, cx| c.set_enter_sends(enter_sends, cx));
            if is_huddle {
                composer.update(cx, |c, cx| c.set_scheduling(false, cx));
            } else if let PopoutKind::Thread { channel, .. } = &kind {
                let target = composer::AlsoSendTarget::for_channel(&fixtures, channel);
                composer.update(cx, |c, cx| c.set_also_send(target, cx));
            }
            let emoji_picker = EmojiPicker::new(fixtures.clone(), window, cx);
            subscriptions.push(cx.subscribe_in(
                &composer,
                window,
                |this: &mut Self, _, event: &ComposerEvent, window, cx| match event {
                    ComposerEvent::Submit(content) => {
                        this.send_content_guarded(content.clone(), Some(window), cx);
                    }
                    ComposerEvent::SubmitWithFiles { content, files } => {
                        this.send_files(content.clone(), files.clone(), Some(window), cx);
                    }
                    ComposerEvent::OpenEmojiPicker(pos) => {
                        this.open_picker(PopoutPickerTarget::Composer, *pos, window, cx);
                    }
                    ComposerEvent::OpenGifPicker(pos) => {
                        this.open_picker_tab(
                            PopoutPickerTarget::Composer,
                            *pos,
                            PickerTab::Gifs,
                            window,
                            cx,
                        );
                    }
                    ComposerEvent::EditLast => {
                        this.edit_last_own(window, cx);
                    }
                    ComposerEvent::Typing => {
                        this.send_typing(cx);
                    }
                    ComposerEvent::Schedule { text, when } => {
                        this.handle_schedule(text, *when, window, cx);
                    }
                    ComposerEvent::ScheduleCustom(text) => {
                        this.handle_schedule_custom(text, window, cx);
                    }
                    ComposerEvent::SlashCommand(invocation) => {
                        this.handle_slash_command(invocation, window, cx);
                    }
                    ComposerEvent::Cancel => {}
                },
            ));
            subscriptions.push(cx.subscribe_in(
                &emoji_picker,
                window,
                |this: &mut Self, _, event: &EmojiPickerEvent, window, cx| match event {
                    EmojiPickerEvent::Pick(choice) => {
                        this.pick_emoji(choice, window, cx);
                    }
                    EmojiPickerEvent::PickGif(gif) => {
                        this.pick_gif(gif, window, cx);
                    }
                    EmojiPickerEvent::RunGiphy(query) => {
                        this.run_giphy(query, window, cx);
                    }
                    EmojiPickerEvent::SearchGifs(query) => {
                        if !this.fixtures.sample {
                            (this.send)(
                                slackless_core::CollabCommand::SearchGifs {
                                    query: query.clone(),
                                }
                                .into(),
                            );
                        }
                    }
                    EmojiPickerEvent::ToneChanged(_) => {}
                },
            ));
            let gif_hub = gif_results_hub(cx);
            subscriptions.push(cx.subscribe(
                &gif_hub,
                |this: &mut Self, _, ev: &GifResultsEvent, cx| {
                    if let Some(picker) = &this.emoji_picker {
                        picker.update(cx, |p, cx| {
                            p.set_gif_results(&ev.query, ev.gifs.clone(), cx);
                        });
                    }
                },
            ));
            (Some(composer), Some(emoji_picker))
        } else {
            (None, None)
        };
        // Fixture mode loads synchronously from in-memory fixtures; live mode loads asynchronously
        // off the UI thread below so opening a popout never takes `store.lock()` on the UI thread.
        let initial = if store.is_none() {
            sync::load_fixture_messages(&kind, &fixtures)
        } else {
            Vec::new()
        };
        let mut saved = HashSet::new();
        let active_channel = match &kind {
            PopoutKind::Conversation { channel, .. } | PopoutKind::Thread { channel, .. } => {
                Some(channel.clone())
            }
            PopoutKind::Huddle { source, .. } => source
                .upgrade()
                .map(|state| state.read(cx).session().channel.clone()),
            PopoutKind::Activity { .. }
            | PopoutKind::Later { .. }
            | PopoutKind::Canvas { .. }
            | PopoutKind::Files { .. } => None,
        };
        if let (Some(ch), Some((weak_later, workspace))) = (active_channel, &later_sync)
            && let Some(later) = weak_later.upgrade()
        {
            saved = later
                .read(cx)
                .saved_in(*workspace)
                .into_iter()
                .filter(|(c, _)| *c == ch)
                .map(|(_, ts)| ts)
                .collect();
            let workspace = *workspace;
            subscriptions.push(cx.observe(&later, move |this, later, cx| {
                let target_ch = match &this.kind {
                    PopoutKind::Huddle { source, .. } => source
                        .upgrade()
                        .map(|s| s.read(cx).session().channel.clone())
                        .unwrap_or_else(|| ch.clone()),
                    _ => ch.clone(),
                };
                let next_saved: HashSet<Ts> = later
                    .read(cx)
                    .saved_in(workspace)
                    .into_iter()
                    .filter(|(c, _)| *c == target_ch)
                    .map(|(_, ts)| ts)
                    .collect();
                if next_saved != this.saved {
                    let changed: Vec<Ts> = this
                        .saved
                        .symmetric_difference(&next_saved)
                        .cloned()
                        .collect();
                    this.saved = next_saved;
                    for ts in &changed {
                        this.invalidate_row_for_ts(ts);
                    }
                    cx.notify();
                }
            }));
        }
        let mut activity_rows = Vec::new();
        let mut activity_popout_guard = None;
        let mut later_items = Vec::new();
        let mut files_items = Vec::new();
        let mut huddle_session_key = None;
        let mut huddle_video = None;
        let mut huddle_popout_guard = None;
        match &kind {
            PopoutKind::Conversation { .. } | PopoutKind::Thread { .. } => {}
            PopoutKind::Activity { source, .. } => {
                if let Some(feed) = source.upgrade() {
                    activity_popout_guard =
                        Some(feed.update(cx, |feed, cx| feed.register_popout(cx)));
                    activity_rows = feed.read(cx).snapshot_for_popout(cx);
                    subscriptions.push(cx.observe(&feed, |this, feed, cx| {
                        this.activity_rows = feed.read(cx).snapshot_for_popout(cx);
                        cx.notify();
                    }));
                }
            }
            PopoutKind::Later { source, .. } => {
                if let Some(later) = source.upgrade() {
                    later_items = later.read(cx).items_for_popout();
                    subscriptions.push(cx.observe(&later, |this, later, cx| {
                        this.later_items = later.read(cx).items_for_popout();
                        cx.notify();
                    }));
                }
            }
            PopoutKind::Files { source, .. } => {
                if let Some(page) = source.upgrade() {
                    files_items = page.read(cx).snapshot_for_popout();
                    subscriptions.push(cx.observe(&page, |this, page, cx| {
                        this.files_items = page.read(cx).snapshot_for_popout();
                        cx.notify();
                    }));
                }
            }
            PopoutKind::Huddle { source, .. } => {
                if let Some(state_entity) = source.upgrade() {
                    let (channel, root) = huddle_session_of(&state_entity, cx);
                    let video_store = state_entity.read(cx).video_store();
                    let target = composer::AlsoSendTarget::for_channel(&fixtures, &channel);
                    if let Some(composer) = &composer {
                        composer.update(cx, |c, cx| c.set_also_send(target, cx));
                    }
                    huddle_session_key = Some((channel, root));
                    huddle_popout_guard =
                        Some(video_store.update(cx, |vs, cx| vs.register_popout(cx)));
                    huddle_video = Some(video_store.downgrade());
                    subscriptions.push(cx.observe(&video_store, |_this, _vs, cx| {
                        cx.notify();
                    }));
                    subscriptions.push(cx.observe(&state_entity, |this, state_entity, cx| {
                        let (channel, root) = huddle_session_of(&state_entity, cx);
                        if !state_entity.read(cx).draw_mode() {
                            this.finish_local_draw_stroke("", cx);
                            this.huddle_draw_mode = false;
                            this.huddle_drawing_active = false;
                            this.huddle_draw_points.clear();
                            this.huddle_draw_local_segments.clear();
                            this.huddle_draw_local_item.clear();
                        }
                        let (channel_changed, root_changed) = this
                            .huddle_session_key
                            .as_ref()
                            .map_or((true, true), |(prev_channel, prev_root)| {
                                (*prev_channel != channel, *prev_root != root)
                            });
                        if channel_changed {
                            let target =
                                composer::AlsoSendTarget::for_channel(&this.fixtures, &channel);
                            if let Some(composer) = &this.composer {
                                composer.update(cx, |c, cx| c.set_also_send(target, cx));
                            }
                        }
                        this.huddle_session_key = Some((channel, root));
                        if channel_changed || root_changed {
                            this.huddle_thread_fetched = None;
                            this.huddle_thread_root_cache = None;
                            this.huddle_thread_store_msgs.clear();
                            this.huddle_thread_local.clear();
                            // Audio levels alone notify ~8x/s: only a new channel or thread root
                            // changes the query (new replies arrive as its channel's store changes).
                            if this.huddle_drawer == Some(HuddleDrawer::Thread) {
                                this.refresh_huddle_thread_async(cx);
                            } else {
                                // Invalidate any in-flight store query from the previous session.
                                this.reload_gen = this.reload_gen.wrapping_add(1);
                            }
                        }
                        this.maybe_fetch_huddle_thread(cx);
                        cx.notify();
                    }));
                }
            }
            PopoutKind::Canvas { .. } => {}
        }
        let initial_prefs = crate::preferences::display_prefs(cx);
        let show_deleted_messages = initial_prefs.show_deleted_messages;
        let display_layout_key = layout_key_of(initial_prefs);
        if has_composer {
            subscriptions.push(cx.observe_global::<crate::preferences::DisplayPrefs>(
                |this, cx| {
                    let prefs = crate::preferences::display_prefs(cx);
                    let show_deleted = prefs.show_deleted_messages;
                    let layout_key = layout_key_of(prefs);
                    if this.show_deleted_messages != show_deleted {
                        this.show_deleted_messages = show_deleted;
                        this.toggled_deleted.clear();
                        this.sync_rows(show_deleted, false);
                        this.reload_from_store(cx);
                    }
                    if this.display_layout_key != layout_key {
                        this.display_layout_key = layout_key;
                        let count = this.list_state.item_count();
                        if count > 0 {
                            this.list_state.remeasure_items(0..count);
                        }
                    }
                    cx.notify();
                },
            ));
        }
        if interactive {
            subscriptions.push(cx.observe_global::<crate::preferences::EnterSendsPref>(
                |this, cx| {
                    let enter_sends = crate::preferences::enter_sends_pref(cx);
                    if let Some(composer) = &this.composer {
                        composer.update(cx, |c, cx| c.set_enter_sends(enter_sends, cx));
                    }
                },
            ));
        }
        // Reload when the core stores a change to what this window shows, in its workspace.
        if let Some(team) = team.clone().filter(|_| store.is_some() && interactive) {
            let hub = store_changes(cx);
            subscriptions.push(cx.subscribe(
                &hub,
                move |this: &mut Self, _, change: &StoreChange, cx| {
                    if change.team == team && this.shows(&change.channel, cx) {
                        this.reload_from_store(cx);
                    }
                },
            ));
        }
        let kit = cx.new(|_| BlockKitState::default());
        subscriptions.push(cx.observe(&kit, |this, _, cx| {
            let count = this.list_state.item_count();
            if count > 0 {
                this.list_state.remeasure_items(0..count);
            }
            cx.notify();
        }));
        let call_hub = call_info_hub(cx);
        subscriptions.push(cx.subscribe(
            &call_hub,
            |this: &mut Self, _, ev: &CallInfoEvent, cx| {
                this.kit.update(cx, |kit, cx| {
                    kit.set_call_info(ev.call_id.clone(), ev.call_info.clone());
                    cx.notify();
                });
            },
        ));
        let huddle_drawer_resizable = cx.new(|_| ResizableState::default());
        subscriptions.push(cx.observe(&huddle_drawer_resizable, |_this, _state, cx| {
            cx.notify();
        }));
        let list_state = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW));
        #[cfg(test)]
        let scroll = PopoutScrollProbe(list_state.clone());
        let mut win = Self {
            kind,
            title,
            fixtures,
            store,
            team,
            send,
            later_sync,
            messages: initial,
            saved,
            activity_rows,
            _activity_popout_guard: activity_popout_guard,
            later_items,
            files_items,
            huddle_session_key,
            huddle_video,
            _huddle_popout_guard: huddle_popout_guard,
            reload_gen: 0,
            huddle_popover: None,
            huddle_invite_limit: HUDDLE_INVITE_PAGE_SIZE,
            huddle_share_tab: HuddleShareTab::Screen,
            huddle_share_selected: None,
            huddle_share_audio: false,
            huddle_stage_expanded: false,
            huddle_draw_mode: false,
            huddle_draw_hue: 0,
            huddle_drawing_active: false,
            huddle_draw_points: Vec::new(),
            huddle_draw_local_segments: Vec::new(),
            huddle_draw_local_item: String::new(),
            huddle_draw_last_cursor_ms: 0,
            huddle_stage_bounds: Arc::new(Mutex::new(Bounds::default())),
            huddle_focused_screen: None,
            huddle_topic_editing: None,
            huddle_drawer: None,
            huddle_drawer_resizable,
            huddle_trace_status: None,
            huddle_thread_fetched: None,
            huddle_thread_root_cache: None,
            huddle_thread_store_msgs: Vec::new(),
            huddle_thread_local: Vec::new(),
            huddle_thread_scroll: ScrollHandle::new(),
            huddle_thread_drawer_open: false,
            huddle_devices: slackless_core::huddle::AudioDevices::default(),
            huddle_cameras: Vec::new(),
            huddle_selected_camera: None,
            huddle_screens: Vec::new(),
            huddle_screen_thumbs: std::collections::HashMap::new(),
            composer,
            emoji_picker,
            last_staged_gif: None,
            picker: None,
            editing: None,
            show_deleted_messages,
            display_layout_key,
            toggled_deleted: HashSet::new(),
            body_cache: RefCell::new(BodyCache::default()),
            message_rcs: RefCell::new(HashMap::new()),
            kit,
            list_state,
            rows: Vec::new(),
            rows_fingerprint: (0, None, None, None, show_deleted_messages),
            quick_reactions: Rc::new(Vec::new()),
            active_links: None,
            #[cfg(test)]
            scroll,
            focus,
            image_viewer: None,
            _viewer_sub: None,
            _subscriptions: subscriptions,
        };
        if has_composer {
            win.sync_rows(show_deleted_messages, true);
            if !win.rows.is_empty() {
                win.list_state.scroll_to_end();
            }
        }
        if win.store.is_some() && has_composer {
            win.reload_from_store(cx);
        }
        win
    }

    /// Rebuild `self.rows` from `self.messages` and synchronize `self.list_state` via surgical
    /// splices (preserving scroll position) or a full reset when `reset_scroll` is set.
    pub(super) fn sync_rows(&mut self, show_deleted: bool, reset_scroll: bool) {
        let editing_ts = self.editing.as_ref().map(|(_, ts, _, _)| ts);
        let new_rows = build_popout_rows(
            &self.messages,
            editing_ts,
            &self.toggled_deleted,
            show_deleted,
        );
        let prefs_changed = self.rows_fingerprint.4 != show_deleted;
        self.rows_fingerprint = (
            self.messages.len(),
            self.messages.first().map(|m| m.ts.clone()),
            self.messages.last().map(|m| m.ts.clone()),
            editing_ts.cloned(),
            show_deleted,
        );
        if reset_scroll || self.rows.len() != self.list_state.item_count() {
            self.rows = new_rows;
            self.list_state.reset(self.rows.len());
            return;
        }
        let splices = diff_popout_rows(&self.rows, &new_rows);
        self.rows = new_rows;
        if splices.is_empty() {
            if prefs_changed && !self.rows.is_empty() {
                self.list_state.remeasure_items(0..self.rows.len());
            }
        } else {
            for (range, count) in splices {
                self.list_state.splice(range, count);
            }
        }
    }

    /// O(1) guard called before laying out the virtualized `list(...)` so any out-of-band
    /// mutations (such as test setups mutating `self.messages` directly) stay in sync.
    pub(super) fn ensure_rows_synced(&mut self, show_deleted: bool) {
        let editing_ts = self.editing.as_ref().map(|(_, ts, _, _)| ts);
        let synced = self.rows_fingerprint.0 == self.messages.len()
            && self.rows_fingerprint.1.as_ref() == self.messages.first().map(|m| &m.ts)
            && self.rows_fingerprint.2.as_ref() == self.messages.last().map(|m| &m.ts)
            && self.rows_fingerprint.3.as_ref() == editing_ts
            && self.rows_fingerprint.4 == show_deleted
            && self.rows.len() == self.list_state.item_count();
        if !synced {
            self.sync_rows(show_deleted, false);
        }
    }

    /// Resolve the virtualized row index for `ts`, if currently present in `self.rows`.
    pub(super) fn row_index_for_ts(&self, ts: &Ts) -> Option<usize> {
        self.rows.iter().position(|row| row.ts() == ts)
    }

    /// Drop cached height for the single virtualized row matching `ts` without moving scroll.
    pub(super) fn invalidate_row_for_ts(&self, ts: &Ts) {
        if let Some(ix) = self.row_index_for_ts(ts)
            && ix < self.list_state.item_count()
        {
            self.list_state.remeasure_items(ix..ix + 1);
        }
    }

    /// Scroll the virtualized message list to reveal `ts` when present.
    pub(super) fn reveal_ts(&self, ts: &Ts) {
        if let Some(ix) = self.row_index_for_ts(ts)
            && ix < self.list_state.item_count()
        {
            self.list_state.scroll_to_reveal_item(ix);
        }
    }

    /// Return a stable `Rc<Message>` for `msg` so [`BodyCache`] hits across frames even though
    /// `self.messages` stores owned `Message` values.
    pub(super) fn cached_message_rc(&self, msg: &Message) -> Rc<Message> {
        let mut cache = self.message_rcs.borrow_mut();
        if let Some(existing) = cache.get(&msg.ts)
            && existing.as_ref() == msg
        {
            return Rc::clone(existing);
        }
        let rc = Rc::new(msg.clone());
        if cache.len() > self.messages.len().saturating_add(64) {
            cache.clear();
        }
        cache.insert(msg.ts.clone(), Rc::clone(&rc));
        rc
    }

    fn effective_team_id(&self) -> Option<TeamId> {
        self.team
            .clone()
            .or_else(|| self.fixtures.own_team_id().cloned())
    }

    fn is_active_following(&self) -> bool {
        matches!(
            self.kind,
            PopoutKind::Activity { .. } | PopoutKind::Later { .. } | PopoutKind::Files { .. }
        )
    }

    fn belongs_to_workspace(&self, workspace: usize, team: Option<&TeamId>) -> bool {
        if self.is_active_following() {
            return false;
        }
        if let Some((_, ws)) = self.later_sync {
            return ws == workspace;
        }
        team.filter(|t| !t.as_str().is_empty())
            .is_some_and(|t| self.effective_team_id().as_ref() == Some(t))
    }

    /// Whether this window shows `channel`'s stored messages: its conversation or thread, or
    /// the huddle's thread while that drawer is open.
    fn shows(&self, channel: &ChannelId, cx: &App) -> bool {
        match &self.kind {
            PopoutKind::Conversation { channel: own, .. }
            | PopoutKind::Thread { channel: own, .. } => own == channel,
            PopoutKind::Huddle { .. } => {
                self.huddle_drawer == Some(HuddleDrawer::Thread)
                    && self
                        .huddle_state_entity()
                        .is_some_and(|state| state.read(cx).session().channel == *channel)
            }
            PopoutKind::Activity { .. }
            | PopoutKind::Later { .. }
            | PopoutKind::Canvas { .. }
            | PopoutKind::Files { .. } => false,
        }
    }
}

impl Render for PopoutWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let PopoutKind::Huddle {
            on_jump,
            on_open_canvas,
            ..
        } = &self.kind
        {
            // Immediately free replaced Metal sprite-atlas tiles. When multiple popouts observe
            // the same video store, pass `None` so GPUI drops textures across every window safely.
            if let Some(vs) = self.huddle_video.as_ref().and_then(WeakEntity::upgrade) {
                let multi_popout = vs.read(cx).active_popout_count() > 1;
                let stale = vs.update(cx, |store, _| store.drain_stale_images());
                for img in stale {
                    cx.drop_image(img, if multi_popout { None } else { Some(window) });
                }
            }
            let thread_open = self.huddle_drawer == Some(HuddleDrawer::Thread);
            if thread_open && !self.huddle_thread_drawer_open {
                self.huddle_thread_scroll.scroll_to_bottom();
            }
            self.huddle_thread_drawer_open = thread_open;
            if self.huddle_popover != Some(HuddlePopover::Invite) {
                self.huddle_invite_limit = HUDDLE_INVITE_PAGE_SIZE;
            }
            let viewport = window.viewport_size();
            let viewport: (f32, f32) = (viewport.width.into(), viewport.height.into());
            let root = self
                .render_huddle_window(on_jump.clone(), on_open_canvas.clone(), viewport, cx)
                .on_action(
                    cx.listener(|this, _: &crate::menu_bar::CloseWindow, window, cx| {
                        this.close_image_viewer(window, cx);
                        let win_id = window.window_handle().window_id();
                        crate::media::stop_inline_video_for_window(win_id, cx);
                        crate::media::stop_inline_audio_for_window(win_id, cx);
                        window.remove_window();
                    }),
                )
                .on_action(
                    cx.listener(|this, _: &crate::app::ToggleHuddleMute, _, cx| {
                        if let Some(st) = this.huddle_state_entity() {
                            st.update(cx, |s, cx| s.request_toggle_mute(cx));
                        } else {
                            crate::huddle_state::request_toggle_active_huddle_mute(cx);
                        }
                    }),
                );
            let overlayed = self.render_overlays(root, px(38.), window, cx);
            return div()
                .relative()
                .size_full()
                .when_some(crate::media::default_image_cache(cx), |el, cache| {
                    el.image_cache(cache)
                })
                .child(
                    canvas(
                        |_, window, cx| crate::media::inline_video_begin_paint(window, cx),
                        |_, epoch, window, cx| {
                            crate::media::inline_video_finish_paint(epoch, window, cx)
                        },
                    )
                    .absolute()
                    .size_0(),
                )
                .child(overlayed)
                .into_any_element();
        }
        let theme = cx.theme();
        let (bg, fg) = (theme.background, theme.foreground);
        let header = self.render_header(cx);
        let body = if matches!(
            self.kind,
            PopoutKind::Conversation { .. } | PopoutKind::Thread { .. }
        ) {
            let jump_for_links = self.jump_handler();
            let own_channel = match &self.kind {
                PopoutKind::Conversation { channel, .. } | PopoutKind::Thread { channel, .. } => {
                    Some(channel.clone())
                }
                _ => None,
            };
            let fixtures_for_links = Arc::clone(&self.fixtures);
            let links: LinkHandler = Rc::new(move |target, _, cx| match target {
                LinkTarget::Url(url) => cx.open_url(url.as_ref()),
                LinkTarget::Channel(channel) => jump_for_links(channel.clone(), None, false, cx),
                LinkTarget::Thread { channel, thread_ts } => {
                    jump_for_links(channel.clone(), Some(thread_ts.clone()), true, cx)
                }
                LinkTarget::EditHistory { channel, ts } => {
                    if let Some(target_ch) =
                        resolve_edit_history_channel(channel, own_channel.as_ref())
                    {
                        jump_for_links(target_ch, Some(ts), false, cx);
                    }
                }
                LinkTarget::Profile(uid) => {
                    if let Some((target_ch, target_ts)) = resolve_profile_jump_target(
                        &fixtures_for_links,
                        &uid,
                        own_channel.clone(),
                        None,
                    ) {
                        jump_for_links(target_ch, target_ts, false, cx);
                    }
                }
            });
            self.render_messages_body(links, cx)
        } else {
            match &self.kind {
                PopoutKind::Activity { on_jump, .. } => {
                    self.render_activity_body(on_jump.clone(), cx)
                }
                PopoutKind::Later { on_jump, .. } => self.render_later_body(on_jump.clone(), cx),
                PopoutKind::Canvas {
                    doc,
                    file_id,
                    channel,
                    open_browser_url,
                    on_jump,
                } => self.render_canvas_body(doc, file_id, channel, open_browser_url, on_jump, cx),
                PopoutKind::Files { .. } => self.render_files_body(cx),
                PopoutKind::Conversation { .. }
                | PopoutKind::Thread { .. }
                | PopoutKind::Huddle { .. } => v_flex().id("popout-huddle-noop").flex_1(),
            }
        };

        let root = v_flex()
            .id("popout-window-root")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .on_action(
                cx.listener(|this, _: &crate::menu_bar::CloseWindow, window, cx| {
                    this.close_image_viewer(window, cx);
                    let win_id = window.window_handle().window_id();
                    crate::media::stop_inline_video_for_window(win_id, cx);
                    crate::media::stop_inline_audio_for_window(win_id, cx);
                    window.remove_window();
                }),
            )
            .on_action(|_: &crate::app::ToggleHuddleMute, _, cx| {
                crate::huddle_state::request_toggle_active_huddle_mute(cx);
            })
            .capture_key_down(cx.listener(Self::capture_image_viewer_key_down))
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::gpui::KeyDownEvent, window, cx| {
                    if this.image_viewer.is_some() {
                        return;
                    }
                    if event.keystroke.key == "escape" {
                        if this.close_picker(window, cx) {
                            cx.stop_propagation();
                        } else if this.cancel_edit(cx) {
                            this.focus.focus(window, cx);
                            cx.stop_propagation();
                        }
                    }
                }),
            )
            .child(
                canvas(
                    |_, window, cx| crate::media::inline_video_begin_paint(window, cx),
                    |_, epoch, window, cx| {
                        crate::media::inline_video_finish_paint(epoch, window, cx)
                    },
                )
                .absolute()
                .size_0(),
            )
            .child(header)
            .child(body)
            .when_some(self.composer.clone(), |root, composer| {
                root.child(
                    div()
                        .flex_none()
                        .p_2()
                        .child(crate::composer::cached_composer(composer, window, cx)),
                )
            });
        let overlayed = self.render_overlays(root, px(40.), window, cx);
        div()
            .size_full()
            .when_some(crate::media::default_image_cache(cx), |el, cache| {
                el.image_cache(cache)
            })
            .child(overlayed)
            .into_any_element()
    }
}

#[cfg(test)]
mod close_cleanup_tests {
    use gpui_kit::gpui::{TestAppContext, gpui};

    use super::*;

    fn open_test_popout(
        fixtures: Arc<Fixtures>,
        cx: &mut TestAppContext,
    ) -> gpui_kit::gpui::WindowHandle<PopoutWindow> {
        cx.add_window(move |window, cx| {
            let send: CommandForward = Arc::new(|_| {});
            let on_jump: JumpHandler = Rc::new(|_, _, _, _| {});
            PopoutWindow::new(
                PopoutRequest {
                    kind: PopoutKind::Conversation {
                        channel: ChannelId::from("C0GENERAL"),
                        on_jump,
                    },
                    title: "# general".to_owned(),
                    fixtures,
                    store: None,
                    team: None,
                    send,
                    later_sync: None,
                    display_id: None,
                },
                window,
                cx,
            )
        })
    }

    #[gpui::test]
    fn closing_popout_stops_its_inline_video_and_audio_without_affecting_main_window(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let fixtures = Arc::new(crate::fixtures::load());
        let main_win = cx.add_window(|_, _| gpui::Empty);
        let main_id = main_win.window_id();

        // 1. Closing a pop-out stops an inline video owned by that pop-out.
        let popout1 = open_test_popout(fixtures.clone(), cx);
        let popout1_id = popout1.window_id();
        cx.update(|cx| {
            crate::media::seed_inline_video_in_window_for_test(
                crate::media::InlineVideoMeta {
                    file_id: "F_POP_CLOSE_VID".into(),
                    title: "clip.mp4".into(),
                    url: "https://files.slack.com/pri/clip.mp4".into(),
                    ext: "mp4".into(),
                    ..Default::default()
                },
                true,
                true,
                Some(popout1_id),
                cx,
            );
            assert!(crate::media::inline_video_snapshot("F_POP_CLOSE_VID", cx).is_some());
            let _ = popout1.update(cx, |_, window, _| window.remove_window());
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                crate::media::inline_video_snapshot("F_POP_CLOSE_VID", cx).is_none(),
                "closing pop-out must stop inline video owned by that pop-out"
            );
        });

        // 2. Closing a pop-out stops inline audio owned by that pop-out.
        let popout2 = open_test_popout(fixtures.clone(), cx);
        let popout2_id = popout2.window_id();
        cx.update(|cx| {
            crate::media::seed_inline_audio_in_window_for_test(
                "F_POP_CLOSE_AUD",
                true,
                Some(popout2_id),
                cx,
            );
            assert!(crate::media::audio_state("F_POP_CLOSE_AUD", cx).is_some());
            let _ = popout2.update(cx, |_, window, _| window.remove_window());
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                crate::media::audio_state("F_POP_CLOSE_AUD", cx).is_none(),
                "closing pop-out must stop inline audio owned by that pop-out"
            );
        });

        // 3. Closing an unrelated pop-out leaves the main window's inline video running.
        let popout3 = open_test_popout(fixtures, cx);
        cx.update(|cx| {
            crate::media::seed_inline_video_in_window_for_test(
                crate::media::InlineVideoMeta {
                    file_id: "F_MAIN_STAY".into(),
                    title: "main.mp4".into(),
                    url: "https://files.slack.com/pri/main.mp4".into(),
                    ext: "mp4".into(),
                    ..Default::default()
                },
                true,
                true,
                Some(main_id),
                cx,
            );
            let _ = popout3.update(cx, |_, window, _| window.remove_window());
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(
                crate::media::inline_video_snapshot("F_MAIN_STAY", cx).is_some(),
                "closing a pop-out must not stop inline video owned by the main window"
            );
            crate::media::stop_inline_video_for_window(main_id, cx);
        });
    }

    #[gpui::test]
    fn popout_edit_history_profile_and_image_viewer_lifecycle(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;
        use slackless_core::types::{Edited, File, FileId, UserId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fixtures = Arc::new(crate::fixtures::load());
        let ch = fixtures.channels[0].id.clone();

        // 1. resolve_edit_history_channel never returns an empty ChannelId.
        assert_eq!(
            resolve_edit_history_channel(ChannelId::from(""), Some(&ch)),
            Some(ch.clone())
        );
        assert_eq!(
            resolve_edit_history_channel(ChannelId::from(""), None),
            None
        );
        assert_eq!(
            resolve_edit_history_channel(ChannelId::from("C0EXPLICIT"), Some(&ch)),
            Some(ChannelId::from("C0EXPLICIT"))
        );

        // 2. resolve_profile_jump_target prefers the user's DM when present, else falls back.
        if let Some(dm) = fixtures.dms.iter().find(|c| c.is_im && c.user.is_some()) {
            let uid = dm.user.as_ref().expect("dm has user");
            assert_eq!(
                resolve_profile_jump_target(&fixtures, uid, Some(ch.clone()), None),
                Some((dm.id.clone(), None)),
                "Profile jump must target the user's DM conversation when available"
            );
        }
        assert_eq!(
            resolve_profile_jump_target(
                &fixtures,
                &UserId::from("U_UNKNOWN"),
                Some(ch.clone()),
                Some(Ts::from("1700000100.000100")),
            ),
            Some((ch.clone(), Some(Ts::from("1700000100.000100"))))
        );

        // 3. Popout ImageViewer: opening a second viewer closes/replaces the first, focuses self,
        //    capture-phase keydown delivers Escape even while composer had focus, and closing
        //    the popout via CloseWindow evicts/clears image_viewer.
        type JumpLog = Rc<RefCell<Vec<(ChannelId, Option<Ts>, bool)>>>;
        let jumped: JumpLog = Rc::new(RefCell::new(Vec::new()));
        let jumped_in = Rc::clone(&jumped);
        let msg_ts = Ts::from("1700099111.000100");
        let edited_msg = Message {
            ts: msg_ts.clone(),
            user: Some(fixtures.self_user.clone()),
            text: ":rocket:".into(),
            edited: Some(Edited {
                user: Some(fixtures.self_user.clone()),
                ts: Ts::from("1700099112.000100"),
            }),
            ..Default::default()
        };
        let img_msg = Message {
            ts: Ts::from("1700099113.000100"),
            user: Some(fixtures.self_user.clone()),
            text: "photo attachment".into(),
            files: vec![File {
                id: FileId::from("F_POP_IMG"),
                name: Some("photo.png".into()),
                mimetype: Some("image/png".into()),
                url_private: Some("https://files.slack.com/pri/photo.png".into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let fx_in = fixtures.clone();
        let ch_in = ch.clone();
        let msg_in = img_msg.clone();
        let mut popout_slot: Option<Entity<PopoutWindow>> = None;
        let pop_handle = cx.add_window(|window, cx| {
            let send: CommandForward = Arc::new(|_| {});
            let on_jump: JumpHandler = Rc::new(move |c, t, b, _| {
                jumped_in.borrow_mut().push((c, t, b));
            });
            let win = cx.new(|cx| {
                let mut w = PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump,
                        },
                        title: "# general".to_owned(),
                        fixtures: fx_in,
                        store: None,
                        team: None,
                        send,
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                );
                w.messages = vec![edited_msg, msg_in];
                w
            });
            popout_slot = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let pop = popout_slot.expect("PopoutWindow mounted");
        let mut vcx = gpui_kit::VisualTestContext::from_window(pop_handle.into(), cx);
        vcx.run_until_parked();

        // Clicking `(edited)` badge routes non-empty popout channel into on_jump.
        let edited_bounds = vcx
            .debug_bounds("msg-1700099111.000100-edited-jumbo")
            .expect("edited badge rendered in PopoutWindow");
        vcx.simulate_click(edited_bounds.center(), Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            jumped.borrow().as_slice(),
            &[(ch.clone(), Some(msg_ts.clone()), false)],
            "Popout (edited) click must jump with popout's own ChannelId"
        );

        // Cached Rc<Message> pointer is reused across frames for BodyCache hits.
        let (rc1, rc2) = vcx.read(|cx| {
            let w = pop.read(cx);
            (w.cached_message_rc(&img_msg), w.cached_message_rc(&img_msg))
        });
        assert!(
            Rc::ptr_eq(&rc1, &rc2),
            "PopoutWindow::cached_message_rc must reuse Rc pointer for BodyCache hits"
        );

        // Focus composer, then open ImageViewer: focus must shift to popout root and Escape must
        // close ImageViewer via capture-phase key handling without composer swallowing it.
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                if let Some(composer) = w.composer.clone() {
                    composer.update(cx, |c, cx| c.focus_input(window, cx));
                }
                w.handle_message_action(
                    ch.clone(),
                    img_msg.clone(),
                    crate::actions::MessageAction::OpenImage(
                        crate::image_viewer::ImageOrigin::File(0),
                    ),
                    window,
                    cx,
                );
                assert!(w.image_viewer.is_some(), "ImageViewer must open in popout");
                // Opening a second time replaces the first cleanly.
                let first_id = w.image_viewer.as_ref().map(|v| v.entity_id());
                w.handle_message_action(
                    ch.clone(),
                    img_msg.clone(),
                    crate::actions::MessageAction::OpenImage(
                        crate::image_viewer::ImageOrigin::File(0),
                    ),
                    window,
                    cx,
                );
                let second_id = w.image_viewer.as_ref().map(|v| v.entity_id());
                assert_ne!(
                    first_id, second_id,
                    "re-opening ImageViewer must close and replace prior instance"
                );
            });
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.read(|cx| {
            assert!(
                pop.read(cx).image_viewer.is_none(),
                "Escape must close PopoutWindow ImageViewer even when composer was focused"
            );
        });

        // Re-open viewer and dispatch CloseWindow action: must close viewer cleanly.
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.handle_message_action(
                    ch.clone(),
                    img_msg.clone(),
                    crate::actions::MessageAction::OpenImage(
                        crate::image_viewer::ImageOrigin::File(0),
                    ),
                    window,
                    cx,
                );
                assert!(w.image_viewer.is_some());
            });
            let _ = window.draw(cx);
            window.dispatch_action(Box::new(crate::menu_bar::CloseWindow), cx);
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn popout_virtualizes_120_message_channel_and_syncs_append_edit_delete_and_blockkit(
        cx: &mut TestAppContext,
    ) {
        use gpui::ListOffset;
        use slackless_core::types::{Block, UserId};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        let ch = ChannelId::from("C0GENERAL");
        let me = fx.self_user.clone();
        let mut msgs: Vec<Message> = (1..=119u32)
            .map(|i| Message {
                ts: Ts::from(format!("1700100{i:03}.000100")),
                user: Some(if i % 2 == 0 {
                    me.clone()
                } else {
                    UserId::from("U0ALICE")
                }),
                text: format!("Popout virtualized message #{i}"),
                ..Default::default()
            })
            .collect();
        // Include an interactive Block Kit message at the tail to verify `kit` wiring.
        msgs.push(Message {
            ts: Ts::from("1700100120.000100"),
            user: Some(me.clone()),
            text: "Block Kit checklist".into(),
            blocks: vec![Block::Unknown {
                r#type: "actions".into(),
                raw: crate::blockkit::serde_json::json!({
                    "type": "actions",
                    "block_id": "popout_bk",
                    "elements": [{
                        "type": "checkboxes",
                        "action_id": "popout_check",
                        "options": [{
                            "value": "ship",
                            "text": { "type": "plain_text", "text": "Ready to ship" }
                        }]
                    }]
                }),
            }],
            ..Default::default()
        });
        fx.messages.insert(ch.clone(), msgs);
        let fixtures = Arc::new(fx);

        let popout_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let popout_slot_in = Rc::clone(&popout_slot);
        let ch_in = ch.clone();
        let fx_in = fixtures.clone();
        let pop_handle = cx.open_window(size(px(720.), px(520.)), move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general".to_owned(),
                        fixtures: fx_in,
                        store: None,
                        team: None,
                        send: Arc::new(|_| {}),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *popout_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let pop = popout_slot
            .borrow_mut()
            .take()
            .expect("PopoutWindow mounted");
        let mut vcx = gpui_kit::VisualTestContext::from_window(pop_handle.into(), cx);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // 1. Virtualized list tracks all 120 rows while rendering only a viewport window near tail.
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.rows.len(), 120);
            assert_eq!(w.list_state.item_count(), w.rows.len());
            assert!(
                w.list_state.logical_scroll_top().item_ix > 0,
                "initial 120-message popout should start scrolled to the tail"
            );
            assert!(
                w.list_state.bounds_for_item(0).is_none(),
                "off-screen row 0 must be virtualized out of layout when scrolled to tail"
            );
            assert!(
                w.list_state.bounds_for_item(119).is_some(),
                "tail row 119 must be laid out in viewport"
            );
        });

        // 2. Scroll to middle, then append a new message: list_state grows to 121 and scrolls to tail.
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.list_state.scroll_to(ListOffset {
                    item_ix: 10,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            assert_eq!(pop.read(cx).list_state.logical_scroll_top().item_ix, 10);
        });
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                let content = crate::composer::content_of("Appended popout reply", &w.fixtures);
                w.send_content(content, cx);
                assert_eq!(w.rows.len(), 121);
                assert_eq!(w.list_state.item_count(), 121);
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert!(
                w.list_state.logical_scroll_top().item_ix > 10,
                "appending a message must scroll the virtualized popout list to the end"
            );
            assert!(w.list_state.bounds_for_item(120).is_some());
        });

        // 3. Inline edit start -> cancel -> start -> save keeps `rows` and `list_state` in sync.
        let edit_target = vcx.read(|cx| pop.read(cx).messages[118].clone());
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.start_edit(ch.clone(), &edit_target, window, cx);
                assert_eq!(w.list_state.item_count(), w.rows.len());
                assert!(matches!(w.rows[118], PopoutRow::Edit { index: 118, .. }));
                assert!(w.cancel_edit(cx));
                assert!(w.editing.is_none());
                assert_eq!(w.list_state.item_count(), w.rows.len());
                assert!(matches!(w.rows[118], PopoutRow::Message { index: 118, .. }));

                w.start_edit(ch.clone(), &edit_target, window, cx);
                assert_eq!(w.list_state.item_count(), w.rows.len());
                assert!(matches!(w.rows[118], PopoutRow::Edit { index: 118, .. }));
                let input = w.editing.as_ref().expect("editing state").2.clone();
                input.update(cx, |s, cx| {
                    s.set_value("Edited virtualized row", window, cx)
                });
                w.save_edit(Some(window), cx);
                assert!(w.editing.is_none());
                assert_eq!(w.list_state.item_count(), w.rows.len());
                assert!(matches!(w.rows[118], PopoutRow::Message { index: 118, .. }));
                assert_eq!(w.messages[118].text, "Edited virtualized row");
            });
            let _ = window.draw(cx);
        });

        // 4. Delete syncs both `rows` and `list_state` cleanly (via DismissEphemeral & live refresh).
        let del_target = vcx.read(|cx| pop.read(cx).messages[118].clone());
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.handle_message_action(
                    ch.clone(),
                    del_target,
                    crate::actions::MessageAction::DismissEphemeral,
                    window,
                    cx,
                );
                assert_eq!(w.rows.len(), 120);
                assert_eq!(w.list_state.item_count(), 120);
            });
            let _ = window.draw(cx);
        });
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                let mut trimmed = w.messages.clone();
                trimmed.remove(50);
                w.apply_refreshed_messages(trimmed, cx);
                assert_eq!(w.rows.len(), 119);
                assert_eq!(w.list_state.item_count(), 119);
            });
            let _ = window.draw(cx);
        });

        // 5. BlockKitState is wired into rendered rows: clicking the interactive Block Kit
        //    checkbox clears its block error in `PopoutWindow::kit` and remeasures cleanly.
        vcx.update(|window, cx| {
            let kit = pop.read(cx).kit.clone();
            kit.update(cx, |k, cx| {
                k.set_block_errors(HashMap::from([(
                    "popout_bk".to_owned(),
                    "Required".to_owned(),
                )]));
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            assert_eq!(
                pop.read(cx).kit.read(cx).block_error("popout_bk"),
                Some("Required")
            );
        });
        let cb_bounds = vcx
            .debug_bounds("bk-1700100120.000100/popout_bk/popout_check-ship")
            .expect("interactive Block Kit checkbox rendered in virtualized popout tail");
        vcx.simulate_click(cb_bounds.center(), gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(
                w.kit.read(cx).block_error("popout_bk"),
                None,
                "clicking Block Kit checkbox must update PopoutWindow::kit"
            );
            assert_eq!(w.list_state.item_count(), w.rows.len());
        });
    }

    #[gpui::test]
    fn popout_prepares_blockkit_inputs_and_handles_external_select_and_call_refresh(
        cx: &mut TestAppContext,
    ) {
        use slackless_core::CollabCommand;
        use slackless_core::types::Block;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        let ch = ChannelId::from("C0GENERAL");
        let me = fx.self_user.clone();
        let msg0_ts = Ts::from("1700200001.000100");
        let msg1_ts = Ts::from("1700200002.000100");
        let raw_input_block = crate::blockkit::serde_json::json!({
            "type": "input",
            "block_id": "b_txt",
            "optional": false,
            "label": { "type": "plain_text", "text": "Note" },
            "element": {
                "type": "plain_text_input",
                "action_id": "a_txt",
                "placeholder": { "type": "plain_text", "text": "Write a note" }
            }
        });
        let raw_ext_block = crate::blockkit::serde_json::json!({
            "type": "actions",
            "block_id": "b_ext",
            "elements": [{
                "type": "external_select",
                "action_id": "a_ext",
                "min_query_length": 0,
                "placeholder": { "type": "plain_text", "text": "Ticket" }
            }]
        });
        fx.messages.insert(
            ch.clone(),
            vec![
                Message {
                    ts: msg0_ts.clone(),
                    user: Some(me.clone()),
                    text: String::new(),
                    blocks: vec![Block::Unknown {
                        r#type: "input".into(),
                        raw: raw_input_block.clone(),
                    }],
                    ..Default::default()
                },
                Message {
                    ts: msg1_ts.clone(),
                    user: Some(me),
                    text: "Pick a ticket".into(),
                    blocks: vec![Block::Unknown {
                        r#type: "actions".into(),
                        raw: raw_ext_block,
                    }],
                    ..Default::default()
                },
            ],
        );
        let fixtures = Arc::new(fx);

        let popout_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let popout_slot_in = Rc::clone(&popout_slot);
        let ch_in = ch.clone();
        let fx_in = fixtures.clone();
        let pop_handle = cx.open_window(size(px(720.), px(520.)), move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general".to_owned(),
                        fixtures: fx_in,
                        store: None,
                        team: None,
                        send: Arc::new(|_| {}),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *popout_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let pop = popout_slot
            .borrow_mut()
            .take()
            .expect("PopoutWindow mounted");
        let mut vcx = gpui_kit::VisualTestContext::from_window(pop_handle.into(), cx);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // 1. Lazy `prepare_inputs` mounts an interactive `plain_text_input` backed by `self.kit`.
        let row0 = vcx.read(|cx| {
            pop.read(cx)
                .list_state
                .bounds_for_item(0)
                .expect("plain_text_input row must be laid out")
        });
        vcx.simulate_click(
            point(row0.left() + px(140.), row0.bottom() - px(22.)),
            gpui_kit::Modifiers::default(),
        );
        vcx.simulate_input("ship it");
        vcx.run_until_parked();
        vcx.read(|cx| {
            let kit = pop.read(cx).kit.clone();
            let values = crate::blockkit::collect_modal_state_errors(
                &msg0_ts,
                std::slice::from_ref(&raw_input_block),
                &kit,
                cx,
            )
            .expect("prepared plain_text_input must accept typed input in PopoutWindow");
            assert_eq!(values["b_txt"]["a_txt"]["value"].as_str(), Some("ship it"));
        });

        // 2. `external_select` mounts its prepared query input above the dropdown and hydrates
        //    deterministic sample options into `self.kit` when clicked.
        let load_bounds = vcx
            .debug_bounds("bk-ext-load-1700200002.000100/b_ext/a_ext")
            .expect("external_select Search button must render in sample popout");
        let select_bounds = vcx
            .debug_bounds("bk-1700200002.000100/b_ext/a_ext")
            .expect("external_select dropdown must render in sample popout");
        assert!(
            load_bounds.bottom() <= select_bounds.top() + px(1.),
            "prepared external_select must stack its query + Search row above the dropdown"
        );
        vcx.simulate_click(
            point(load_bounds.left() - px(40.), load_bounds.center().y),
            gpui_kit::Modifiers::default(),
        );
        vcx.simulate_keystrokes("OPS");
        vcx.simulate_click(load_bounds.center(), gpui_kit::Modifiers::default());
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let kit = pop.read(cx).kit.clone();
            let next_req = kit.update(cx, |k, _| {
                k.begin_suggestion_request("1700200002.000100/b_ext/a_ext", "OPS")
            });
            assert!(
                next_req.is_some(),
                "sample on_suggest must hydrate kit immediately and clear loading state"
            );
        });
        drop(vcx);

        // 3. In live mode, `on_call_refresh` forwards `CollabCommand::FetchCallInfo` through
        //    `self.send`, while `on_suggest` stays `None` until Event::BlockSuggestions broadcasts.
        let mut live_fx = crate::fixtures::load();
        live_fx.sample = false;
        let sent: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let sent_in = Arc::clone(&sent);
        let live_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let live_slot_in = Rc::clone(&live_slot);
        let live_ch = ch;
        let live_handle = cx.open_window(size(px(720.), px(520.)), move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: live_ch,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general".to_owned(),
                        fixtures: Arc::new(live_fx),
                        store: None,
                        team: None,
                        send: Arc::new(move |cmd| {
                            if let Ok(mut guard) = sent_in.lock() {
                                guard.push(cmd);
                            }
                        }),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *live_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let live_pop = live_slot
            .borrow_mut()
            .take()
            .expect("live PopoutWindow mounted");
        let mut live_vcx = gpui_kit::VisualTestContext::from_window(live_handle.into(), cx);
        let on_call_refresh = live_vcx.read(|cx| {
            let w = live_pop.read(cx);
            let hooks = w.block_kit_hooks();
            assert!(
                hooks.on_suggest.is_none(),
                "live popout must not enable external_select loading without response broadcast"
            );
            hooks
                .on_call_refresh
                .expect("live popout must wire on_call_refresh")
        });
        live_vcx.update(|_, cx| {
            on_call_refresh("R0POPCALL".to_owned(), cx);
        });
        let cmds = sent.lock().expect("sent commands lock");
        assert!(
            cmds.iter().any(|cmd| matches!(
                cmd,
                Command::Collab(CollabCommand::FetchCallInfo { call_id }) if call_id == "R0POPCALL"
            )),
            "live popout on_call_refresh must dispatch FetchCallInfo"
        );
        drop(cmds);

        live_vcx.update(|_, cx| {
            notify_call_info_loaded(
                "R0POPCALL".to_owned(),
                slackless_core::api::CallInfo {
                    id: "R0POPCALL".into(),
                    title: Some("Popout Sync".into()),
                    ..Default::default()
                },
                cx,
            );
        });
        live_vcx.run_until_parked();
        live_vcx.read(|cx| {
            let info = live_pop
                .read(cx)
                .kit
                .read(cx)
                .call_info("R0POPCALL")
                .expect("notify_call_info_loaded must hydrate live PopoutWindow::kit");
            assert_eq!(info.title.as_deref(), Some("Popout Sync"));
        });
    }

    #[gpui::test]
    fn popout_refresh_preserves_scrolled_up_viewport_and_follows_at_bottom(
        cx: &mut TestAppContext,
    ) {
        use gpui::ListOffset;
        use slackless_core::types::UserId;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        let ch = ChannelId::from("C0GENERAL");
        let me = fx.self_user.clone();
        let make_msg = |i: u32| Message {
            ts: Ts::from(format!("1700300{i:03}.000100")),
            user: Some(if i % 2 == 0 {
                me.clone()
            } else {
                UserId::from("U0ALICE")
            }),
            text: format!("Scroll preservation message #{i}"),
            ..Default::default()
        };
        let initial_msgs: Vec<Message> = (1..=80u32).map(&make_msg).collect();
        fx.messages.insert(ch.clone(), initial_msgs);
        let fixtures = Arc::new(fx);

        let popout_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let popout_slot_in = Rc::clone(&popout_slot);
        let ch_in = ch;
        let pop_handle = cx.open_window(size(px(720.), px(420.)), move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general".to_owned(),
                        fixtures,
                        store: None,
                        team: None,
                        send: Arc::new(|_| {}),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *popout_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let pop = popout_slot
            .borrow_mut()
            .take()
            .expect("PopoutWindow mounted");
        let mut vcx = gpui_kit::VisualTestContext::from_window(pop_handle.into(), cx);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // 1. Initially at the bottom: a live incoming message auto-follows to the new tail.
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert!(w.is_scrolled_near_bottom());
            assert!(w.list_state.bounds_for_item(79).is_some());
        });
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                let mut next = w.messages.clone();
                next.push(make_msg(81));
                w.apply_refreshed_messages(next, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.rows.len(), 81);
            assert!(w.is_scrolled_near_bottom());
            assert!(
                w.list_state.bounds_for_item(80).is_some(),
                "live message arriving while at bottom must auto-scroll to tail"
            );
        });

        // 2. Scroll up into earlier history: a live incoming message must NOT yank the viewport.
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                w.list_state.scroll_to(ListOffset {
                    item_ix: 12,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.list_state.logical_scroll_top().item_ix, 12);
            assert!(!w.is_scrolled_near_bottom());
        });
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                let mut next = w.messages.clone();
                next.push(make_msg(82));
                w.apply_refreshed_messages(next, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.rows.len(), 82);
            assert_eq!(w.list_state.item_count(), 82);
            assert_eq!(
                w.list_state.logical_scroll_top().item_ix,
                12,
                "live message arriving while scrolled up must preserve reader's viewport position"
            );
            assert!(!w.is_scrolled_near_bottom());
        });

        // 3. Sending a message while scrolled up still scrolls unconditionally to the end,
        //    and subsequent live refreshes resume following the tail.
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                let content = crate::composer::content_of("User sent reply", &w.fixtures);
                w.send_content(content, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.rows.len(), 83);
            assert!(w.list_state.logical_scroll_top().item_ix > 12);
            assert!(w.list_state.bounds_for_item(82).is_some());
            assert!(w.is_scrolled_near_bottom());
        });
        vcx.update(|window, cx| {
            pop.update(cx, |w, cx| {
                let mut next = w.messages.clone();
                let mut newer = make_msg(84);
                newer.ts = Ts::from("2000000001.000100");
                next.push(newer);
                w.apply_refreshed_messages(next, cx);
            });
            let _ = window.draw(cx);
        });
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.rows.len(), 84);
            assert!(
                w.list_state.bounds_for_item(83).is_some(),
                "after returning to bottom, live refresh must resume auto-scrolling to tail"
            );
        });
    }

    #[gpui::test]
    fn popout_display_prefs_tracks_all_layout_fields_and_notifies_on_non_height_changes(
        cx: &mut TestAppContext,
    ) {
        use std::cell::Cell;

        use crate::preferences::DisplayPrefs;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            cx.set_global(DisplayPrefs::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut fx = crate::fixtures::load();
        let ch = ChannelId::from("C0GENERAL");
        let me = fx.self_user.clone();
        let normal_msg = Message {
            ts: Ts::from("1700400001.000100"),
            user: Some(me.clone()),
            text: ":rocket:".into(),
            ..Default::default()
        };
        let mut deleted_msg = Message {
            ts: Ts::from("1700400002.000100"),
            user: Some(me),
            text: "deleted ghost".into(),
            reply_count: Some(0),
            ..Default::default()
        };
        deleted_msg.extra.insert(
            crate::bridge::DELETED_EXTRA_KEY.to_owned(),
            serde_json::Value::Bool(true),
        );
        fx.messages
            .insert(ch.clone(), vec![normal_msg, deleted_msg]);
        let fixtures = Arc::new(fx);

        let popout_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let popout_slot_in = Rc::clone(&popout_slot);
        let ch_in = ch;
        let pop_handle = cx.open_window(size(px(720.), px(520.)), move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: ch_in,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# general".to_owned(),
                        fixtures,
                        store: None,
                        team: None,
                        send: Arc::new(|_| {}),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *popout_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let pop = popout_slot
            .borrow_mut()
            .take()
            .expect("PopoutWindow mounted");
        let mut vcx = gpui_kit::VisualTestContext::from_window(pop_handle.into(), cx);
        let notify_count = Rc::new(Cell::new(0usize));
        let notify_in = Rc::clone(&notify_count);
        let _obs = vcx.update(|_, cx| {
            cx.observe(&pop, move |_, _| {
                notify_in.set(notify_in.get() + 1);
            })
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.rows.len(), 1);
            assert_eq!(w.display_layout_key, layout_key_of(DisplayPrefs::default()));
        });

        // 1. Toggling `large_files`, `link_previews`, `jumbomoji`, and `emoji_text_mode` updates
        //    `display_layout_key` and notifies/remeasures cleanly.
        let before = notify_count.get();
        let layout_prefs = DisplayPrefs {
            large_files: false,
            link_previews: false,
            jumbomoji: false,
            emoji_text_mode: true,
            ..DisplayPrefs::default()
        };
        vcx.update(|window, cx| {
            cx.set_global(layout_prefs);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.display_layout_key, layout_key_of(layout_prefs));
            assert!(
                notify_count.get() > before,
                "layout DisplayPrefs toggle must notify PopoutWindow"
            );
        });

        // 2. Changing BOTH `show_deleted_messages` and `compact` in a single global update runs
        //    row sync AND layout-key remeasure independently.
        let before_both = notify_count.get();
        let both_prefs = DisplayPrefs {
            show_deleted_messages: true,
            compact: true,
            ..layout_prefs
        };
        vcx.update(|window, cx| {
            cx.set_global(both_prefs);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert!(w.show_deleted_messages);
            assert_eq!(w.display_layout_key, layout_key_of(both_prefs));
            assert_eq!(w.rows.len(), 2);
            assert_eq!(w.list_state.item_count(), 2);
            assert!(notify_count.get() > before_both);
        });

        // 3. Changing non-height prefs (`clock_24h`, `display_names_only`, `underline_links`)
        //    leaves `display_layout_key` unchanged while still notifying immediately for repaint.
        let before_non_height = notify_count.get();
        let key_before = vcx.read(|cx| pop.read(cx).display_layout_key);
        let non_height_prefs = DisplayPrefs {
            clock_24h: true,
            display_names_only: true,
            underline_links: true,
            ..both_prefs
        };
        vcx.update(|window, cx| {
            cx.set_global(non_height_prefs);
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.read(|cx| {
            let w = pop.read(cx);
            assert_eq!(w.display_layout_key, key_before);
            assert!(
                notify_count.get() > before_non_height,
                "non-height DisplayPrefs toggle (clock_24h, display_names_only, underline_links) must still notify PopoutWindow"
            );
        });
    }

    #[gpui::test]
    fn popout_resync_on_reconnect_and_update_fixtures_propagate_live_updates(
        cx: &mut TestAppContext,
    ) {
        use std::cell::{Cell, RefCell};
        use std::sync::PoisonError;

        use slackless_core::types::{Profile, User, UserId};
        use slackless_core::{ChannelCommand, MessagingCommand};

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let mut base = crate::fixtures::load();
        base.sample = false;
        let team = TeamId::from("T0LIVE");
        let ch = ChannelId::from("C0ENG");
        let thread_ts = Ts::from("1700000001.000100");
        let fixtures = Arc::new(base);

        let conv_cmds: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let conv_cmds_in = Arc::clone(&conv_cmds);
        let conv_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let conv_slot_in = Rc::clone(&conv_slot);
        let conv_fx = Arc::clone(&fixtures);
        let conv_ch = ch.clone();
        let conv_team = team.clone();
        let _conv_win = cx.add_window(move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Conversation {
                            channel: conv_ch,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "# engineering".to_owned(),
                        fixtures: conv_fx,
                        store: None,
                        team: Some(conv_team),
                        send: Arc::new(move |cmd| {
                            conv_cmds_in
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(cmd);
                        }),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *conv_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let conv_popout = conv_slot.borrow_mut().take().expect("conversation popout");

        let thread_cmds: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let thread_cmds_in = Arc::clone(&thread_cmds);
        let thread_slot: Rc<RefCell<Option<Entity<PopoutWindow>>>> = Rc::new(RefCell::new(None));
        let thread_slot_in = Rc::clone(&thread_slot);
        let thread_fx = Arc::clone(&fixtures);
        let thread_ch = ch.clone();
        let thread_root = thread_ts.clone();
        let thread_team = team.clone();
        let _thread_win = cx.add_window(move |window, cx| {
            let win = cx.new(|cx| {
                PopoutWindow::new(
                    PopoutRequest {
                        kind: PopoutKind::Thread {
                            channel: thread_ch,
                            thread_ts: thread_root,
                            on_jump: Rc::new(|_, _, _, _| {}),
                        },
                        title: "Thread in #engineering".to_owned(),
                        fixtures: thread_fx,
                        store: None,
                        team: Some(thread_team),
                        send: Arc::new(move |cmd| {
                            thread_cmds_in
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(cmd);
                        }),
                        later_sync: None,
                        display_id: None,
                    },
                    window,
                    cx,
                )
            });
            *thread_slot_in.borrow_mut() = Some(win.clone());
            gpui_kit::component::Root::new(win, window, cx)
        });
        let thread_popout = thread_slot.borrow_mut().take().expect("thread popout");

        // 1. Reconnect resync dispatches FetchLatestHistory for Conversation and OpenThread for Thread.
        cx.update(|cx| {
            resync_on_reconnect(0, Some(&team), cx);
        });
        let got_conv = conv_cmds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            got_conv.iter().any(|c| matches!(
                c,
                Command::Channel(ChannelCommand::FetchLatestHistory(c)) if *c == ch
            )),
            "conversation popout must dispatch FetchLatestHistory on reconnect: {got_conv:?}"
        );
        let got_thread = thread_cmds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            got_thread.iter().any(|c| matches!(
                c,
                Command::Messaging(MessagingCommand::OpenThread {
                    channel,
                    thread_ts: ts,
                }) if *channel == ch && *ts == thread_ts
            )),
            "thread popout must dispatch OpenThread on reconnect: {got_thread:?}"
        );

        // 2. update_fixtures propagates newly resolved users and custom emoji aliases and notifies.
        let notifies = Rc::new(Cell::new(0usize));
        let notifies_in = Rc::clone(&notifies);
        let _obs = cx.update(|cx| {
            cx.observe(&conv_popout, move |_, _| {
                notifies_in.set(notifies_in.get() + 1);
            })
        });
        let new_uid = UserId::from("U9NEW");
        let mut updated = fixtures.with_users(vec![User {
            id: new_uid.clone(),
            name: "zara".to_owned(),
            profile: Profile {
                display_name: Some("Zara Live".to_owned()),
                real_name: Some("Zara Live".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }]);
        updated
            .custom_emoji_aliases
            .insert("shipit_live".to_owned(), "rocket".to_owned());
        let updated = Arc::new(updated);
        cx.update(|cx| {
            update_fixtures_for_workspace(0, Some(&team), Arc::clone(&updated), cx);
        });
        cx.update(|cx| {
            let conv = conv_popout.read(cx);
            assert_eq!(conv.fixtures.user_name(&new_uid), "Zara Live");
            assert_eq!(
                conv.fixtures
                    .custom_emoji_aliases
                    .get("shipit_live")
                    .map(String::as_str),
                Some("rocket")
            );
            let thread = thread_popout.read(cx);
            assert_eq!(thread.fixtures.user_name(&new_uid), "Zara Live");
            assert!(
                notifies.get() >= 1,
                "update_fixtures must notify PopoutWindow"
            );
        });
    }
}
