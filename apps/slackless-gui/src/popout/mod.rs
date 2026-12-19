//! Popped-out secondary GPUI windows for a conversation, thread, Activity feed, Saved/Later,
//! Canvas, Files, or native Huddle (`F-CORE-010`, `F-CORE-026`, `F-CORE-109`, `F-SHELL-149`):
//! lightweight native window that observes the main window's live entities for real-time updates
//! and jumps back to the main window when an Activity or Saved item is clicked.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gpui_kit::component::TitleBar;
use gpui_kit::component::input::TextareaState;
use gpui_kit::component::{ActiveTheme as _, ResizableState, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Bounds, Context, DisplayId, Entity, EventEmitter, FocusHandle, Focusable,
    Global, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Point, Render,
    ScrollHandle, SharedString, Styled as _, Subscription, WeakEntity, Window, WindowBounds,
    WindowOptions, canvas, div, point, px, size,
};
use gpui_kit::open_window;
use slackless_core::types::{ChannelId, Message, TeamId, Ts};
use slackless_core::{Command, SharedStore};

use crate::activity::{ActivityFeed, ActivityPopoutGuard};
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
    toggled_deleted: HashSet<Ts>,
    body_cache: RefCell<BodyCache>,
    message_rcs: RefCell<HashMap<Ts, Rc<Message>>>,
    scroll: ScrollHandle,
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
        let win_id = window.window_handle().window_id();
        let weak_close = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak_close.update(cx, |this, cx| {
                this.close_image_viewer(window, cx);
            });
            crate::media::stop_inline_video_for_window(win_id, cx);
            crate::media::stop_inline_audio_for_window(win_id, cx);
            true
        });
        cx.on_release(move |this: &mut PopoutWindow, cx| {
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
                this.saved = later
                    .read(cx)
                    .saved_in(workspace)
                    .into_iter()
                    .filter(|(c, _)| *c == target_ch)
                    .map(|(_, ts)| ts)
                    .collect();
                cx.notify();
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
        let show_deleted_messages = crate::preferences::display_prefs(cx).show_deleted_messages;
        if has_composer {
            subscriptions.push(cx.observe_global::<crate::preferences::DisplayPrefs>(
                |this, cx| {
                    let show_deleted = crate::preferences::display_prefs(cx).show_deleted_messages;
                    if this.show_deleted_messages != show_deleted {
                        this.show_deleted_messages = show_deleted;
                        this.toggled_deleted.clear();
                        this.reload_from_store(cx);
                        cx.notify();
                    }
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
        let huddle_drawer_resizable = cx.new(|_| ResizableState::default());
        subscriptions.push(cx.observe(&huddle_drawer_resizable, |_this, _state, cx| {
            cx.notify();
        }));
        let scroll = ScrollHandle::new();
        if !initial.is_empty() {
            scroll.scroll_to_bottom();
        }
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
            toggled_deleted: HashSet::new(),
            body_cache: RefCell::new(BodyCache::default()),
            message_rcs: RefCell::new(HashMap::new()),
            scroll,
            focus,
            image_viewer: None,
            _viewer_sub: None,
            _subscriptions: subscriptions,
        };
        if win.store.is_some() && has_composer {
            win.reload_from_store(cx);
        }
        win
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
        let jump_for_links = self.jump_handler();
        let own_channel = match &self.kind {
            PopoutKind::Conversation { channel, .. } | PopoutKind::Thread { channel, .. } => {
                Some(channel.clone())
            }
            PopoutKind::Canvas { channel, .. } => channel.clone(),
            PopoutKind::Activity { .. }
            | PopoutKind::Later { .. }
            | PopoutKind::Files { .. }
            | PopoutKind::Huddle { .. } => None,
        };
        let fixtures_for_links = Arc::clone(&self.fixtures);
        let links: LinkHandler = Rc::new(move |target, _, cx| match target {
            LinkTarget::Url(url) => cx.open_url(url.as_ref()),
            LinkTarget::Channel(channel) => jump_for_links(channel.clone(), None, false, cx),
            LinkTarget::Thread { channel, thread_ts } => {
                jump_for_links(channel.clone(), Some(thread_ts.clone()), true, cx)
            }
            LinkTarget::EditHistory { channel, ts } => {
                if let Some(target_ch) = resolve_edit_history_channel(channel, own_channel.as_ref())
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
        let header = self.render_header(cx);
        let body = match &self.kind {
            PopoutKind::Conversation {
                channel, on_jump, ..
            } => self.render_messages_body(channel.clone(), on_jump.clone(), true, &links, cx),
            PopoutKind::Thread {
                channel, on_jump, ..
            } => self.render_messages_body(channel.clone(), on_jump.clone(), false, &links, cx),
            PopoutKind::Activity { on_jump, .. } => self.render_activity_body(on_jump.clone(), cx),
            PopoutKind::Later { on_jump, .. } => self.render_later_body(on_jump.clone(), cx),
            PopoutKind::Canvas {
                doc,
                file_id,
                channel,
                open_browser_url,
                on_jump,
            } => self.render_canvas_body(doc, file_id, channel, open_browser_url, on_jump, cx),
            PopoutKind::Files { .. } => self.render_files_body(cx),
            PopoutKind::Huddle { .. } => v_flex().id("popout-huddle-noop").flex_1(),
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
                        } else if this.editing.take().is_some() {
                            this.focus.focus(window, cx);
                            cx.stop_propagation();
                            cx.notify();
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
}
