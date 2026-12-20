//! Native in-app video playback engine for inline chat cards and reusable video rendering/transport
//! helpers.
//!
//! On macOS this drives [`slackless_core::huddle::NativeVideoPlayer`] (`AVPlayer` +
//! `AVPlayerItemVideoOutput`) with zero-copy `420f` IOSurface `CVPixelBuffer` frames painted
//! directly through GPUI's Metal surface path (`window.paint_surface`). Only one inline video
//! plays at a time, and expanding to [`crate::image_viewer::ImageViewer`] hands off the exact
//! playback position cleanly with zero duplicate audio.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AsyncApp, Bounds, Canvas, EntityId, Global, Hsla, ImageSource,
    InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, ParentElement as _, Pixels, SharedString, Styled as _, Window,
    WindowId, canvas, div, px, relative, rgb,
};
use slackless_core::huddle::{
    NativeVideoPlayer, TranscriptionProvider, resolve_local_file_provider,
};
use slackless_core::types::{ChannelId, FileId, Ts, UserId};

use super::audio_player::fetch_cached_media;
use super::downloads::fetcher_for_url;

#[cfg(target_os = "macos")]
pub type VideoSurface = slackless_core::huddle::MacVideoSurface;

#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub struct VideoSurface;

/// ~30 fps refresh cadence while a video is actively playing or settling after a seek.
pub(crate) const VIDEO_FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// Number of frames to keep polling after a pause/seek so decoded seek frames land smoothly.
const SETTLE_TICKS: u32 = 15;
/// Brief window after a seek/control interaction during which paused panes bypass `cached_pane`
/// so the newly decoded frame or updated transport control paints immediately.
const CONTROL_SETTLE_WINDOW: Duration = Duration::from_millis(550);
/// Minimum scrub drag delta (seconds) between consecutive `AVPlayer::seek` calls while dragging.
const SCRUB_DRAG_MIN_DELTA_SECS: f64 = 0.05;

/// Snapshot of an inline chat video's current playback state.
#[derive(Clone, Debug)]
pub struct InlineVideoSnapshot {
    pub loading: bool,
    pub playing: bool,
    pub muted: bool,
    pub ended: bool,
    pub failed: bool,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub rate: f32,
    pub width: u32,
    pub height: u32,
    pub surface: Option<Arc<VideoSurface>>,
}

/// Metadata describing the currently playing inline video so the floating mini-player /
/// picture-in-picture dock can show its title, jump back to its source message, or expand cleanly
/// into [`crate::image_viewer::ImageViewer`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineVideoMeta {
    pub file_id: String,
    pub title: String,
    pub channel: Option<ChannelId>,
    pub message_ts: Option<Ts>,
    pub url: String,
    pub ext: String,
    pub duration_ms: Option<u64>,
    pub poster_url: Option<String>,
    pub inline_transcript: Option<String>,
    pub vtt_url: Option<String>,
    pub download: Option<(String, String)>,
    pub user: Option<UserId>,
    pub taken_at: Option<i64>,
}

/// Snapshot rendered by the floating mini-player / picture-in-picture dock: the playing clip's
/// metadata is shared, not copied, on every frame it shows.
#[derive(Clone, Debug)]
pub struct PipVideoSnapshot {
    pub meta: Rc<InlineVideoMeta>,
    pub snapshot: InlineVideoSnapshot,
}

/// Carried-over inline playback state when expanding a video into [`crate::image_viewer::ImageViewer`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InlineVideoHandoff {
    pub position_secs: f64,
    pub rate: f32,
    pub muted: bool,
}

impl InlineVideoHandoff {
    fn has_carryover(&self) -> bool {
        (self.position_secs.is_finite() && self.position_secs > 0.05)
            || (self.rate - 1.0).abs() > 0.01
            || self.muted
    }
}

struct ActiveInlineVideo {
    generation: u64,
    tick_gen: u64,
    owner_window: Option<WindowId>,
    file_id: String,
    meta: Rc<InlineVideoMeta>,
    loading: bool,
    player: Option<NativeVideoPlayer>,
    /// The newest frame, copied once per tick (or playback control); renders read it.
    last_frame: Option<Arc<VideoSurface>>,
    last_painted_epoch: u64,
    inline_in_viewport: bool,
    confirmed_inline_visible: bool,
    pip_engaged: bool,
    /// Deadline until which a recent seek or transport control keeps `inline_media_active` true.
    settle_until: Option<Instant>,
}

impl ActiveInlineVideo {
    fn is_actively_rendering(&self) -> bool {
        if self.loading || self.pip_engaged {
            return true;
        }
        if self
            .settle_until
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return true;
        }
        self.player.as_ref().is_some_and(|player| {
            let st = player.state();
            st.playing && !st.ended && !st.failed
        })
    }
}

#[derive(Default)]
struct InlineVideoManager {
    next_generation: u64,
    paint_epoch: u64,
    active: Option<ActiveInlineVideo>,
    /// One-shot `(file_id, handoff)` stashed when expanding from inline playback into
    /// [`crate::image_viewer::ImageViewer`] so the viewer resumes at the exact timestamp and speed.
    pending_handoff: Option<(String, InlineVideoHandoff)>,
}

impl InlineVideoManager {
    fn next_gen(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    fn stop_matching(&mut self, file_id: &str) -> Option<InlineVideoHandoff> {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|active| active.file_id == file_id);
        if !matches {
            return None;
        }
        self.next_gen();
        let active = self.active.take()?;
        active_resume_handoff(&active)
    }

    fn stop_all(&mut self) -> Option<(String, InlineVideoHandoff)> {
        self.next_gen();
        let active = self.active.take()?;
        let handoff = active_resume_handoff(&active).unwrap_or(InlineVideoHandoff {
            position_secs: 0.0,
            rate: 1.0,
            muted: false,
        });
        Some((active.file_id, handoff))
    }

    fn stop_for_window(&mut self, win_id: WindowId) -> bool {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|active| active.owner_window == Some(win_id));
        if !matches {
            return false;
        }
        self.next_gen();
        self.active = None;
        true
    }

    fn clear_if_generation(&mut self, generation: u64) -> bool {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|active| active.generation == generation);
        if !matches {
            return false;
        }
        self.next_gen();
        self.active = None;
        true
    }

    fn stash_handoff(&mut self, file_id: String, handoff: InlineVideoHandoff) {
        if handoff.has_carryover() {
            self.pending_handoff = Some((file_id, handoff));
        } else {
            self.pending_handoff = None;
        }
    }

    fn take_handoff(&mut self, file_id: &str) -> Option<InlineVideoHandoff> {
        if self
            .pending_handoff
            .as_ref()
            .is_some_and(|(id, _)| id == file_id)
        {
            self.pending_handoff.take().map(|(_, handoff)| handoff)
        } else {
            None
        }
    }
}

impl Global for InlineVideoManager {}

fn active_resume_handoff(active: &ActiveInlineVideo) -> Option<InlineVideoHandoff> {
    let player = active.player.as_ref()?;
    let st = player.state();
    let pos = if !st.ended && st.position_secs.is_finite() && st.position_secs > 0.05 {
        st.position_secs
    } else {
        0.0
    };
    let rate = if st.rate.is_finite() && st.rate > 0.0 {
        st.rate
    } else {
        1.0
    };
    let handoff = InlineVideoHandoff {
        position_secs: pos,
        rate,
        muted: st.muted,
    };
    handoff.has_carryover().then_some(handoff)
}

#[cfg(target_os = "macos")]
pub(crate) fn copy_player_surface(player: &NativeVideoPlayer) -> Option<Arc<VideoSurface>> {
    player.copy_frame().map(Arc::new)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn copy_player_surface(_player: &NativeVideoPlayer) -> Option<Arc<VideoSurface>> {
    None
}

fn snapshot_from_active(active: &ActiveInlineVideo) -> Option<InlineVideoSnapshot> {
    if active.loading {
        return Some(InlineVideoSnapshot {
            loading: true,
            playing: false,
            muted: false,
            ended: false,
            failed: false,
            position_secs: 0.0,
            duration_secs: active.meta.duration_ms.map_or(0.0, |ms| ms as f64 / 1000.0),
            rate: 1.0,
            width: 0,
            height: 0,
            surface: active.last_frame.clone(),
        });
    }
    let st = active.player.as_ref()?.state();
    let surface = active.last_frame.clone();
    let rate = if st.rate.is_finite() && st.rate > 0.0 {
        st.rate
    } else {
        1.0
    };
    let dur = sanitize_secs(st.duration_secs);
    let duration_secs = if dur > 0.0 {
        dur
    } else {
        active.meta.duration_ms.map_or(0.0, |ms| ms as f64 / 1000.0)
    };
    Some(InlineVideoSnapshot {
        loading: false,
        playing: st.playing,
        muted: st.muted,
        ended: st.ended,
        failed: st.failed,
        position_secs: sanitize_secs(st.position_secs),
        duration_secs,
        rate,
        width: st.width,
        height: st.height,
        surface,
    })
}

/// Current inline video playback snapshot for `file_id`, if it is loading, playing, or paused.
pub fn inline_video_snapshot(file_id: &str, cx: &App) -> Option<InlineVideoSnapshot> {
    let active = cx.try_global::<InlineVideoManager>()?.active.as_ref()?;
    if active.file_id != file_id {
        return None;
    }
    snapshot_from_active(active)
}

/// The root view each window's media canvas paints in: redrawing only the window's registered
/// root reaches the mini-player and every uncached inline media card while leaving cached panes
/// untouched, across both the main window and any pop-out windows independently.
#[derive(Default)]
struct MediaRoot {
    views: HashMap<WindowId, EntityId>,
}

impl Global for MediaRoot {}

/// Redraw what shows inline media after a playback tick or control: the root recorded by
/// [`inline_video_begin_paint`] for `window`, leaving every cached pane alone. A window whose
/// root has not registered itself falls back to refreshing the whole window.
pub(crate) fn refresh_media_views(window: &mut Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    match cx
        .try_global::<MediaRoot>()
        .and_then(|roots| roots.views.get(&id).copied())
    {
        Some(root) => cx.notify(root),
        None => window.refresh(),
    }
}

/// Begin one window prepaint pass (called from a window's root canvas `prepaint`, which runs
/// before every child element's `prepaint`): records the root for [`refresh_media_views`] and
/// returns the epoch to pass into [`inline_video_finish_paint`] during `paint`.
pub fn inline_video_begin_paint(window: &Window, cx: &mut App) -> u64 {
    let win_id = window.window_handle().window_id();
    let view = window.current_view();
    let already_recorded = cx
        .try_global::<MediaRoot>()
        .is_some_and(|roots| roots.views.get(&win_id) == Some(&view));
    if !already_recorded {
        let live: Option<HashSet<WindowId>> = cx
            .try_global::<MediaRoot>()
            .filter(|roots| roots.views.len() >= 16)
            .map(|_| cx.windows().into_iter().map(|w| w.window_id()).collect());
        let roots = cx.default_global::<MediaRoot>();
        if let Some(live) = live {
            roots.views.retain(|id, _| live.contains(id));
        }
        roots.views.insert(win_id, view);
    }
    if cx.has_global::<InlineVideoManager>() {
        let mgr = cx.global_mut::<InlineVideoManager>();
        if mgr.active.as_ref().is_some_and(|active| {
            active.is_actively_rendering()
                && active.owner_window.is_none_or(|owner| owner == win_id)
        }) {
            mgr.paint_epoch = mgr.paint_epoch.wrapping_add(1);
            if mgr.paint_epoch == 0 {
                mgr.paint_epoch = 1;
            }
            return mgr.paint_epoch;
        }
    }
    0
}

/// An absolutely positioned overlay for the inline video card `file_id` that reports, from
/// each paint's `prepaint` pass, whether the card is on screen (below the title bar and inside
/// the viewport), so the mini-player dock follows the card it replaces.
pub fn inline_video_visibility_probe(file_id: String) -> Canvas<()> {
    canvas(
        move |bounds, window, cx| {
            let vp = window.viewport_size();
            let visible = bounds.size.width > px(0.)
                && bounds.size.height > px(0.)
                && bounds.bottom() > px(48.)
                && bounds.top() < vp.height - px(12.)
                && bounds.right() > px(0.)
                && bounds.left() < vp.width;
            report_inline_video_painted_in(
                &file_id,
                visible,
                Some(window.window_handle().window_id()),
                cx,
            );
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

fn report_inline_video_painted_in(
    file_id: &str,
    in_viewport: bool,
    win_id: Option<WindowId>,
    cx: &mut App,
) {
    if cx.has_global::<InlineVideoManager>() {
        let mgr = cx.global_mut::<InlineVideoManager>();
        let epoch = mgr.paint_epoch;
        if let Some(active) = mgr.active.as_mut().filter(|a| {
            a.file_id == file_id
                && match (a.owner_window, win_id) {
                    (Some(owner), Some(current)) => owner == current,
                    _ => true,
                }
        }) {
            active.last_painted_epoch = epoch;
            active.inline_in_viewport = in_viewport;
        }
    }
}

/// Record from an active inline `VideoFrame`'s `prepaint` pass that its card is mounted in the
/// current frame and whether its painted bounds intersect the visible viewport.
#[cfg(test)]
pub fn report_inline_video_painted(file_id: &str, in_viewport: bool, cx: &mut App) {
    report_inline_video_painted_in(file_id, in_viewport, None, cx);
}

/// Finish one window paint pass (called from the root `App` canvas `paint`, after all children's
/// `prepaint` callbacks have run). Compares whether the active inline video card was actually
/// mounted & in-viewport during `epoch` against `confirmed_inline_visible`, and on a transition
/// asks the root for one more frame (a `refresh` is ignored mid-frame), so the floating PiP dock
/// appears/disappears immediately, even while the clip is paused and no tick redraws.
pub fn inline_video_finish_paint(epoch: u64, window: &mut Window, cx: &mut App) {
    if epoch == 0 || !cx.has_global::<InlineVideoManager>() {
        return;
    }
    let win_id = window.window_handle().window_id();
    let changed = cx
        .global_mut::<InlineVideoManager>()
        .active
        .as_mut()
        .is_some_and(|active| {
            if active.owner_window.is_some_and(|owner| owner != win_id) {
                return false;
            }
            let actually_visible = active.last_painted_epoch == epoch && active.inline_in_viewport;
            let prev = active.confirmed_inline_visible;
            active.confirmed_inline_visible = actually_visible;
            prev != actually_visible
        });
    if changed {
        window.request_animation_frame();
    }
}

/// Evaluate whether the floating mini-player / picture-in-picture dock should be shown for the
/// active inline video right now.
///
/// Engages when the active inline video is playing (or loading) and its inline card was not
/// visible in the latest completed paint pass (scrolled out of view or navigated away from); stays
/// engaged while the user pauses inside the dock so they can resume, expand, jump to the message,
/// or close it; automatically hides when the inline card returns into view or when
/// [`crate::image_viewer::ImageViewer`] opens.
pub fn active_pip_video(
    image_viewer_open: bool,
    current_window: WindowId,
    cx: &mut App,
) -> Option<PipVideoSnapshot> {
    if !cx.has_global::<InlineVideoManager>() {
        return None;
    }
    let mgr = cx.global_mut::<InlineVideoManager>();
    let active = mgr.active.as_mut()?;
    if active
        .owner_window
        .is_some_and(|owner| owner != current_window)
    {
        return None;
    }
    if image_viewer_open {
        // Hide PiP while the full-screen viewer covers the window, without wiping `pip_engaged`
        // so a paused PiP dock is preserved if the user opens an unrelated image and closes it.
        return None;
    }
    if active.confirmed_inline_visible {
        active.pip_engaged = false;
        return None;
    }
    let snap = snapshot_from_active(active)?;
    if snap.failed {
        active.pip_engaged = false;
        return None;
    }
    if snap.playing || snap.loading {
        active.pip_engaged = true;
    }
    if active.pip_engaged {
        Some(PipVideoSnapshot {
            meta: Rc::clone(&active.meta),
            snapshot: snap,
        })
    } else {
        None
    }
}

/// Stop whichever inline video is currently active silently (used when inline audio starts or
/// resumes so audio and video never play simultaneously). Returns `true` if a video was stopped.
pub(super) fn stop_inline_video_for_audio(cx: &mut App) -> bool {
    if !cx.has_global::<InlineVideoManager>() {
        return false;
    }
    cx.global_mut::<InlineVideoManager>().stop_all().is_some()
}

/// Stop whichever inline video is currently active (used by the floating mini-player close button).
pub fn stop_active_inline_video(window: &mut Window, cx: &mut App) {
    if stop_inline_video_for_audio(cx) {
        window.refresh();
    }
}

/// Stop and clear any active inline video owned by `win_id` (e.g. when a pop-out window closes
/// while a video is loading or playing so `NativeVideoPlayer` is dropped and `loading: true`
/// can never remain stuck). Returns `true` if a video was stopped.
pub fn stop_inline_video_for_window(win_id: WindowId, cx: &mut App) -> bool {
    if !cx.has_global::<InlineVideoManager>() {
        return false;
    }
    cx.global_mut::<InlineVideoManager>()
        .stop_for_window(win_id)
}

/// Whether an inline clip (video or audio) is actively playing, loading/buffering, or settling
/// after a recent seek/control change. Paused and ended clips return `false` so transcript panes
/// immediately re-enable [`crate::app::cached_pane`].
pub(crate) fn inline_media_active(cx: &App) -> bool {
    cx.try_global::<InlineVideoManager>()
        .and_then(|mgr| mgr.active.as_ref())
        .is_some_and(ActiveInlineVideo::is_actively_rendering)
        || super::audio_player::audio_active(cx)
}

/// Whether `url` points to an HLS playlist (`.m3u8`) that `AVPlayer` must stream directly via
/// [`NativeVideoPlayer::open_url`] instead of caching locally.
pub fn is_hls_url(url: &str) -> bool {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    base.to_ascii_lowercase().ends_with(".m3u8")
}

/// Compute `(dock_width, stage_height)` for the floating Picture-in-Picture mini-player based on
/// the decoded video dimensions so portrait, square, and landscape videos all render cleanly
/// without squishing portrait clips or clipping the transport bar.
pub fn pip_stage_dimensions(width: u32, height: u32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (288., 162.);
    }
    let ratio = width as f32 / height as f32;
    if ratio < 0.85 {
        // Portrait clip (e.g. 9:16 phone recording): keep dock wide enough for controls while
        // giving vertical breathing room so the video isn't a tiny pillarboxed sliver.
        let dock_w: f32 = 228.;
        let stage_h = (dock_w / ratio).clamp(180., 280.);
        (dock_w, stage_h)
    } else if ratio < 1.15 {
        // Near-square clip.
        (248., 228.)
    } else {
        // Landscape clip (16:9 / 16:10 / ultrawide).
        let dock_w: f32 = 288.;
        let stage_h = (dock_w / ratio).clamp(124., 184.);
        (dock_w, stage_h)
    }
}

/// Format a playback rate (`1.0`, `1.5`, `2.0`) as a compact button label (`1x`, `1.5x`, `2x`).
pub fn format_playback_rate(rate: f32) -> &'static str {
    if !rate.is_finite() || rate < 1.25 {
        "1x"
    } else if rate < 1.75 {
        "1.5x"
    } else {
        "2x"
    }
}

/// Start native in-app video playback inline inside the chat card for `file_id`.
///
/// Stops any previously playing inline video so only one plays at a time. Never launches
/// QuickTime or any external player on macOS.
pub fn play_inline_video(
    file_id: String,
    url: String,
    ext: String,
    start_pos_secs: Option<f64>,
    window: &mut Window,
    cx: &mut App,
) {
    play_inline_video_with_meta(
        InlineVideoMeta {
            title: file_id.clone(),
            file_id,
            url,
            ext,
            ..Default::default()
        },
        start_pos_secs,
        window,
        cx,
    );
}

/// Start native inline video playback with rich source metadata so the floating mini-player dock
/// can display its title, jump back to its message, or expand into [`crate::image_viewer::ImageViewer`].
pub fn play_inline_video_with_meta(
    meta: InlineVideoMeta,
    start_pos_secs: Option<f64>,
    window: &mut Window,
    cx: &mut App,
) {
    let file_id = meta.file_id.clone();
    let url = meta.url.clone();
    let ext = meta.ext.clone();
    let hls = is_hls_url(&url);
    let fetcher = if hls {
        fetcher_for_url(&url, cx)
    } else {
        let Some(fetcher) = fetcher_for_url(&url, cx) else {
            crate::actions::notify(
                "Video playback",
                "Playback needs a signed-in workspace.",
                window,
                cx,
            );
            return;
        };
        Some(fetcher)
    };
    let stopped_audio = super::audio_player::stop_audio_for_video(cx);
    let owner_window = Some(window.window_handle().window_id());
    let mgr = cx.default_global::<InlineVideoManager>();
    let generation = mgr.next_gen();
    let epoch = mgr.paint_epoch;
    mgr.pending_handoff = None;
    mgr.active = Some(ActiveInlineVideo {
        generation,
        tick_gen: 0,
        owner_window,
        file_id: file_id.clone(),
        meta: Rc::new(meta),
        loading: true,
        player: None,
        last_frame: None,
        last_painted_epoch: epoch,
        inline_in_viewport: true,
        confirmed_inline_visible: true,
        pip_engaged: false,
        settle_until: None,
    });
    if stopped_audio {
        window.refresh();
    } else {
        refresh_media_views(window, cx);
    }

    let cache_id = file_id.clone();
    let fetch_url = url.clone();
    let fetch_ext = ext.clone();
    window
        .spawn(cx, async move |cx| {
            let bg = cx.background_executor().clone();
            let open_res = if hls {
                let cookie = fetcher
                    .as_ref()
                    .and_then(|f| f.file_cookie_header(&fetch_url));
                bg.spawn(async move { NativeVideoPlayer::open_url(&fetch_url, cookie.as_deref()) })
                    .await
                    .map_err(|e| e.to_string())
            } else {
                let fetcher = fetcher.expect("fetcher validated for non-HLS media");
                let path =
                    fetch_cached_media(fetcher, cache_id, fetch_url, fetch_ext, bg.clone()).await;
                match path {
                    Ok(path) => bg
                        .spawn(async move { NativeVideoPlayer::open(&path) })
                        .await
                        .map_err(|e| e.to_string()),
                    Err(err) => Err(err),
                }
            };
            let update_res = cx.update(|window, cx| {
                let mgr = cx.default_global::<InlineVideoManager>();
                let matches = mgr
                    .active
                    .as_ref()
                    .is_some_and(|a| a.generation == generation);
                if !matches {
                    // Another video started or playback was stopped while loading; drop cleanly.
                    drop(open_res);
                    return None;
                }
                match open_res {
                    Ok(player) => {
                        if let Some(pos) = start_pos_secs
                            && pos.is_finite()
                            && pos > 0.05
                        {
                            player.seek(pos);
                        }
                        player.play();
                        let initial_frame = copy_player_surface(&player);
                        let mut tick_gen = 0;
                        if let Some(active) = mgr.active.as_mut() {
                            active.loading = false;
                            active.last_frame = initial_frame;
                            active.player = Some(player);
                            active.tick_gen = active.tick_gen.wrapping_add(1);
                            tick_gen = active.tick_gen;
                        }
                        if !hls && !file_id.starts_with("bk-video-") {
                            transcribe_media(
                                FileId::from(file_id.clone()),
                                url,
                                ext,
                                true,
                                window,
                                cx,
                            );
                        }
                        refresh_media_views(window, cx);
                        Some(tick_gen)
                    }
                    Err(err) => {
                        mgr.active = None;
                        crate::actions::notify("Video playback failed", err, window, cx);
                        refresh_media_views(window, cx);
                        None
                    }
                }
            });
            let started = match update_res {
                Ok(started) => started,
                Err(_) => {
                    // Owning window closed while loading: `open_res` was moved into the closure
                    // above and already dropped; clear `InlineVideoManager.active` for this
                    // generation so `loading: true` can never stay stuck.
                    AsyncApp::update(cx, |cx| {
                        if cx.has_global::<InlineVideoManager>() {
                            cx.global_mut::<InlineVideoManager>()
                                .clear_if_generation(generation);
                        }
                    });
                    None
                }
            };

            if let Some(tick_gen) = started {
                run_inline_refresh_loop(generation, tick_gen, cx).await;
            }
        })
        .detach();
}

/// Toggle play/pause on the currently active inline video matching `file_id`.
pub fn toggle_inline_video_pause(file_id: &str, window: &mut Window, cx: &mut App) {
    let kick = {
        let mgr = cx.default_global::<InlineVideoManager>();
        let Some(active) = mgr.active.as_mut().filter(|a| a.file_id == file_id) else {
            return;
        };
        let Some(player) = active.player.as_ref() else {
            return;
        };
        player.toggle_play();
        if let Some(frame) = copy_player_surface(player) {
            active.last_frame = Some(frame);
        }
        let paused = !player.state().playing;
        if paused {
            active.settle_until = None;
        }
        active.tick_gen = active.tick_gen.wrapping_add(1);
        (active.generation, active.tick_gen, paused)
    };
    if kick.2 {
        window.refresh();
    } else {
        let stopped_audio = super::audio_player::stop_audio_for_video(cx);
        if stopped_audio {
            window.refresh();
        } else {
            refresh_media_views(window, cx);
        }
        spawn_inline_refresh_loop(kick.0, kick.1, window, cx);
    }
}

/// Toggle mute/unmute on the currently active inline video matching `file_id`.
pub fn toggle_inline_video_mute(file_id: &str, window: &mut Window, cx: &mut App) {
    let mgr = cx.default_global::<InlineVideoManager>();
    let Some(active) = mgr.active.as_mut().filter(|a| a.file_id == file_id) else {
        return;
    };
    let Some(player) = active.player.as_ref() else {
        return;
    };
    let next_muted = !player.state().muted;
    player.set_muted(next_muted);
    active.settle_until = Some(Instant::now() + CONTROL_SETTLE_WINDOW);
    refresh_media_views(window, cx);
}

/// Cycle playback speed (`1x -> 1.5x -> 2x -> 1x`) on the active inline video matching `file_id`.
pub fn cycle_inline_video_rate(file_id: &str, window: &mut Window, cx: &mut App) -> Option<f32> {
    let mgr = cx.default_global::<InlineVideoManager>();
    let active = mgr.active.as_mut().filter(|a| a.file_id == file_id)?;
    let player = active.player.as_ref()?;
    let rate = player.cycle_rate();
    active.settle_until = Some(Instant::now() + CONTROL_SETTLE_WINDOW);
    refresh_media_views(window, cx);
    Some(rate)
}

/// Seek the active inline video matching `file_id` to `secs`.
pub fn seek_inline_video(file_id: &str, secs: f64, window: &mut Window, cx: &mut App) {
    let kick = {
        let mgr = cx.default_global::<InlineVideoManager>();
        let Some(active) = mgr.active.as_mut().filter(|a| a.file_id == file_id) else {
            return;
        };
        let Some(player) = active.player.as_ref() else {
            return;
        };
        let duration = sanitize_secs(player.state().duration_secs);
        let target = if duration > 0.0 {
            sanitize_secs(secs).min(duration)
        } else {
            sanitize_secs(secs)
        };
        player.seek(target);
        if let Some(frame) = copy_player_surface(player) {
            active.last_frame = Some(frame);
        }
        active.settle_until = Some(Instant::now() + CONTROL_SETTLE_WINDOW);
        active.tick_gen = active.tick_gen.wrapping_add(1);
        (active.generation, active.tick_gen)
    };
    refresh_media_views(window, cx);
    spawn_inline_refresh_loop(kick.0, kick.1, window, cx);
}

/// Stop inline playback for `file_id`, returning its playback position in seconds (if mid-video).
pub fn stop_inline_video(file_id: &str, window: &mut Window, cx: &mut App) -> Option<f64> {
    let pos = cx
        .default_global::<InlineVideoManager>()
        .stop_matching(file_id)
        .filter(|h| h.position_secs > 0.05)
        .map(|h| h.position_secs);
    window.refresh();
    pos
}

/// Stop inline playback for `file_id` and stash its playback position and speed so opening
/// [`crate::image_viewer::ImageViewer`] immediately resumes cleanly.
pub fn stop_inline_video_for_expand(
    file_id: &str,
    window: &mut Window,
    cx: &mut App,
) -> Option<f64> {
    let mgr = cx.default_global::<InlineVideoManager>();
    let handoff = mgr.stop_matching(file_id);
    let pos = handoff
        .as_ref()
        .filter(|h| h.position_secs > 0.05)
        .map(|h| h.position_secs);
    if let Some(handoff) = handoff {
        mgr.stash_handoff(file_id.to_owned(), handoff);
    }
    window.refresh();
    pos
}

/// Called by [`crate::image_viewer::ImageViewer`] when starting playback of `file_id`: stops any
/// active inline video so audio never overlaps, and returns the carried-over timestamp & speed if
/// the same video was just playing inline (or expanded via [`stop_inline_video_for_expand`]).
pub(crate) fn take_inline_handoff_for_viewer(
    file_id: &str,
    window: &mut Window,
    cx: &mut App,
) -> Option<InlineVideoHandoff> {
    let stopped_audio = super::audio_player::stop_audio_for_video(cx);
    let mgr = cx.default_global::<InlineVideoManager>();
    let stashed = mgr.take_handoff(file_id);
    let stopped = mgr.stop_all();
    let had_active = stopped.is_some();
    let carry = stashed.or_else(|| {
        stopped
            .filter(|(id, h)| id == file_id && h.has_carryover())
            .map(|(_, h)| h)
    });
    if had_active || stopped_audio {
        window.refresh();
    }
    carry
}

type DispatchTranscribeFn = Rc<dyn Fn(FileId, PathBuf, TranscriptionProvider, &mut App)>;
type PreferredProviderFn = Rc<dyn Fn(&App) -> TranscriptionProvider>;
type HasTranscriptFn = Rc<dyn Fn(&FileId, &App) -> bool>;

/// Global hook bridging media playback / card UI to the active workspace's
/// `CollabCommand::TranscribeMediaFile` pipeline without duplicating concurrent jobs.
#[derive(Default)]
pub struct TranscriptionDispatcher {
    dispatch: Option<DispatchTranscribeFn>,
    preferred_provider: Option<PreferredProviderFn>,
    has_transcript: Option<HasTranscriptFn>,
    generation: u64,
    in_progress: HashSet<FileId>,
    manual_requests: HashSet<FileId>,
}

impl Global for TranscriptionDispatcher {}

/// Invalidate any in-flight media fetches for transcription when switching workspaces so a file
/// fetched from the outgoing workspace can never dispatch onto the incoming workspace's bridge.
pub fn reset_transcriptions_for_workspace_switch(cx: &mut App) {
    if cx.has_global::<TranscriptionDispatcher>() {
        let state = cx.global_mut::<TranscriptionDispatcher>();
        state.generation = state.generation.wrapping_add(1);
        state.in_progress.clear();
        state.manual_requests.clear();
    }
}

/// Install the active workspace transcription dispatch hooks (called once from `app/bootstrap.rs`).
pub fn install_transcription_dispatcher(
    dispatch: impl Fn(FileId, PathBuf, TranscriptionProvider, &mut App) + 'static,
    preferred_provider: impl Fn(&App) -> TranscriptionProvider + 'static,
    has_transcript: impl Fn(&FileId, &App) -> bool + 'static,
    cx: &mut App,
) {
    let state = cx.default_global::<TranscriptionDispatcher>();
    state.dispatch = Some(Rc::new(dispatch));
    state.preferred_provider = Some(Rc::new(preferred_provider));
    state.has_transcript = Some(Rc::new(has_transcript));
}

/// Whether `file_id` currently has an in-flight local transcription job.
pub fn is_transcribing(file_id: &FileId, cx: &App) -> bool {
    cx.try_global::<TranscriptionDispatcher>()
        .is_some_and(|d| d.in_progress.contains(file_id))
}

/// Clear `file_id` from the in-progress set when core emits `FileTranscriptReady` or
/// `FileTranscriptFailed`. Returns `true` if this transcription was explicitly triggered by the
/// user clicking "Transcribe" (vs. silent background auto-transcription on play).
pub fn finish_transcription(file_id: &FileId, cx: &mut App) -> bool {
    let state = cx.default_global::<TranscriptionDispatcher>();
    state.in_progress.remove(file_id);
    state.manual_requests.remove(file_id)
}

/// Download/cache `url` (instant cache hit if already played) and dispatch local STT transcription
/// for `file_id` via `CollabCommand::TranscribeMediaFile`.
///
/// - When `auto == true`: silent no-op if a transcript already exists, a job is already in flight,
///   or no local transcription model (`ParakeetV3` / `WhisperTurbo`) is downloaded yet.
/// - When `auto == false` (explicit button click): shows a toast guiding the user to download a
///   local model in Preferences → Audio & Video if none is ready.
pub fn transcribe_media(
    file_id: FileId,
    url: String,
    ext: String,
    auto: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if is_hls_url(&url) {
        if !auto {
            crate::actions::notify(
                "Transcription unavailable",
                "HLS streams cannot be transcribed locally.",
                window,
                cx,
            );
        }
        return;
    }

    let (already_in_progress, dispatch_fn, provider_fn, has_tr_fn) = {
        let Some(state) = cx.try_global::<TranscriptionDispatcher>() else {
            return;
        };
        (
            state.in_progress.contains(&file_id),
            state.dispatch.clone(),
            state.preferred_provider.clone(),
            state.has_transcript.clone(),
        )
    };
    if already_in_progress {
        return;
    }
    let Some(dispatch_fn) = dispatch_fn else {
        return;
    };
    if auto && has_tr_fn.as_ref().is_some_and(|f| f(&file_id, cx)) {
        return;
    }

    let user_provider = provider_fn
        .as_ref()
        .map_or(TranscriptionProvider::SlackBuiltIn, |f| f(cx));
    let Some(provider) = resolve_local_file_provider(user_provider) else {
        if !auto {
            crate::actions::notify(
                "Local transcription model needed",
                "Download Parakeet v3 or Whisper Turbo in Preferences \u{2192} Audio & Video to transcribe videos locally.",
                window,
                cx,
            );
        }
        return;
    };

    let Some(fetcher) = fetcher_for_url(&url, cx) else {
        if !auto {
            crate::actions::notify(
                "Transcription",
                "Transcription needs a signed-in workspace.",
                window,
                cx,
            );
        }
        return;
    };

    let gen_id = {
        let state = cx.default_global::<TranscriptionDispatcher>();
        state.in_progress.insert(file_id.clone());
        if !auto {
            state.manual_requests.insert(file_id.clone());
        }
        state.generation
    };
    window.refresh();

    let win = window.window_handle();
    let cache_id = file_id.to_string();
    cx.spawn(async move |cx| {
        let bg = cx.background_executor().clone();
        let fetched = fetch_cached_media(fetcher, cache_id, url, ext, bg).await;
        cx.update(|cx| {
            // Drop stale fetches if the user switched workspaces while downloading.
            let same_workspace = cx
                .try_global::<TranscriptionDispatcher>()
                .is_some_and(|s| s.generation == gen_id);
            if !same_workspace {
                return;
            }
            match fetched {
                Ok(local_path) => {
                    dispatch_fn(file_id, local_path, provider, cx);
                }
                Err(err) => {
                    let was_manual = finish_transcription(&file_id, cx);
                    let _ = win.update(cx, |_, window, cx| {
                        if was_manual {
                            crate::actions::notify("Transcription failed", err, window, cx);
                        }
                        window.refresh();
                    });
                }
            }
        });
    })
    .detach();
}

fn spawn_inline_refresh_loop(generation: u64, tick_gen: u64, window: &mut Window, cx: &mut App) {
    window
        .spawn(cx, async move |cx| {
            run_inline_refresh_loop(generation, tick_gen, cx).await;
        })
        .detach();
}

async fn run_inline_refresh_loop(
    generation: u64,
    tick_gen: u64,
    cx: &mut gpui_kit::gpui::AsyncWindowContext,
) {
    let mut idle_ticks = 0u32;
    loop {
        cx.background_executor().timer(VIDEO_FRAME_INTERVAL).await;
        let keep_going = match cx.update(|window, cx| {
            let mgr = cx.default_global::<InlineVideoManager>();
            let Some(active) = mgr.active.as_mut() else {
                return false;
            };
            if active.generation != generation || active.tick_gen != tick_gen {
                return false;
            }
            let Some(player) = active.player.as_ref() else {
                return false;
            };
            if let Some(frame) = copy_player_surface(player) {
                active.last_frame = Some(frame);
            }
            let st = player.state();
            refresh_media_views(window, cx);
            if st.failed {
                return false;
            }
            if st.playing && !st.ended {
                idle_ticks = 0;
                true
            } else {
                // Keep refreshing briefly after pause/seek/end so the final frame paints,
                // then stop ticking to stay at 0% idle CPU.
                idle_ticks += 1;
                idle_ticks < SETTLE_TICKS
            }
        }) {
            Ok(keep_going) => keep_going,
            Err(_) => {
                // Owning window closed while playback was active: drop the active player and
                // decoded surface for this generation so `NativeVideoPlayer` cannot leak.
                AsyncApp::update(cx, |cx| {
                    if cx.has_global::<InlineVideoManager>() {
                        cx.global_mut::<InlineVideoManager>()
                            .clear_if_generation(generation);
                    }
                });
                false
            }
        };
        if !keep_going {
            break;
        }
    }
}

/// Render a zero-copy native video surface (`CVPixelBuffer` via `window.paint_surface` on macOS),
/// falling back to `poster` before the first decoded frame arrives.
pub fn render_video_surface(
    surface: Option<Arc<VideoSurface>>,
    poster: Option<ImageSource>,
    radius: Pixels,
) -> AnyElement {
    let container = div()
        .relative()
        .size_full()
        .rounded(radius)
        .overflow_hidden()
        .bg(rgb(0x0B0D10));

    #[cfg(target_os = "macos")]
    if let Some(surface) = surface {
        let fw = surface.width().max(1);
        let fh = surface.height().max(1);
        let video_canvas = canvas(
            move |bounds, _, _| {
                ObjectFit::Contain.get_bounds(
                    bounds,
                    gpui_kit::gpui::size(
                        gpui_kit::gpui::DevicePixels(fw as i32),
                        gpui_kit::gpui::DevicePixels(fh as i32),
                    ),
                )
            },
            move |_, image_bounds, window, _| {
                crate::huddle_video::paint_mac_video_surface(&surface, image_bounds, window);
            },
        )
        .size_full();
        return container.child(video_canvas).into_any_element();
    }

    #[cfg(not(target_os = "macos"))]
    let _ = surface;

    container
        .when_some(poster, |el, poster| {
            el.child(
                super::Picture::new(poster)
                    .fit(ObjectFit::Contain)
                    .radius(radius),
            )
        })
        .into_any_element()
}

type SeekCallback = Rc<dyn Fn(f64, &mut Window, &mut App)>;

/// Active scrubber drag state persisted across re-renders so the 50ms drag-seek throttle survives
/// asynchronous `AVPlayer::seek` redraws and stray left-button drags never accidentally seek.
/// Only one pointer drag can occur at a time, so a single `Option` slot guarantees O(1) memory.
#[derive(Clone, Debug)]
struct ActiveScrubDrag {
    id: SharedString,
    last_dispatched_secs: Option<f64>,
}

#[derive(Default)]
struct ScrubDragState {
    active: Option<ActiveScrubDrag>,
}

impl Global for ScrubDragState {}

/// Interactive click-and-drag video progress / seek scrubber bar.
pub fn video_scrub_bar(
    id: SharedString,
    progress: f32,
    duration_secs: f64,
    track_bg: Hsla,
    fill_bg: Hsla,
    on_seek: impl Fn(f64, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let progress = progress.clamp(0.0, 1.0);
    let bounds_cell: Rc<Cell<Bounds<Pixels>>> = Rc::new(Cell::new(Bounds::default()));
    let bounds_measure = Rc::clone(&bounds_cell);
    let bounds_down = Rc::clone(&bounds_cell);
    let bounds_move = bounds_cell;
    let id_down = id.clone();
    let id_move = id.clone();
    let id_up = id.clone();
    let id_up_out = id.clone();
    let on_seek: SeekCallback = Rc::new(on_seek);
    let on_seek_move = Rc::clone(&on_seek);

    let seek_at = |x_pos: Pixels, bounds: Bounds<Pixels>, duration: f64| -> Option<f64> {
        let w: f32 = bounds.size.width.into();
        if w <= 1.0 || duration <= 0.0 || !duration.is_finite() {
            return None;
        }
        let x: f32 = (x_pos - bounds.origin.x).into();
        Some(scrub_fraction_to_secs(x / w, duration))
    };

    div()
        .id(id)
        .relative()
        .flex_1()
        .min_w(px(40.))
        .h(px(18.))
        .flex()
        .items_center()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let secs = seek_at(ev.position.x, bounds_down.get(), duration_secs);
            cx.default_global::<ScrubDragState>().active = Some(ActiveScrubDrag {
                id: id_down.clone(),
                last_dispatched_secs: secs,
            });
            if let Some(secs) = secs {
                on_seek(secs, window, cx);
            }
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
            let next_secs = {
                let Some(last_dispatched_secs) = cx
                    .try_global::<ScrubDragState>()
                    .and_then(|state| state.active.as_ref())
                    .filter(|drag| drag.id == id_move)
                    .map(|drag| drag.last_dispatched_secs)
                else {
                    return;
                };
                if ev.pressed_button != Some(MouseButton::Left) {
                    cx.global_mut::<ScrubDragState>().active = None;
                    return;
                }
                let Some(secs) = seek_at(ev.position.x, bounds_move.get(), duration_secs) else {
                    return;
                };
                if !should_dispatch_scrub_seek(last_dispatched_secs, secs) {
                    return;
                }
                if let Some(drag) = cx.global_mut::<ScrubDragState>().active.as_mut()
                    && drag.id == id_move
                {
                    drag.last_dispatched_secs = Some(secs);
                }
                secs
            };
            on_seek_move(next_secs, window, cx);
        })
        .on_mouse_up(MouseButton::Left, move |_: &MouseUpEvent, _, cx| {
            cx.stop_propagation();
            if cx.has_global::<ScrubDragState>() {
                let state = cx.global_mut::<ScrubDragState>();
                if state.active.as_ref().is_some_and(|drag| drag.id == id_up) {
                    state.active = None;
                }
            }
        })
        .on_mouse_up_out(MouseButton::Left, move |_: &MouseUpEvent, _, cx| {
            if cx.has_global::<ScrubDragState>() {
                let state = cx.global_mut::<ScrubDragState>();
                if state
                    .active
                    .as_ref()
                    .is_some_and(|drag| drag.id == id_up_out)
                {
                    state.active = None;
                }
            }
        })
        .child(
            div()
                .w_full()
                .h(px(4.))
                .rounded_full()
                .bg(track_bg)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(progress))
                        .rounded_full()
                        .bg(fill_bg),
                ),
        )
        .child(
            canvas(
                move |bounds, _, _| {
                    bounds_measure.set(bounds);
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .into_any_element()
}

/// Whether a drag scrub to `target_secs` moved far enough (>= 50ms) from `last_seek_secs` to
/// warrant an `AVPlayer::seek` call instead of coalescing sub-frame jitter.
fn should_dispatch_scrub_seek(last_seek_secs: Option<f64>, target_secs: f64) -> bool {
    last_seek_secs.is_none_or(|prev| (target_secs - prev).abs() >= SCRUB_DRAG_MIN_DELTA_SECS)
}

/// Sanitize a floating-point timestamp/duration into a non-negative finite number of seconds.
pub fn sanitize_secs(secs: f64) -> f64 {
    if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    }
}

/// Map a normalized `[0.0, 1.0]` scrub bar fraction to seconds within `duration_secs`.
pub fn scrub_fraction_to_secs(fraction: f32, duration_secs: f64) -> f64 {
    let dur = sanitize_secs(duration_secs);
    let frac = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0) as f64
    } else {
        0.0
    };
    dur * frac
}

/// Compute normalized `[0.0, 1.0]` playback progress for a scrub bar.
pub fn progress_fraction(position_secs: f64, duration_secs: f64) -> f32 {
    let dur = sanitize_secs(duration_secs);
    if dur <= 0.0 {
        return 0.0;
    }
    let pos = sanitize_secs(position_secs);
    (pos / dur).clamp(0.0, 1.0) as f32
}

/// Format seconds as `m:ss` (or `h:mm:ss` when >= 1 hour).
pub fn format_video_time(secs: f64) -> String {
    let total = sanitize_secs(secs).floor() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
pub(crate) fn seed_inline_video_in_window_for_test(
    meta: InlineVideoMeta,
    loading: bool,
    in_viewport: bool,
    owner_window: Option<WindowId>,
    cx: &mut App,
) {
    let mgr = cx.default_global::<InlineVideoManager>();
    let generation = mgr.next_gen();
    let epoch = mgr.paint_epoch;
    mgr.active = Some(ActiveInlineVideo {
        generation,
        tick_gen: 0,
        owner_window,
        file_id: meta.file_id.clone(),
        meta: Rc::new(meta),
        loading,
        player: None,
        last_frame: None,
        last_painted_epoch: if in_viewport {
            epoch
        } else {
            epoch.wrapping_sub(1)
        },
        inline_in_viewport: in_viewport,
        confirmed_inline_visible: in_viewport,
        pip_engaged: false,
        settle_until: None,
    });
}

#[cfg(test)]
pub(crate) fn seed_inline_video_for_test(
    meta: InlineVideoMeta,
    loading: bool,
    in_viewport: bool,
    cx: &mut App,
) {
    seed_inline_video_in_window_for_test(meta, loading, in_viewport, None, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_meta(file_id: &str) -> InlineVideoMeta {
        InlineVideoMeta {
            file_id: file_id.to_owned(),
            title: format!("{file_id}.mp4"),
            url: format!("https://files.slack.com/{file_id}.mp4"),
            ext: "mp4".into(),
            ..Default::default()
        }
    }

    #[test]
    fn video_time_and_scrub_math_helpers() {
        assert_eq!(format_video_time(0.0), "0:00");
        assert_eq!(format_video_time(-3.5), "0:00");
        assert_eq!(format_video_time(f64::NAN), "0:00");
        assert_eq!(format_video_time(5.9), "0:05");
        assert_eq!(format_video_time(65.2), "1:05");
        assert_eq!(format_video_time(3661.0), "1:01:01");

        assert_eq!(scrub_fraction_to_secs(-0.5, 120.0), 0.0);
        assert_eq!(scrub_fraction_to_secs(0.25, 120.0), 30.0);
        assert_eq!(scrub_fraction_to_secs(1.5, 120.0), 120.0);
        assert_eq!(scrub_fraction_to_secs(f32::NAN, 120.0), 0.0);
        assert_eq!(scrub_fraction_to_secs(0.5, f64::INFINITY), 0.0);

        assert_eq!(progress_fraction(0.0, 0.0), 0.0);
        assert!((progress_fraction(15.0, 60.0) - 0.25).abs() < 1e-6);
        assert_eq!(progress_fraction(90.0, 60.0), 1.0);
    }

    #[test]
    fn inline_video_manager_single_active_and_handoff() {
        let mut mgr = InlineVideoManager::default();
        let g1 = mgr.next_gen();
        mgr.active = Some(ActiveInlineVideo {
            generation: g1,
            tick_gen: 0,
            file_id: "F_VID_1".into(),
            meta: Rc::new(test_meta("F_VID_1")),
            loading: true,
            player: None,
            last_frame: None,
            last_painted_epoch: 0,
            inline_in_viewport: true,
            confirmed_inline_visible: true,
            pip_engaged: false,
            owner_window: None,
            settle_until: None,
        });
        assert_eq!(mgr.active.as_ref().unwrap().file_id, "F_VID_1");

        // Starting a second video replaces the first and advances generation.
        let g2 = mgr.next_gen();
        assert!(g2 > g1);
        mgr.active = Some(ActiveInlineVideo {
            generation: g2,
            tick_gen: 0,
            file_id: "F_VID_2".into(),
            meta: Rc::new(test_meta("F_VID_2")),
            loading: false,
            player: None,
            last_frame: None,
            last_painted_epoch: 0,
            inline_in_viewport: true,
            confirmed_inline_visible: true,
            pip_engaged: false,
            owner_window: None,
            settle_until: None,
        });
        assert_eq!(mgr.stop_matching("F_VID_1"), None);
        assert_eq!(mgr.active.as_ref().unwrap().file_id, "F_VID_2");

        // Stopping the matching video clears active state.
        assert_eq!(mgr.stop_matching("F_VID_2"), None);
        assert!(mgr.active.is_none());

        // One-shot handoff only matches its file_id and clears on take.
        mgr.stash_handoff(
            "F_VID_2".into(),
            InlineVideoHandoff {
                position_secs: 12.5,
                rate: 1.5,
                muted: false,
            },
        );
        assert_eq!(mgr.take_handoff("F_OTHER"), None);
        assert_eq!(
            mgr.take_handoff("F_VID_2"),
            Some(InlineVideoHandoff {
                position_secs: 12.5,
                rate: 1.5,
                muted: false,
            })
        );
        assert_eq!(mgr.take_handoff("F_VID_2"), None);

        // Near-zero timestamps at default 1.0x speed and unmuted are ignored for handoff.
        mgr.stash_handoff(
            "F_VID_2".into(),
            InlineVideoHandoff {
                position_secs: 0.01,
                rate: 1.0,
                muted: false,
            },
        );
        assert_eq!(mgr.take_handoff("F_VID_2"), None);

        // Muted inline playback MUST still be preserved in handoff even at position 0.0 and 1.0x.
        mgr.stash_handoff(
            "F_VID_MUTED".into(),
            InlineVideoHandoff {
                position_secs: 0.0,
                rate: 1.0,
                muted: true,
            },
        );
        assert_eq!(
            mgr.take_handoff("F_VID_MUTED"),
            Some(InlineVideoHandoff {
                position_secs: 0.0,
                rate: 1.0,
                muted: true,
            })
        );
        assert_eq!(mgr.take_handoff("F_VID_MUTED"), None);

        // Rate formatting & HLS URL detection helpers.
        assert_eq!(format_playback_rate(1.0), "1x");
        assert_eq!(format_playback_rate(1.5), "1.5x");
        assert_eq!(format_playback_rate(2.0), "2x");
        assert_eq!(format_playback_rate(f32::NAN), "1x");
        assert!(is_hls_url(
            "https://files.slack.com/hls/clip/master.m3u8?t=1"
        ));
        assert!(is_hls_url("https://cdn.example.com/VIDEO.M3U8"));
        assert!(!is_hls_url("https://files.slack.com/pri/clip.mp4"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn inline_video_manager_stop_returns_real_player_position() {
        use slackless_core::huddle::clips::mux_h264_mp4;
        use slackless_core::huddle::video::H264VideoEncoder;

        let w = 160usize;
        let h = 96usize;
        let mut enc = H264VideoEncoder::new_screen().expect("openh264 screen encoder");
        let mut frames = Vec::new();
        for f in 0..24u8 {
            let mut rgb = vec![0u8; w * h * 3];
            for px_chunk in rgb.as_chunks_mut::<3>().0 {
                px_chunk[0] = f.saturating_mul(10);
                px_chunk[1] = 80;
                px_chunk[2] = 160;
            }
            frames.push(enc.encode_rgb(&rgb, w, h).expect("encode frame"));
        }
        let mp4 = mux_h264_mp4(w as u32, h as u32, 12, &frames).expect("mux mp4");
        let path = std::env::temp_dir().join(format!(
            "slackless-inline-video-test-{}.mp4",
            std::process::id()
        ));
        std::fs::write(&path, &mp4).expect("write temp mp4");

        let player = NativeVideoPlayer::open(&path).expect("open synthetic mp4");
        let deadline = Instant::now() + Duration::from_secs(3);
        while player.state().duration_secs <= 0.0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        player.seek(0.75);
        let seek_deadline = Instant::now() + Duration::from_secs(2);
        while player.state().position_secs < 0.25 && Instant::now() < seek_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut mgr = InlineVideoManager::default();
        let g = mgr.next_gen();
        mgr.active = Some(ActiveInlineVideo {
            generation: g,
            tick_gen: 0,
            file_id: "F_SYNTH".into(),
            meta: Rc::new(test_meta("F_SYNTH")),
            loading: false,
            player: Some(player),
            last_frame: None,
            last_painted_epoch: 0,
            inline_in_viewport: true,
            confirmed_inline_visible: true,
            pip_engaged: false,
            owner_window: None,
            settle_until: None,
        });

        let stopped_pos = mgr.stop_matching("F_SYNTH");
        assert!(mgr.active.is_none());
        assert!(
            stopped_pos
                .as_ref()
                .is_some_and(|h| h.position_secs >= 0.25),
            "expected stopped position >= 0.25s, got {stopped_pos:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn pip_dock_stays_hidden_across_multiple_draws_while_visible_and_engages_when_scrolled_away(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, IntoElement, Render};

        struct PipLifecycleHost {
            mount_card: bool,
            card_in_viewport: bool,
        }
        impl Render for PipLifecycleHost {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mount = self.mount_card;
                let in_vp = self.card_in_viewport;
                let pip = active_pip_video(false, window.window_handle().window_id(), cx);
                div()
                    .size_full()
                    .child(
                        canvas(
                            |_, window, cx| inline_video_begin_paint(window, cx),
                            |_, epoch, window, cx| inline_video_finish_paint(epoch, window, cx),
                        )
                        .absolute()
                        .size_0(),
                    )
                    .when(mount, |root| {
                        root.child(
                            div().size(px(200.)).child(
                                canvas(
                                    move |_, _, cx| {
                                        report_inline_video_painted("F_PIP", in_vp, cx);
                                    },
                                    |_, (), _, _| {},
                                )
                                .size_full(),
                            ),
                        )
                    })
                    .when(pip.is_some(), |root| root.child(div().id("pip-present")))
            }
        }

        let (host, cx) = cx.add_window_view(|_, cx| {
            seed_inline_video_for_test(test_meta("F_PIP"), true, true, cx);
            PipLifecycleHost {
                mount_card: true,
                card_in_viewport: true,
            }
        });

        // Across 3 consecutive real window draws with the inline card mounted & in-viewport,
        // PiP must NEVER pop up.
        for _ in 0..3 {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
                assert!(
                    active_pip_video(false, window.window_handle().window_id(), cx).is_none(),
                    "PiP dock must stay hidden while inline video card is visible"
                );
            });
        }

        // Scrolling the card outside viewport engages PiP immediately after paint.
        host.update(cx, |h, cx| {
            h.card_in_viewport = false;
            cx.notify();
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            let win_id = window.window_handle().window_id();
            let pip = active_pip_video(false, win_id, cx)
                .expect("PiP must engage when inline card scrolls out of viewport");
            assert_eq!(pip.meta.file_id, "F_PIP");
            // Opening ImageViewer suppresses PiP.
            assert!(active_pip_video(true, win_id, cx).is_none());
        });

        // Unmounting the card completely (virtualized scroll / channel switch) keeps PiP engaged.
        host.update(cx, |h, cx| {
            h.mount_card = false;
            cx.notify();
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                active_pip_video(false, window.window_handle().window_id(), cx).is_some(),
                "PiP must remain engaged when inline card is unmounted"
            );
        });

        // Returning to the message with the card visible dismisses PiP cleanly.
        host.update(cx, |h, cx| {
            h.mount_card = true;
            h.card_in_viewport = true;
            cx.notify();
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                active_pip_video(false, window.window_handle().window_id(), cx).is_none(),
                "PiP must dismiss when inline card returns into view"
            );
        });
    }

    #[test]
    fn pip_stage_dimensions_adapt_to_portrait_square_and_landscape() {
        // Landscape 16:9
        let (lw, lh) = pip_stage_dimensions(1920, 1080);
        assert_eq!(lw, 288.0);
        assert!((150.0..=170.0).contains(&lh));

        // Portrait 9:16: narrower dock width, taller stage bounded within safe max height
        let (pw, ph) = pip_stage_dimensions(720, 1280);
        assert!(pw < lw, "portrait PiP should use narrower width");
        assert!(ph > lh, "portrait PiP should be taller than landscape");
        assert!(ph <= 300.0);

        // Square 1:1
        assert_eq!(pip_stage_dimensions(600, 600), (248.0, 228.0));

        // Unknown dimensions default to 16:9 landscape
        assert_eq!(pip_stage_dimensions(0, 0), (288.0, 162.0));
    }

    #[gpui::test]
    fn stopping_inline_video_releases_player_and_decoded_surface_slot(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, cx) = cx.add_window_view(|_, cx| {
            seed_inline_video_for_test(test_meta("F_STOP"), false, true, cx);
            gpui::Empty
        });
        cx.update(|window, cx| {
            assert!(cx.global::<InlineVideoManager>().active.is_some());
            // `stop_active_inline_video` takes the whole `ActiveInlineVideo`, dropping the
            // `NativeVideoPlayer` and its `last_frame` IOSurface `Arc` in one step.
            stop_active_inline_video(window, cx);
            let mgr = cx.global::<InlineVideoManager>();
            assert!(
                mgr.active.is_none(),
                "stopped video must not retain decoded surfaces"
            );
            assert!(inline_video_snapshot("F_STOP", cx).is_none());
            assert!(active_pip_video(false, window.window_handle().window_id(), cx).is_none());
            // Stopping again is a harmless no-op.
            stop_active_inline_video(window, cx);
            assert_eq!(stop_inline_video("F_STOP", window, cx), None);
        });
    }

    #[gpui::test]
    fn paused_pip_dock_survives_temporary_image_viewer_open(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, cx| {
            seed_inline_video_for_test(test_meta("F_PAUSED_PIP"), true, false, cx);
            gpui::Empty
        });
        cx.update(|window, cx| {
            let win_id = window.window_handle().window_id();
            // Engage PiP when off-screen.
            assert!(active_pip_video(false, win_id, cx).is_some());
            assert!(
                cx.global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .unwrap()
                    .pip_engaged
            );
            // Temporarily opening ImageViewer suppresses PiP without clearing `pip_engaged`.
            assert!(active_pip_video(true, win_id, cx).is_none());
            assert!(
                cx.global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .unwrap()
                    .pip_engaged,
                "opening ImageViewer must not wipe pip_engaged on an active/paused PiP dock"
            );
            // Closing ImageViewer brings the PiP dock right back.
            assert!(
                active_pip_video(false, win_id, cx).is_some(),
                "PiP must reappear after closing an unrelated ImageViewer"
            );
        });
    }

    #[gpui::test]
    fn media_ticks_redraw_the_root_and_leave_cached_panes_alone(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, Context, Entity, IntoElement, Render, StyleRefinement};
        use std::cell::Cell;

        struct Pane(Rc<Cell<u32>>);
        impl Render for Pane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div().size_full()
            }
        }
        struct Root(Entity<Pane>);
        impl Render for Root {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        canvas(
                            |_, window, cx| inline_video_begin_paint(window, cx),
                            |_, epoch, window, cx| inline_video_finish_paint(epoch, window, cx),
                        )
                        .absolute()
                        .size_0(),
                    )
                    .child(
                        self.0
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    )
            }
        }

        let pane_renders = Rc::new(Cell::new(0));
        let renders = pane_renders.clone();
        let (root, cx) = cx.add_window_view(move |_, cx| {
            seed_inline_video_for_test(test_meta("F_TICK"), false, true, cx);
            Root(cx.new(|_| Pane(renders)))
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            })
        };
        draw(cx);
        assert_eq!(pane_renders.get(), 1);
        let root_notified = Rc::new(Cell::new(0));
        let notified = root_notified.clone();
        let _watch =
            cx.update(|_, cx| cx.observe(&root, move |_, _| notified.set(notified.get() + 1)));

        // What every playback tick and control calls: the root redraws (the mini-player and the
        // panes that can show the card), and a cached pane keeps its subtree.
        cx.update(refresh_media_views);
        draw(cx);
        assert_eq!(
            pane_renders.get(),
            1,
            "a media tick must not rebuild cached panes"
        );
        assert_eq!(root_notified.get(), 1, "a media tick redraws the root");
    }

    #[gpui::test]
    fn paused_inline_video_does_not_keep_media_active_and_scrub_coalesces_tiny_deltas(
        cx: &mut gpui::TestAppContext,
    ) {
        assert!(should_dispatch_scrub_seek(None, 1.0));
        assert!(!should_dispatch_scrub_seek(Some(1.0), 1.02));
        assert!(should_dispatch_scrub_seek(Some(1.0), 1.06));

        let (_, cx) = cx.add_window_view(|_, cx| {
            // Loaded & paused (loading = false, no playing NativeVideoPlayer).
            seed_inline_video_for_test(test_meta("F_PAUSED"), false, true, cx);
            gpui::Empty
        });
        cx.update(|_, cx| {
            assert!(
                !inline_media_active(cx),
                "paused video must not disable cached_pane"
            );
            // Loading video keeps media active.
            seed_inline_video_for_test(test_meta("F_LOAD"), true, true, cx);
            assert!(inline_media_active(cx));
        });
    }

    #[gpui::test]
    fn paused_inline_video_skips_paint_epoch_so_visibility_is_never_falsely_cleared(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, IntoElement, Render};

        struct UnrelatedRedrawHost {
            last_epoch: Rc<Cell<u64>>,
        }
        impl Render for UnrelatedRedrawHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let last_epoch = self.last_epoch.clone();
                div().size_full().child(
                    canvas(
                        move |_, window, cx| {
                            let epoch = inline_video_begin_paint(window, cx);
                            last_epoch.set(epoch);
                            epoch
                        },
                        |_, epoch, window, cx| inline_video_finish_paint(epoch, window, cx),
                    )
                    .absolute()
                    .size_0(),
                )
            }
        }

        let last_epoch = Rc::new(Cell::new(u64::MAX));
        let host_epoch = last_epoch.clone();
        let (host, cx) = cx.add_window_view(move |_, cx| {
            seed_inline_video_for_test(test_meta("F_PAUSED_VIS"), false, true, cx);
            UnrelatedRedrawHost {
                last_epoch: host_epoch,
            }
        });

        cx.update(|window, cx| {
            for _ in 0..3 {
                host.update(cx, |_, cx| cx.notify());
                let _ = window.draw(cx);
                assert_eq!(
                    last_epoch.get(),
                    0,
                    "paused non-PiP video must not advance paint_epoch"
                );
                let active = cx
                    .global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .expect("paused video remains active");
                assert!(
                    active.confirmed_inline_visible,
                    "unrelated redraws while paused in cached_pane must not clear confirmed_inline_visible"
                );
            }

            // Engaging PiP (even while paused) keeps active rendering enabled so paint epochs
            // advance and scrolling back into view can dismiss the PiP dock.
            cx.global_mut::<InlineVideoManager>()
                .active
                .as_mut()
                .expect("paused video remains active")
                .pip_engaged = true;
            assert!(inline_media_active(cx));
            host.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            assert_ne!(last_epoch.get(), 0);
        });
    }

    #[gpui::test]
    fn video_scrub_bar_ignores_stray_drag_and_coalesces_rapid_drag_across_rerenders(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;

        use gpui::{Context, IntoElement, Modifiers, Render, point};

        struct ScrubHost {
            seeks: Rc<RefCell<Vec<f64>>>,
        }
        impl Render for ScrubHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let seeks = Rc::clone(&self.seeks);
                div()
                    .id("scrub-test-wrap")
                    .debug_selector(|| "scrub-test-wrap".to_owned())
                    .w(px(200.))
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .child(video_scrub_bar(
                        SharedString::from("test-scrub-bar"),
                        // Intentionally keep stale progress = 0.0 across redraws to simulate
                        // async AVPlayer::seek while dragging.
                        0.0,
                        5.0,
                        gpui::hsla(0., 0., 0.3, 1.),
                        gpui::hsla(0., 0., 1., 1.),
                        move |secs, _, _| {
                            seeks.borrow_mut().push(secs);
                        },
                    ))
            }
        }

        let seeks = Rc::new(RefCell::new(Vec::<f64>::new()));
        let host_seeks = Rc::clone(&seeks);
        let (host, vcx) = cx.add_window_view(move |_, _| ScrubHost { seeks: host_seeks });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let bounds = vcx.debug_bounds("scrub-test-wrap").expect("scrub bounds");
        let pt_at = |dx: f32| point(bounds.origin.x + px(dx), bounds.center().y);

        // 1. Stray left-button drag across the scrub bar without mouse-down on it must NOT seek.
        vcx.simulate_mouse_move(pt_at(100.), Some(MouseButton::Left), Modifiers::default());
        vcx.simulate_mouse_move(pt_at(140.), Some(MouseButton::Left), Modifiers::default());
        assert!(
            seeks.borrow().is_empty(),
            "stray drag across scrub bar must be ignored"
        );

        // 2. Mouse-down initiates drag and dispatches initial seek (40/200 * 5.0s = 1.0s).
        vcx.simulate_mouse_down(pt_at(40.), MouseButton::Left, Modifiers::default());
        assert_eq!(seeks.borrow().len(), 1);
        assert!((seeks.borrow()[0] - 1.0).abs() < 0.02);

        // Re-render with stale progress=0.0, then drag by 1px (0.025s < 0.05s): must coalesce!
        vcx.update(|window, cx| {
            host.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
        });
        vcx.simulate_mouse_move(pt_at(41.), Some(MouseButton::Left), Modifiers::default());
        assert_eq!(
            seeks.borrow().len(),
            1,
            "sub-50ms drag delta must coalesce even after re-render with stale progress"
        );

        // Drag by 3px total from last dispatch (0.075s >= 0.05s): must dispatch!
        vcx.update(|window, cx| {
            host.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
        });
        vcx.simulate_mouse_move(pt_at(43.), Some(MouseButton::Left), Modifiers::default());
        assert_eq!(seeks.borrow().len(), 2);
        assert!((seeks.borrow()[1] - 1.075).abs() < 0.02);

        // 3. Mouse-up ends drag; subsequent held-button move must be ignored.
        vcx.simulate_mouse_up(pt_at(43.), MouseButton::Left, Modifiers::default());
        vcx.simulate_mouse_move(pt_at(160.), Some(MouseButton::Left), Modifiers::default());
        assert_eq!(
            seeks.borrow().len(),
            2,
            "drag must stop dispatching seeks after mouse-up"
        );
    }

    #[gpui::test]
    fn media_root_tracks_multiple_windows_independently(cx: &mut gpui::TestAppContext) {
        use gpui::{AppContext as _, Context, Entity, IntoElement, Render, StyleRefinement};

        struct CachedPane(Rc<Cell<u32>>);
        impl Render for CachedPane {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div().size_full()
            }
        }
        struct WindowRoot(Entity<CachedPane>);
        impl Render for WindowRoot {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        canvas(
                            |_, window, cx| inline_video_begin_paint(window, cx),
                            |_, epoch, window, cx| inline_video_finish_paint(epoch, window, cx),
                        )
                        .absolute()
                        .size_0(),
                    )
                    .child(
                        self.0
                            .clone()
                            .cached(StyleRefinement::default().size_full()),
                    )
            }
        }

        let pane1_renders = Rc::new(Cell::new(0u32));
        let p1 = Rc::clone(&pane1_renders);
        let win1 = cx.add_window(move |_, cx| WindowRoot(cx.new(|_| CachedPane(p1))));

        let pane2_renders = Rc::new(Cell::new(0u32));
        let p2 = Rc::clone(&pane2_renders);
        let win2 = cx.add_window(move |_, cx| WindowRoot(cx.new(|_| CachedPane(p2))));

        {
            let mut vcx1 = gpui::VisualTestContext::from_window(win1.into(), cx);
            vcx1.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }
        {
            let mut vcx2 = gpui::VisualTestContext::from_window(win2.into(), cx);
            vcx2.update(|window, cx| {
                let _ = window.draw(cx);
            });
        }
        assert_eq!(pane1_renders.get(), 1);
        assert_eq!(pane2_renders.get(), 1);

        let root1_notified = Rc::new(Cell::new(0u32));
        let root2_notified = Rc::new(Cell::new(0u32));
        let r1 = Rc::clone(&root1_notified);
        let r2 = Rc::clone(&root2_notified);
        let (_w1, _w2) = cx.update(|cx| {
            let root1 = win1
                .update(cx, |_, _, cx| cx.entity())
                .expect("root1 entity");
            let root2 = win2
                .update(cx, |_, _, cx| cx.entity())
                .expect("root2 entity");
            assert_eq!(cx.global::<MediaRoot>().views.len(), 2);
            let w1 = cx.observe(&root1, move |_, _| r1.set(r1.get() + 1));
            let w2 = cx.observe(&root2, move |_, _| r2.set(r2.get() + 1));
            (w1, w2)
        });

        {
            let mut vcx1 = gpui::VisualTestContext::from_window(win1.into(), cx);
            vcx1.update(|window, cx| {
                refresh_media_views(window, cx);
                let _ = window.draw(cx);
            });
        }
        {
            let mut vcx2 = gpui::VisualTestContext::from_window(win2.into(), cx);
            vcx2.update(|window, cx| {
                refresh_media_views(window, cx);
                let _ = window.draw(cx);
            });
        }

        assert_eq!(
            root1_notified.get(),
            1,
            "window 1 root must remain registered"
        );
        assert_eq!(
            root2_notified.get(),
            1,
            "window 2 root must remain registered"
        );
        assert_eq!(
            pane1_renders.get(),
            1,
            "window 1 cached pane must stay untouched"
        );
        assert_eq!(
            pane2_renders.get(),
            1,
            "window 2 cached pane must stay untouched"
        );
    }

    #[gpui::test]
    fn secondary_window_paint_does_not_corrupt_primary_window_inline_visibility(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, IntoElement, Render};

        struct PaintProbeRoot {
            last_epoch: Rc<Cell<u64>>,
        }
        impl Render for PaintProbeRoot {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let last_epoch = Rc::clone(&self.last_epoch);
                div().size_full().child(
                    canvas(
                        move |_, window, cx| {
                            let epoch = inline_video_begin_paint(window, cx);
                            last_epoch.set(epoch);
                            epoch
                        },
                        |_, epoch, window, cx| inline_video_finish_paint(epoch, window, cx),
                    )
                    .absolute()
                    .size_0(),
                )
            }
        }

        let win1_epoch = Rc::new(Cell::new(u64::MAX));
        let w1_ep = Rc::clone(&win1_epoch);
        let win1 = cx.add_window(move |_, _| PaintProbeRoot { last_epoch: w1_ep });

        let win2_epoch = Rc::new(Cell::new(u64::MAX));
        let w2_ep = Rc::clone(&win2_epoch);
        let win2 = cx.add_window(move |_, _| PaintProbeRoot { last_epoch: w2_ep });

        // Seed an actively rendering inline video owned by window 1, currently confirmed visible.
        let win1_id = win1.window_id();
        cx.update(|cx| {
            seed_inline_video_for_test(test_meta("F_WIN1_ONLY"), true, true, cx);
            cx.global_mut::<InlineVideoManager>()
                .active
                .as_mut()
                .expect("seeded active video")
                .owner_window = Some(win1_id);
        });

        // Redrawing window 2 (which has no inline video card) must NOT bump paint_epoch or flip
        // confirmed_inline_visible to false for window 1's video.
        {
            let mut vcx2 = gpui::VisualTestContext::from_window(win2.into(), cx);
            vcx2.update(|window, cx| {
                let _ = window.draw(cx);
                assert_eq!(
                    win2_epoch.get(),
                    0,
                    "non-owner window must not advance paint_epoch"
                );
                // Even a direct finish_paint call from window 2 with a non-zero epoch must be ignored.
                inline_video_finish_paint(99, window, cx);
                let active = cx
                    .global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .expect("active video");
                assert!(
                    active.confirmed_inline_visible,
                    "secondary window redraw must not corrupt primary window confirmed_inline_visible"
                );
                assert!(
                    active_pip_video(false, window.window_handle().window_id(), cx).is_none(),
                    "secondary window must not show primary window's PiP"
                );
                assert!(
                    active_pip_video(false, win1_id, cx).is_none(),
                    "secondary window redraw must not falsely engage primary window PiP"
                );
            });
        }

        // Redrawing window 1 (the actual owner) without the card DOES advance paint_epoch and
        // transitions confirmed_inline_visible to false.
        {
            let mut vcx1 = gpui::VisualTestContext::from_window(win1.into(), cx);
            vcx1.update(|window, cx| {
                let _ = window.draw(cx);
                assert_ne!(
                    win1_epoch.get(),
                    0,
                    "owner window must advance paint_epoch while actively rendering"
                );
                let active = cx
                    .global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .expect("active video");
                assert!(
                    !active.confirmed_inline_visible,
                    "owner window redraw without card must mark confirmed_inline_visible false"
                );
            });
        }
    }

    #[gpui::test]
    fn stop_inline_video_for_window_stops_only_matching_window(cx: &mut gpui::TestAppContext) {
        let win1 = cx.add_window(|_, _| gpui::Empty);
        let win2 = cx.add_window(|_, _| gpui::Empty);
        let win1_id = win1.window_id();
        let win2_id = win2.window_id();

        cx.update(|cx| {
            seed_inline_video_in_window_for_test(
                test_meta("F_POPOUT_VID"),
                true,
                true,
                Some(win2_id),
                cx,
            );
            assert!(inline_media_active(cx));

            // Stopping for a different window leaves the pop-out's active video untouched.
            assert!(!stop_inline_video_for_window(win1_id, cx));
            assert!(inline_video_snapshot("F_POPOUT_VID", cx).is_some());
            assert!(inline_media_active(cx));

            // Stopping for the owning window clears it cleanly.
            assert!(stop_inline_video_for_window(win2_id, cx));
            assert!(inline_video_snapshot("F_POPOUT_VID", cx).is_none());
            assert!(!inline_media_active(cx));

            // Stopping again is an idempotent no-op.
            assert!(!stop_inline_video_for_window(win2_id, cx));
        });
    }

    #[gpui::test]
    fn closing_owner_window_clears_ticking_inline_video_without_touching_newer_generation(
        cx: &mut gpui::TestAppContext,
    ) {
        let main_win = cx.add_window(|_, _| gpui::Empty);
        let popout_win = cx.add_window(|_, _| gpui::Empty);
        let main_id = main_win.window_id();
        let popout_id = popout_win.window_id();

        // 1. Closing the pop-out window while a refresh loop is active clears the stuck active
        //    entry via the AsyncApp fallback even without an explicit close hook.
        {
            let mut vcx = gpui::VisualTestContext::from_window(popout_win.into(), cx);
            vcx.update(|window, cx| {
                seed_inline_video_in_window_for_test(
                    test_meta("F_CLOSED_WIN"),
                    true,
                    true,
                    Some(popout_id),
                    cx,
                );
                let generation = cx
                    .global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .expect("seeded active")
                    .generation;
                spawn_inline_refresh_loop(generation, 0, window, cx);
                window.remove_window();
            });
            vcx.run_until_parked();
            vcx.executor()
                .advance_clock(VIDEO_FRAME_INTERVAL + Duration::from_millis(5));
            vcx.run_until_parked();
        }
        cx.update(|cx| {
            assert!(
                cx.global::<InlineVideoManager>().active.is_none(),
                "closed window tick fallback must clear stuck loading/playing inline video"
            );
            assert!(!inline_media_active(cx));
        });

        // 2. If the main window starts a newer video before the closed pop-out's tick fires,
        //    the stale generation fallback must leave the main window's video intact.
        let popout_win2 = cx.add_window(|_, _| gpui::Empty);
        let popout_id2 = popout_win2.window_id();
        {
            let mut vcx = gpui::VisualTestContext::from_window(popout_win2.into(), cx);
            vcx.update(|window, cx| {
                seed_inline_video_in_window_for_test(
                    test_meta("F_OLD_POPOUT"),
                    true,
                    true,
                    Some(popout_id2),
                    cx,
                );
                let old_gen = cx
                    .global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .expect("seeded old active")
                    .generation;
                spawn_inline_refresh_loop(old_gen, 0, window, cx);
                window.remove_window();
                seed_inline_video_in_window_for_test(
                    test_meta("F_NEW_MAIN"),
                    true,
                    true,
                    Some(main_id),
                    cx,
                );
            });
            vcx.run_until_parked();
            vcx.executor()
                .advance_clock(VIDEO_FRAME_INTERVAL + Duration::from_millis(5));
            vcx.run_until_parked();
        }
        cx.update(|cx| {
            assert!(
                inline_video_snapshot("F_NEW_MAIN", cx).is_some(),
                "stale closed-window tick must not clear a newer video owned by the main window"
            );
            stop_inline_video_for_window(main_id, cx);
        });
    }

    #[gpui::test]
    fn pip_dock_is_scoped_to_owner_window(cx: &mut gpui::TestAppContext) {
        let main_win = cx.add_window(|_, _| gpui::Empty);
        let popout_win = cx.add_window(|_, _| gpui::Empty);
        let main_id = main_win.window_id();
        let popout_id = popout_win.window_id();

        cx.update(|cx| {
            seed_inline_video_in_window_for_test(
                test_meta("F_POPOUT_PIP"),
                true,
                false,
                Some(popout_id),
                cx,
            );

            // Main window must NOT show a PiP dock for a video owned by a pop-out window.
            assert!(
                active_pip_video(false, main_id, cx).is_none(),
                "pop-out inline video must never trigger PiP in the main window"
            );
            assert!(
                !cx.global::<InlineVideoManager>()
                    .active
                    .as_ref()
                    .expect("active video")
                    .pip_engaged,
                "querying from a non-owner window must not engage pip_engaged"
            );

            // Querying from the owning pop-out window engages and returns PiP.
            let pip = active_pip_video(false, popout_id, cx)
                .expect("owner window must receive PiP snapshot when off-screen");
            assert_eq!(pip.meta.file_id, "F_POPOUT_PIP");

            // Even once pip_engaged is true, main window still sees None.
            assert!(
                active_pip_video(false, main_id, cx).is_none(),
                "main window must still see None after owner window engaged PiP"
            );
        });
    }

    #[gpui::test]
    fn take_inline_handoff_for_viewer_preserves_muted_at_zero_position(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, vcx) = cx.add_window_view(|_, _| gpui::Empty);
        vcx.update(|window, cx| {
            cx.default_global::<InlineVideoManager>().stash_handoff(
                "F_MUTED_EXPAND".into(),
                InlineVideoHandoff {
                    position_secs: 0.0,
                    rate: 1.0,
                    muted: true,
                },
            );
            let handoff = take_inline_handoff_for_viewer("F_MUTED_EXPAND", window, cx);
            assert_eq!(
                handoff,
                Some(InlineVideoHandoff {
                    position_secs: 0.0,
                    rate: 1.0,
                    muted: true,
                })
            );
            assert_eq!(
                take_inline_handoff_for_viewer("F_MUTED_EXPAND", window, cx),
                None,
                "handoff must be consumed one-shot"
            );
        });
    }
}
