//! Huddle pop-out stage, video tiles, drawing, captions, drawers, and popovers.
//!
//! Styled to match official Slack's Huddle window across Light, Dark, and tinted workspace themes:
//! theme-matched top title bar & bottom control bar (left: diagnostics + invite; center: mic,
//! camera, share, hand, reactions, background/theme, thread, more; right: red Leave button),
//! luminous rounded-square participant cards on the stage, and a crisp theme-matched side drawer.

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::{Sizable as _, h_flex, h_resizable, resizable_panel};
use gpui_kit::gpui::{
    Background, ClickEvent, FontWeight, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathBuilder, StatefulInteractiveElement as _, canvas,
};
use slackless_core::{CollabCommand, HuddleCommand, HuddleControlCommand, WorkspaceCommand};

use crate::actions::{self, ActionHandler};
use crate::huddle_state::{ActiveEffect, CaptionLine};
use crate::messages::{message_row_in_thread, same_group};

use super::*;

mod controls;
mod draw;
mod drawer;
mod header;
mod popovers;
mod stage;

use draw::*;
/// Fixed chrome heights of the huddle pop-out window, used to size the participant tiles.
const HUDDLE_HEADER_H: f32 = 38.0;
const HUDDLE_CONTROLS_H: f32 = 56.0;
/// The stage's own padding, per side (`px_5` horizontal, `py_4` vertical).
const HUDDLE_STAGE_PAD_X: f32 = 20.0;
const HUDDLE_STAGE_PAD_Y: f32 = 16.0;
/// Top margin of the tiles area under the floating status and music chips.
const HUDDLE_CHIP_BAND: f32 = 36.0;
/// Always kept free below the tiles so floating reactions never resize them.
const HUDDLE_REACTIONS_BAND: f32 = 48.0;
/// One audio-only or error banner: 36 px top margin, its height, and the stage gap.
const HUDDLE_BANNER_H: f32 = 88.0;
const HUDDLE_DRAWER_DEFAULT_W: f32 = 340.0;

#[derive(Clone, Copy)]
struct HuddlePalette {
    /// Top titlebar and bottom control bar chrome.
    chrome_bg: Hsla,
    chrome_fg: Hsla,
    chrome_muted: Hsla,
    chrome_border: Hsla,
    /// Neutral control button fill & hover on the chrome bar.
    ctrl_bg: Hsla,
    ctrl_hover: Hsla,
    /// Emphasized active control button (e.g., unmuted mic / open thread toggle, like Slack).
    ctrl_active_bg: Hsla,
    ctrl_active_fg: Hsla,
    /// Stage backdrop gradient and participant card surface.
    stage_bg: Background,
    stage_solid: Hsla,
    tile_bg: Hsla,
    tile_border: Hsla,
    tile_pill_bg: Hsla,
    tile_pill_fg: Hsla,
    /// Floating scrim overlays on top of video / stage.
    scrim_bg: Hsla,
    scrim_fg: Hsla,
    scrim_muted: Hsla,
    /// Right-hand companion drawer (Thread / Notes / Diagnostics).
    drawer_bg: Hsla,
    drawer_fg: Hsla,
    drawer_muted: Hsla,
    drawer_border: Hsla,
    drawer_surface: Hsla,
    drawer_hover: Hsla,
    /// Popovers anchored above the bottom bar.
    popover_bg: Hsla,
    popover_fg: Hsla,
    popover_muted: Hsla,
    popover_border: Hsla,
    popover_hover: Hsla,
    /// Semantic accents.
    primary: Hsla,
    primary_hover: Hsla,
    primary_fg: Hsla,
    danger: Hsla,
    danger_hover: Hsla,
    danger_fg: Hsla,
    success: Hsla,
    warning: Hsla,
    warning_fg: Hsla,
    link: Hsla,
}

impl HuddlePalette {
    fn for_theme(has_image: bool, cx: &App) -> Self {
        let theme = cx.theme();
        let chrome_dark = crate::theme::sidebar_is_dark(cx);
        let stage = crate::theme::huddle_stage_tokens(has_image, theme);

        let (
            chrome_bg,
            chrome_fg,
            chrome_muted,
            chrome_border,
            ctrl_bg,
            ctrl_hover,
            ctrl_active_bg,
            ctrl_active_fg,
        ) = if chrome_dark {
            let fg = theme.sidebar_foreground;
            (
                theme.title_bar,
                fg,
                fg.opacity(0.68),
                theme.sidebar_border,
                fg.opacity(0.12),
                fg.opacity(0.22),
                fg.opacity(0.92),
                theme.title_bar,
            )
        } else {
            // Light default Slack huddle chrome: cool pale sky tint matching `theme.title_bar`
            // blended gently toward soft mist, crisp dark icons, dark charcoal active pills!
            let bar = theme.title_bar.blend(theme.background.opacity(0.55));
            (
                bar,
                theme.foreground,
                theme.muted_foreground,
                theme.border,
                theme.foreground.opacity(0.08),
                theme.foreground.opacity(0.15),
                stage.light_ctrl_active_bg,
                stage.light_ctrl_active_fg,
            )
        };

        Self {
            chrome_bg,
            chrome_fg,
            chrome_muted,
            chrome_border,
            ctrl_bg,
            ctrl_hover,
            ctrl_active_bg,
            ctrl_active_fg,
            stage_bg: stage.stage_bg,
            stage_solid: stage.stage_solid,
            tile_bg: stage.tile_bg,
            tile_border: stage.tile_border,
            tile_pill_bg: stage.tile_pill_bg,
            tile_pill_fg: stage.tile_pill_fg,
            scrim_bg: stage.scrim_bg,
            scrim_fg: stage.scrim_fg,
            scrim_muted: stage.scrim_muted,
            drawer_bg: theme.background,
            drawer_fg: theme.foreground,
            drawer_muted: theme.muted_foreground,
            drawer_border: theme.border,
            drawer_surface: theme.muted,
            drawer_hover: theme.accent,
            popover_bg: theme.popover,
            popover_fg: theme.popover_foreground,
            popover_muted: theme.muted_foreground,
            popover_border: theme.border,
            popover_hover: theme.accent,
            primary: theme.primary,
            primary_hover: theme.primary_hover,
            primary_fg: theme.primary_foreground,
            danger: theme.danger,
            danger_hover: theme.danger_hover,
            danger_fg: theme.danger_foreground,
            success: theme.success,
            warning: theme.warning,
            warning_fg: theme.warning_foreground,
            link: theme.link,
        }
    }
}

fn parse_ts_secs(ts: &str) -> Option<f64> {
    ts.trim().parse::<f64>().ok()
}

fn send_huddle_draw(msg: slackless_core::huddle::HuddleDrawMessage) -> Command {
    HuddleControlCommand::SendDraw(msg).into()
}

impl PopoutWindow {
    pub(super) fn huddle_state_entity(&self) -> Option<Entity<crate::huddle_state::HuddleState>> {
        match &self.kind {
            PopoutKind::Huddle { source, .. } => source.upgrade(),
            _ => None,
        }
    }

    /// The huddle's channel and thread root (explicit, else the cached store lookup, see
    /// [`Self::resolve_huddle_thread_root`]); `None` once the huddle has ended.
    pub(super) fn huddle_thread_target(&self, cx: &App) -> Option<(ChannelId, Option<Ts>)> {
        let session = self.huddle_state_entity()?.read(cx).session();
        Some((
            session.channel.clone(),
            self.resolve_huddle_thread_root(session),
        ))
    }

    fn close_huddle_popovers(&mut self) {
        self.huddle_popover = None;
    }

    /// Ask Slack for its huddle backgrounds unless the theme picker already has them (an empty
    /// catalogue, after a failed load, asks again).
    fn request_huddle_backgrounds(&self, cx: &App) {
        let known = cx
            .try_global::<crate::huddle_state::HuddleBackgrounds>()
            .is_some_and(|catalogue| !catalogue.0.is_empty());
        if !known {
            (self.send)(WorkspaceCommand::LoadHuddleBackgrounds.into());
        }
    }

    fn toggle_huddle_popover(&mut self, popover: HuddlePopover) -> bool {
        if self.huddle_popover == Some(popover) {
            self.huddle_popover = None;
            false
        } else {
            self.huddle_popover = Some(popover);
            true
        }
    }

    fn close_share_modal(&mut self, cx: &mut Context<Self>) {
        if self.huddle_popover == Some(HuddlePopover::Share) {
            self.huddle_popover = None;
        }
        for (_, img) in self.huddle_screen_thumbs.drain() {
            cx.drop_image(img, None);
        }
    }

    fn open_audio_video_preferences(&mut self, cx: &mut Context<Self>) {
        self.close_huddle_popovers();
        if let Some(state) = self.huddle_state_entity() {
            state.update(cx, |s, cx| s.open_audio_settings(cx));
        }
        cx.notify();
    }

    fn refresh_share_thumbnails(&self, monitors_only: bool, cx: &mut Context<Self>) {
        use slackless_core::huddle::capture_screen_thumbnails;
        cx.spawn(async move |win, cx| {
            let frames = cx
                .background_executor()
                .spawn(async move { capture_screen_thumbnails(monitors_only, 360, 224) })
                .await;
            let _ = win.update(cx, |win: &mut PopoutWindow, cx| {
                if win.huddle_popover != Some(HuddlePopover::Share) {
                    return;
                }
                for (id, frame) in frames {
                    if let Some(img) = crate::huddle_state::frame_to_render_image(&frame)
                        && let Some(old) = win.huddle_screen_thumbs.insert(id, img)
                    {
                        cx.drop_image(old, None);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_selected_screen_share(&mut self, source_id: String, cx: &mut Context<Self>) {
        let share_audio = self.huddle_share_audio;
        (self.send)(
            HuddleControlCommand::SetScreenShare {
                source_id: Some(source_id.clone()),
                share_audio,
            }
            .into(),
        );
        if self.fixtures.sample
            && let Some(state) = self.huddle_state_entity()
        {
            state.update(cx, |s, cx| s.set_sharing_local(Some(source_id), cx));
        }
        self.close_share_modal(cx);
        cx.notify();
    }

    pub(super) fn handle_huddle_key_down(
        &mut self,
        event: &gpui_kit::gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(viewer) = self.image_viewer.clone() {
            match viewer.update(cx, |v, cx| v.handle_keystroke(&event.keystroke, window, cx)) {
                crate::image_viewer::ViewerKeyOutcome::Close => {
                    self.close_image_viewer(window, cx);
                    cx.stop_propagation();
                }
                crate::image_viewer::ViewerKeyOutcome::Handled => {
                    cx.stop_propagation();
                }
                crate::image_viewer::ViewerKeyOutcome::Ignored => {}
            }
            return;
        }
        if event.keystroke.key != "escape" {
            return;
        }
        // Strict top-down overlay dismissal: one Escape dismisses only the top-most layer.
        if self.picker.take().is_some() {
            if let Some(emoji_picker) = &self.emoji_picker {
                emoji_picker.update(cx, |picker, cx| picker.release_gifs(window, cx));
            }
            self.focus.focus(window, cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.editing.take().is_some() {
            self.focus.focus(window, cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if let Some(st) = self
            .huddle_state_entity()
            .filter(|st| st.read(cx).draw_mode())
        {
            self.finish_local_draw_stroke("", cx);
            st.update(cx, |s, cx| s.set_draw_mode(false, cx));
            self.huddle_draw_mode = false;
            self.huddle_drawing_active = false;
            self.huddle_draw_points.clear();
            self.huddle_draw_local_segments.clear();
            self.huddle_draw_local_item.clear();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.huddle_topic_editing.take().is_some() {
            self.focus.focus(window, cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.huddle_popover.is_some() {
            self.close_share_modal(cx);
            self.close_huddle_popovers();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.huddle_drawer.take().is_some() {
            self.focus.focus(window, cx);
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn render_huddle_window(
        &self,
        on_jump: JumpHandler,
        on_open_canvas: CanvasOpenHandler,
        viewport: (f32, f32),
        cx: &Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        use gpui_kit::component::Icon;
        use slackless_core::huddle::{HuddlePhase, VideoTileKey};

        // The huddle has ended once its `HuddleState` is gone: say so over the theme backdrop.
        let Some(state) = self.huddle_state_entity() else {
            let pal = HuddlePalette::for_theme(false, cx);
            return v_flex()
                .id("popout-huddle-ended")
                .track_focus(&self.focus)
                .size_full()
                .bg(pal.drawer_bg)
                .text_color(pal.drawer_fg)
                .child(
                    TitleBar::new()
                        .h(px(HUDDLE_HEADER_H))
                        .bg(pal.chrome_bg)
                        .border_b_1()
                        .border_color(pal.chrome_border)
                        .child(
                            h_flex()
                                .flex_1()
                                .h_full()
                                .items_center()
                                .justify_center()
                                .gap_1p5()
                                .child(
                                    Icon::new(IconName::Headphones)
                                        .size(px(13.))
                                        .text_color(pal.chrome_muted),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(pal.chrome_fg)
                                        .child(self.title.clone()),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Headphones)
                                .size(px(32.))
                                .text_color(pal.drawer_muted),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(pal.drawer_muted)
                                .child("This huddle has ended."),
                        ),
                );
        };
        let state = state.read(cx);
        let session = state.session();
        // The chosen Slack background, drawn behind the participants as Slack does once its
        // catalogue names the image; until then the stage keeps the theme's own colours.
        let background_url = session.background_id.as_deref().and_then(|id| {
            let catalogue = cx.try_global::<crate::huddle_state::HuddleBackgrounds>()?;
            let background = catalogue.0.iter().find(|b| b.id == id)?;
            Some(SharedString::from(background.url.clone()))
        });
        let pal = HuddlePalette::for_theme(background_url.is_some(), cx);

        let mut people = state.participants().to_vec();
        if !people.contains(&self.fixtures.self_user) {
            people.push(self.fixtures.self_user.clone());
        }
        // Keep participant tiles in a deterministic order (remote peers sorted by name/id, self
        // last) so tiles never jump positions in the grid or filmstrip during a call.
        let self_uid = &self.fixtures.self_user;
        people.sort_by(|a, b| {
            let a_self = a == self_uid;
            let b_self = b == self_uid;
            a_self
                .cmp(&b_self)
                .then_with(|| {
                    self.fixtures
                        .user_name(a)
                        .to_ascii_lowercase()
                        .cmp(&self.fixtures.user_name(b).to_ascii_lowercase())
                })
                .then_with(|| a.as_str().cmp(b.as_str()))
        });
        let (status_color, status_text) = match session.phase {
            HuddlePhase::Joining | HuddlePhase::Connecting => {
                (pal.warning, "Connecting…".to_owned())
            }
            HuddlePhase::Connected => (
                pal.success,
                crate::huddle_state::format_elapsed(state.elapsed_secs()),
            ),
            HuddlePhase::Reconnecting => (pal.warning, "Reconnecting…".to_owned()),
            HuddlePhase::Leaving => (pal.chrome_muted, "Leaving…".to_owned()),
            HuddlePhase::Failed => (pal.danger, "Failed".to_owned()),
            HuddlePhase::Idle => (pal.chrome_muted, "Ended".to_owned()),
        };

        let header = self.render_huddle_titlebar(session, people.len(), &pal, cx);

        let has_screen_share =
            self.huddle_video
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .is_some_and(|vs| {
                    vs.read(cx).frames().keys().any(|k| {
                        matches!(k, VideoTileKey::RemoteScreen(_) | VideoTileKey::LocalScreen)
                    })
                });

        let mut stage = v_flex()
            .id("popout-huddle-stage-container")
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .map(|stage| match background_url {
                Some(url) => stage.child(
                    div().absolute().top_0().left_0().size_full().child(
                        crate::media::Picture::new(gpui_kit::gpui::ImageSource::from(url))
                            .fit(gpui_kit::gpui::ObjectFit::Cover),
                    ),
                ),
                None => stage.bg(pal.stage_bg),
            })
            .px(px(HUDDLE_STAGE_PAD_X))
            .py(px(HUDDLE_STAGE_PAD_Y))
            .gap_3()
            .when(self.huddle_popover == Some(HuddlePopover::Music), |el| {
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_huddle_popovers();
                        cx.notify();
                    }),
                )
            });

        if session.audio_only {
            let send_resume = self.send.clone();
            stage = stage.child(
                h_flex()
                    .mt(px(36.))
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded_xl()
                    .bg(pal.popover_bg)
                    .border_1()
                    .border_color(pal.warning.opacity(0.65))
                    .shadow_sm()
                    .text_xs()
                    .text_color(pal.popover_fg)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Headphones)
                                    .size(px(13.))
                                    .text_color(pal.warning),
                            )
                            .child("Audio-only mode — video paused to save bandwidth"),
                    )
                    .child(
                        div()
                            .id("popout-huddle-resume-video")
                            .cursor_pointer()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(pal.drawer_surface)
                            .hover(move |el| el.bg(pal.drawer_hover))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Resume video")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                (send_resume)(HuddleControlCommand::SetAudioOnly(false).into());
                                if this.fixtures.sample
                                    && let Some(state) = this.huddle_state_entity()
                                {
                                    state.update(cx, |s, cx| s.set_audio_only_local(false, cx));
                                }
                            })),
                    ),
            );
        }

        if let Some(err) = session.error.clone() {
            stage = stage.child(
                h_flex()
                    .mt(px(36.))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .rounded_xl()
                    .bg(pal.popover_bg)
                    .border_1()
                    .border_color(pal.danger.opacity(0.65))
                    .shadow_sm()
                    .text_xs()
                    .text_color(pal.popover_fg)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(14.))
                            .text_color(pal.danger),
                    )
                    .child(err),
            );
        }

        if has_screen_share {
            if let Some(screen_stage) = self.render_huddle_stage(state, &pal, cx) {
                stage = stage.child(screen_stage);
            }
            stage = stage.child(self.render_huddle_filmstrip(state, &people, &pal, cx));
        } else {
            // The area left for tiles: the window minus the title bar, the controls bar, the
            // stage padding, the band under the floating chips (a banner takes that space
            // instead), always-reserved room for reactions, and the open drawer's real width.
            let banners = u8::from(session.audio_only) + u8::from(session.error.is_some());
            let top_band = if banners > 0 { 0.0 } else { HUDDLE_CHIP_BAND };
            let drawer_w = if self.huddle_drawer.is_some() {
                let measured: f32 = self
                    .huddle_drawer_resizable
                    .read(cx)
                    .sizes()
                    .last()
                    .map(|w| (*w).into())
                    .unwrap_or(HUDDLE_DRAWER_DEFAULT_W);
                if measured > 0.0 {
                    measured
                } else {
                    HUDDLE_DRAWER_DEFAULT_W
                }
            } else {
                0.0
            };
            let avail_w =
                ((viewport.0 - 2.0 * HUDDLE_STAGE_PAD_X - drawer_w).floor() - 1.0).max(120.0);
            let avail_h = (viewport.1
                - HUDDLE_HEADER_H
                - HUDDLE_CONTROLS_H
                - 2.0 * HUDDLE_STAGE_PAD_Y
                - HUDDLE_REACTIONS_BAND
                - top_band
                - banners as f32 * HUDDLE_BANNER_H)
                .max(120.0);
            stage = stage.child(
                v_flex()
                    .id("popout-huddle-tiles")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .mt(px(top_band))
                    .pb(px(HUDDLE_REACTIONS_BAND))
                    .overflow_y_scroll()
                    .items_center()
                    .child(
                        self.render_huddle_tiles(state, &people, &pal, (avail_w, avail_h), cx)
                            .my_auto(),
                    ),
            );
        }

        // Top-left compact floating status + topic pill (matches official Slack's top-left chip).
        // Painted after the stage content so it stays readable above the tiles.
        stage = stage.child(
            h_flex()
                .absolute()
                .left(px(14.))
                .top(px(12.))
                .px_2p5()
                .py_1()
                .gap_2()
                .items_center()
                .rounded_lg()
                .bg(pal.tile_pill_bg)
                .border_1()
                .border_color(pal.drawer_border)
                .shadow_sm()
                .child(div().size(px(7.)).rounded_full().bg(status_color))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(pal.tile_pill_fg)
                        .child(status_text),
                )
                .child(self.render_huddle_topic_bar(session.topic.as_deref(), &pal, cx)),
        );

        // Top-right floating Lounge Music player pill + song-selector dropdown (matches Official
        // Slack's solo/lounge music banner that lets you switch between all 10 Slack tracks or stop).
        if let Some(active_song_key) = session.jukebox_song.clone() {
            stage = stage.child(self.render_huddle_music_pill(&active_song_key, &pal, cx));
        }

        // Floating effect burst banner (top-center, never shifts stage layout)
        if let Some(ActiveEffect {
            user: uid,
            emoji: effect_name,
            ..
        }) = state.active_effect()
        {
            let who = self.fixtures.user_name(uid).to_owned();
            let (glyph, label) = effect_label(effect_name);
            stage = stage.child(
                h_flex()
                    .absolute()
                    .top(px(12.))
                    .left_0()
                    .right_0()
                    .justify_center()
                    .child(
                        h_flex()
                            .px_4()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .rounded_full()
                            .bg(pal.popover_bg)
                            .border_1()
                            .border_color(pal.success.opacity(0.65))
                            .shadow_xl()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(pal.popover_fg)
                            .child(format!(
                                "{glyph} {glyph} {who} triggered {label}! {glyph} {glyph}"
                            )),
                    ),
            );
        }

        // Floating stacking reactions (bottom-left above dock)
        if let Some(reactions_el) = self.render_huddle_floating_reactions(state, &pal) {
            stage = stage.child(reactions_el);
        }

        let active_popover =
            self.render_huddle_active_popover(session, &session.channel, &people, &pal, cx);

        let body: gpui_kit::gpui::AnyElement = if let Some(drawer) = self.huddle_drawer {
            let drawer_el = self.render_huddle_drawer(
                drawer,
                state,
                &pal,
                on_jump.clone(),
                on_open_canvas.clone(),
                cx,
            );
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    h_resizable("huddle-popout-drawer")
                        .with_state(&self.huddle_drawer_resizable)
                        .with_handle_appearance(Rc::new(
                            |_: &gpui_kit::base::ResizeHandleContext,
                             _: &mut Window,
                             _: &mut App| {
                                Some(div().into_any_element())
                            },
                        ))
                        .child(resizable_panel().child(stage))
                        .child(
                            resizable_panel()
                                .size(px(340.))
                                .size_range(px(260.)..px(720.))
                                .fixed()
                                .child(drawer_el),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(stage)
                .into_any_element()
        };

        v_flex()
            .id("popout-huddle-root")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .bg(pal.stage_solid)
            .text_color(pal.drawer_fg)
            .capture_key_down(cx.listener(Self::capture_image_viewer_key_down))
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::gpui::KeyDownEvent, window, cx| {
                    this.handle_huddle_key_down(event, window, cx);
                }),
            )
            .child(header)
            .child(body)
            .child(self.render_huddle_controls(session, status_color, &pal, cx))
            .when_some(active_popover, |root, popover| {
                // Full-window transparent click-away backdrop so clicking anywhere outside any
                // huddle dropdown (audio, video, reactions, theme, invite, more) dismisses it.
                root.child(
                    div()
                        .id("popout-huddle-popover-backdrop")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.close_huddle_popovers();
                                cx.notify();
                            }),
                        )
                        .child(
                            h_flex()
                                .absolute()
                                .bottom(px(68.))
                                .left_0()
                                .right_0()
                                .justify_center()
                                .px_4()
                                .child(
                                    div()
                                        .id("popout-huddle-popover-surface")
                                        .debug_selector(|| {
                                            "popout-huddle-popover-surface".to_owned()
                                        })
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(popover),
                                ),
                        ),
                )
            })
            .when(self.huddle_popover == Some(HuddlePopover::Share), |root| {
                root.child(self.render_huddle_share_modal(
                    session.share_source_id.as_deref(),
                    &pal,
                    cx,
                ))
            })
    }
}
