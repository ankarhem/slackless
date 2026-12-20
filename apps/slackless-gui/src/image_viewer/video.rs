//! Native video playback inside the viewer: opening the player (a cached download through the
//! workspace fetcher, or HLS straight from the url), the frame tick that feeds the stage, the
//! transport and the transcript playhead, and the transport's controls.

use std::sync::Arc;

use gpui_kit::gpui::{Context, Window};
use slackless_core::huddle::NativeVideoPlayer;

use super::playback::{Playback, VideoPlayback};
use super::{ImageViewer, ViewerVideo};

/// Number of post-pause/seek ticks before the viewer's video timer idles at 0% CPU.
const VIEWER_SETTLE_TICKS: u32 = 15;
/// Default volume restored when unmuting a video whose volume was lowered to 0%.
const UNMUTE_RESTORE_VOLUME: f32 = 0.5;

/// Compute `(next_muted, restore_volume)` when toggling mute on a video whose current player
/// state is `(muted, volume)`. Effectively muted videos (`muted || volume <= 0.001`) unmute and
/// restore a sensible audible volume when `volume <= 0.001`.
fn next_mute_transition(muted: bool, volume: f32) -> (bool, Option<f32>) {
    let effective_volume = if volume.is_finite() { volume } else { 1.0 };
    if muted || effective_volume <= 0.001 {
        let restore = (effective_volume <= 0.001).then_some(UNMUTE_RESTORE_VOLUME);
        (false, restore)
    } else {
        (true, None)
    }
}

/// What the stage and the transport read off the player between ticks.
pub(super) struct VideoState {
    pub(super) loading: bool,
    pub(super) playing: bool,
    pub(super) muted: bool,
    pub(super) ended: bool,
    pub(super) position_secs: f64,
    pub(super) duration_secs: f64,
    pub(super) rate: f32,
    pub(super) volume: f32,
    pub(super) surface: Option<Arc<crate::media::VideoSurface>>,
    pub(super) error: Option<String>,
}

impl ImageViewer {
    /// The player's state as the stage and the transport show it: a video still loading reports
    /// the fallback duration and its error, no position.
    pub(super) fn video_state(&self) -> VideoState {
        let Some(pb) = self.video_playback() else {
            return VideoState {
                loading: false,
                playing: false,
                muted: false,
                ended: false,
                position_secs: 0.0,
                duration_secs: 0.0,
                rate: 1.0,
                volume: 1.0,
                surface: None,
                error: None,
            };
        };
        let Some(player) = pb.player.as_ref() else {
            return VideoState {
                loading: pb.loading,
                playing: false,
                muted: false,
                ended: false,
                position_secs: 0.0,
                duration_secs: pb.fallback_duration_secs,
                rate: 1.0,
                volume: 1.0,
                surface: pb.last_frame.clone(),
                error: pb.error.clone(),
            };
        };
        let st = player.state();
        let duration_secs = crate::media::sanitize_secs(st.duration_secs);
        VideoState {
            loading: pb.loading,
            playing: st.playing,
            muted: st.muted,
            ended: st.ended,
            position_secs: crate::media::sanitize_secs(st.position_secs),
            duration_secs: if duration_secs > 0.0 {
                duration_secs
            } else {
                pb.fallback_duration_secs
            },
            rate: if st.rate.is_finite() && st.rate > 0.0 {
                st.rate
            } else {
                1.0
            },
            volume: if st.volume.is_finite() {
                st.volume.clamp(0.0, 1.0)
            } else {
                1.0
            },
            surface: pb.last_frame.clone(),
            error: pb.error.clone(),
        }
    }

    /// Open `video`: an inline player expanding into the viewer hands over its position and
    /// rate; the player loads in the background under the loading overlay.
    pub(super) fn start_video(
        &mut self,
        video: ViewerVideo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.media_gen;
        let carry = crate::media::take_inline_handoff_for_viewer(&video.file_id, window, cx);
        let fallback_duration_secs = video.duration_ms.map_or(0.0, |ms| ms as f64 / 1000.0);
        let hls = crate::media::is_hls_url(&video.url);

        let fetcher = if hls {
            crate::media::fetcher_for_url(&video.url, cx)
        } else {
            let Some(fetcher) = crate::media::fetcher_for_url(&video.url, cx) else {
                self.playback = Some(Playback::Video(VideoPlayback {
                    loading: false,
                    player: None,
                    last_frame: None,
                    error: Some("Playback needs a signed-in workspace.".to_owned()),
                    fallback_duration_secs,
                    _load_task: None,
                    tick_task: None,
                }));
                cx.notify();
                return;
            };
            Some(fetcher)
        };

        let file_id = video.file_id;
        let url = video.url;
        let ext = video.ext;
        let fetch_url = url.clone();
        let fetch_ext = ext.clone();
        let cache_id = file_id.clone();
        let load_task = cx.spawn_in(window, async move |weak, cx| {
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
                let path = crate::media::fetch_cached_media(
                    fetcher,
                    cache_id,
                    fetch_url,
                    fetch_ext,
                    bg.clone(),
                )
                .await;
                match path {
                    Ok(path) => bg
                        .spawn(async move { NativeVideoPlayer::open(&path) })
                        .await
                        .map_err(|e| e.to_string()),
                    Err(err) => Err(err),
                }
            };
            let _ = weak.update_in(cx, |viewer, window, cx| {
                if viewer.media_gen != generation {
                    drop(open_res);
                    return;
                }
                match open_res {
                    Ok(player) => {
                        if let Some(handoff) = carry {
                            if handoff.muted {
                                player.set_muted(true);
                            }
                            if (handoff.rate - 1.0).abs() > 0.01 {
                                player.set_rate(handoff.rate);
                            }
                            if handoff.position_secs.is_finite() && handoff.position_secs > 0.05 {
                                player.seek(handoff.position_secs);
                            }
                        }
                        player.play();
                        let initial_frame = crate::media::copy_player_surface(&player);
                        if let Some(Playback::Video(pb)) = viewer.playback.as_mut() {
                            pb.loading = false;
                            pb.error = None;
                            pb.last_frame = initial_frame;
                            pb.player = Some(player);
                        }
                        if !hls && !file_id.starts_with("bk-video-") {
                            crate::media::transcribe_media(
                                slackless_core::types::FileId::from(file_id.clone()),
                                url,
                                ext,
                                true,
                                window,
                                cx,
                            );
                        }
                        viewer.spawn_video_tick_loop(window, cx);
                        cx.notify();
                    }
                    Err(err) => {
                        if let Some(Playback::Video(pb)) = viewer.playback.as_mut() {
                            pb.loading = false;
                            pb.error = Some(err);
                        }
                        cx.notify();
                    }
                }
            });
        });
        self.playback = Some(Playback::Video(VideoPlayback {
            loading: true,
            player: None,
            last_frame: None,
            error: None,
            fallback_duration_secs,
            _load_task: Some(load_task),
            tick_task: None,
        }));
        cx.notify();
    }

    /// Tick the player every frame while it plays (and a few ticks after a pause or a seek),
    /// copying its surface into the stage and its playhead into the transcript drawer.
    pub(super) fn spawn_video_tick_loop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let generation = self.media_gen;
        let tick_task = cx.spawn_in(window, async move |weak, cx| {
            let mut idle_ticks = 0u32;
            loop {
                cx.background_executor()
                    .timer(crate::media::VIDEO_FRAME_INTERVAL)
                    .await;
                let keep_going = weak
                    .update(cx, |viewer, cx| {
                        if viewer.media_gen != generation {
                            return false;
                        }
                        let Some(Playback::Video(pb)) = viewer.playback.as_mut() else {
                            return false;
                        };
                        let Some(player) = pb.player.as_ref() else {
                            return false;
                        };
                        if let Some(frame) = crate::media::copy_player_surface(player) {
                            pb.last_frame = Some(frame);
                        }
                        let st = player.state();
                        if st.failed {
                            pb.error = Some("Video playback failed.".to_owned());
                        }
                        // The transport bar follows every tick; the transcript only repaints
                        // when the cue under the playhead changes.
                        if let Some((transcript, _)) = &viewer.transcript {
                            let position = crate::media::sanitize_secs(st.position_secs);
                            transcript.update(cx, |transcript, cx| {
                                transcript.set_playhead(position, st.playing, cx);
                            });
                        }
                        cx.notify();
                        if st.failed {
                            return false;
                        }
                        if st.playing && !st.ended {
                            idle_ticks = 0;
                            true
                        } else {
                            idle_ticks += 1;
                            idle_ticks < VIEWER_SETTLE_TICKS
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        if let Some(Playback::Video(pb)) = self.playback.as_mut() {
            pb.tick_task = Some(tick_task);
        }
    }

    /// Toggle play/pause on the viewer's currently open video.
    pub fn toggle_video_play(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let playing = {
            let Some(Playback::Video(pb)) = self.playback.as_mut() else {
                return;
            };
            let Some(player) = pb.player.as_ref() else {
                return;
            };
            player.toggle_play();
            if let Some(frame) = crate::media::copy_player_surface(player) {
                pb.last_frame = Some(frame);
            }
            player.state().playing
        };
        if playing {
            crate::media::stop_audio(window, cx);
            crate::media::stop_active_inline_video(window, cx);
        }
        self.spawn_video_tick_loop(window, cx);
        cx.notify();
    }

    /// Toggle mute/unmute on the viewer's currently open video. When unmuting at `0%` volume,
    /// restores a sensible audible level so pressing `m` or clicking mute always restores sound.
    pub fn toggle_video_mute(&mut self, cx: &mut Context<Self>) {
        let Some(player) = self.video_playback().and_then(|pb| pb.player.as_ref()) else {
            return;
        };
        let st = player.state();
        let (next_muted, restore_volume) = next_mute_transition(st.muted, st.volume);
        if let Some(vol) = restore_volume {
            player.set_volume(vol);
        }
        player.set_muted(next_muted);
        cx.notify();
    }

    /// Adjust playback volume by `delta` (`-1.0..=1.0`, e.g. `±0.1`) on the viewer's open video.
    pub fn adjust_video_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        let Some(player) = self.video_playback().and_then(|pb| pb.player.as_ref()) else {
            return;
        };
        player.adjust_volume(delta);
        cx.notify();
    }

    /// Cycle playback speed (`1x -> 1.5x -> 2x -> 1x`) on the viewer's currently open video.
    pub fn cycle_video_rate(&mut self, cx: &mut Context<Self>) {
        let Some(player) = self.video_playback().and_then(|pb| pb.player.as_ref()) else {
            return;
        };
        player.cycle_rate();
        cx.notify();
    }

    /// Seek the viewer's currently open video relative to its current position by `delta_secs`.
    pub fn seek_video_relative(
        &mut self,
        delta_secs: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cur) = self
            .video_playback()
            .and_then(|pb| pb.player.as_ref())
            .map(|p| crate::media::sanitize_secs(p.state().position_secs))
        else {
            return;
        };
        self.seek_video((cur + delta_secs).max(0.0), window, cx);
    }

    /// Seek the viewer's currently open video to `secs`.
    pub fn seek_video(&mut self, secs: f64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Playback::Video(pb)) = self.playback.as_mut() else {
            return;
        };
        let Some(player) = pb.player.as_ref() else {
            return;
        };
        let duration = crate::media::sanitize_secs(player.state().duration_secs);
        let target = if duration > 0.0 {
            crate::media::sanitize_secs(secs).min(duration)
        } else {
            crate::media::sanitize_secs(secs)
        };
        player.seek(target);
        if let Some(frame) = crate::media::copy_player_surface(player) {
            pb.last_frame = Some(frame);
        }
        self.spawn_video_tick_loop(window, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use gpui::{Entity, ImageSource, IntoElement, Render, Resource};

    use super::*;
    use crate::image_viewer::{ViewerImage, ViewerMedia};

    #[gpui::test]
    fn viewer_video_poster_routes_through_viewer_cache_and_evicts_on_close(
        cx: &mut gpui::TestAppContext,
    ) {
        let default_cache = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.set_http_client(Arc::new(crate::media::OfflineHttp));
            let cache = crate::media::BoundedImageCache::new(
                crate::media::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            crate::media::set_default_image_cache(cache.clone(), cx);
            cache
        });

        // Extensionless URI previously fell back to `default_image_cache` because `Picture`
        // treated extensionless URIs as potentially animated when no explicit cache was passed.
        let poster_res = Resource::Uri("https://example.invalid/video-poster-no-ext".into());
        let items = Rc::new(vec![ViewerImage {
            source: ImageSource::Resource(poster_res.clone()),
            name: "clip.mp4".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Video(ViewerVideo {
                file_id: "F_POSTER_CACHE".into(),
                url: "https://files.slack.com/pri/clip.mp4".into(),
                ext: "mp4".into(),
                duration_ms: Some(4_000),
                inline_transcript: None,
                vtt_url: None,
            }),
        }]);

        let (host, vcx) = cx.add_window_view(|window, cx| {
            let entity = ImageViewer::new(
                Arc::new(crate::fixtures::load()),
                "#eng".into(),
                items,
                0,
                window,
                cx,
            );
            struct Host(Entity<ImageViewer>);
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    self.0.clone()
                }
            }
            Host(entity)
        });

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let iv = host.read(cx).0.clone();
            assert!(
                iv.read(cx).image_cache.read(cx).contains(&poster_res),
                "ImageViewer video poster must load through the viewer's transient image_cache"
            );
            assert!(
                !default_cache.read(cx).contains(&poster_res),
                "ImageViewer video poster must not leak into the workspace default_image_cache"
            );

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
            assert!(
                !iv.read(cx).image_cache.read(cx).contains(&poster_res),
                "evict_assets must evict the video poster on viewer close"
            );
        });
    }

    #[test]
    fn toggle_video_mute_transition_restores_audio_at_zero_volume() {
        // Lowered to 0% without muted flag -> unmute and restore default volume.
        assert_eq!(
            next_mute_transition(false, 0.0),
            (false, Some(UNMUTE_RESTORE_VOLUME))
        );
        assert_eq!(
            next_mute_transition(false, 0.0005),
            (false, Some(UNMUTE_RESTORE_VOLUME))
        );
        // Muted AND at 0% volume -> unmute and restore default volume.
        assert_eq!(
            next_mute_transition(true, 0.0),
            (false, Some(UNMUTE_RESTORE_VOLUME))
        );
        // Muted with non-zero saved volume -> unmute while keeping existing volume.
        assert_eq!(next_mute_transition(true, 0.7), (false, None));
        // Audible -> mute without altering volume.
        assert_eq!(next_mute_transition(false, 1.0), (true, None));
        assert_eq!(next_mute_transition(false, f32::NAN), (true, None));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn toggle_video_mute_at_zero_volume_restores_native_player_volume(
        cx: &mut gpui::TestAppContext,
    ) {
        use slackless_core::huddle::clips::mux_h264_mp4;
        use slackless_core::huddle::video::H264VideoEncoder;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let w = 160usize;
        let h = 96usize;
        let mut enc = H264VideoEncoder::new_screen().expect("openh264 screen encoder");
        let y_len = w * h;
        let uv_len = (w / 2) * (h / 2);
        let u_plane = vec![128u8; uv_len];
        let v_plane = vec![128u8; uv_len];
        let mut frames = Vec::new();
        for f in 0..8u8 {
            let pixels = vec![f.saturating_mul(20); y_len];
            frames.push(
                enc.encode_i420(&pixels, &u_plane, &v_plane, w, h)
                    .expect("encode frame"),
            );
        }
        let mp4 = mux_h264_mp4(w as u32, h as u32, 12, &frames).expect("mux mp4");
        let path = std::env::temp_dir().join(format!(
            "slackless-viewer-mute-test-{}.mp4",
            std::process::id()
        ));
        std::fs::write(&path, &mp4).expect("write temp mp4");

        let player = NativeVideoPlayer::open(&path).expect("open synthetic mp4");
        player.set_volume(0.0);
        player.set_muted(false);

        let items = Rc::new(vec![ViewerImage {
            source: crate::image_viewer::item::empty_placeholder_source(),
            name: "clip.mp4".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Image,
        }]);
        let (host, vcx) = cx.add_window_view(|window, cx| {
            let entity = ImageViewer::new(
                Arc::new(crate::fixtures::load()),
                "#eng".into(),
                items,
                0,
                window,
                cx,
            );
            struct Host(Entity<ImageViewer>);
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    self.0.clone()
                }
            }
            Host(entity)
        });

        vcx.update(|window, cx| {
            let iv = host.read(cx).0.clone();
            iv.update(cx, |v, cx| {
                v.playback = Some(Playback::Video(VideoPlayback {
                    loading: false,
                    player: Some(player),
                    last_frame: None,
                    error: None,
                    fallback_duration_secs: 1.0,
                    _load_task: None,
                    tick_task: None,
                }));
                v.toggle_video_mute(cx);
                let st = v.video_state();
                assert!(
                    !st.muted,
                    "unmuting at 0% volume must not leave player muted"
                );
                assert!(
                    (st.volume - UNMUTE_RESTORE_VOLUME).abs() < 0.05,
                    "unmuting at 0% volume must restore audible volume, got {}",
                    st.volume
                );
                v.evict_assets(window, cx);
            });
        });
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn viewer_video_and_media_fetcher_route_private_urls_by_owning_workspace(
        cx: &mut gpui::TestAppContext,
    ) {
        let team_a = "T0VIDROUTEA";
        let session = slackless_core::auth::Session {
            team_id: slackless_core::types::TeamId::from(team_a),
            user_id: slackless_core::types::UserId::from("U0VID"),
            workspace_url: "https://acme.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-vid-a".into(),
        };
        let store = slackless_core::store::Store::open_in_memory().expect("store");
        let handle = slackless_core::Client::start_with_endpoints(
            session,
            store,
            "http://127.0.0.1:1/api/",
            "ws://127.0.0.1:1/",
        )
        .expect("start core");
        let fetcher_a = handle.fetcher();
        let _ = handle.shutdown();

        let url_a = format!("https://files.slack.com/files-pri/{team_a}-FVID1/clip.mp4");
        let url_other = "https://files.slack.com/files-pri/T0VIDOTHER-FVID2/other.mp4".to_owned();
        let tok_a =
            crate::media::CoreHttp::register_workspace_fetcher(team_a.to_owned(), fetcher_a);

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::media::disable_downloads(cx);

            let routed = crate::media::fetcher_for_url(&url_a, cx)
                .expect("crate::media::fetcher_for_url must route private URL to owning workspace");
            assert_eq!(
                routed.file_cookie_header(&url_a).as_deref(),
                Some("d=xoxd-vid-a")
            );
            assert!(
                crate::media::fetcher_for_url(&url_other, cx).is_none(),
                "unregistered team URL must return None while active workspace is offline"
            );
        });

        let items = Rc::new(vec![
            ViewerImage {
                source: crate::image_viewer::item::empty_placeholder_source(),
                name: "clip.mp4".into(),
                user: None,
                taken_at: None,
                download: None,
                media: ViewerMedia::Video(ViewerVideo {
                    file_id: "FVID_ROUTE_A".into(),
                    url: url_a,
                    ext: "mp4".into(),
                    duration_ms: Some(4_000),
                    inline_transcript: None,
                    vtt_url: None,
                }),
            },
            ViewerImage {
                source: crate::image_viewer::item::empty_placeholder_source(),
                name: "other.mp4".into(),
                user: None,
                taken_at: None,
                download: None,
                media: ViewerMedia::Video(ViewerVideo {
                    file_id: "FVID_ROUTE_OTHER".into(),
                    url: url_other,
                    ext: "mp4".into(),
                    duration_ms: Some(4_000),
                    inline_transcript: None,
                    vtt_url: None,
                }),
            },
        ]);

        let (host, vcx) = cx.add_window_view(|window, cx| {
            let entity = ImageViewer::new(
                Arc::new(crate::fixtures::load()),
                "#eng".into(),
                items,
                0,
                window,
                cx,
            );
            struct Host(Entity<ImageViewer>);
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    self.0.clone()
                }
            }
            Host(entity)
        });

        vcx.update(|window, cx| {
            let iv = host.read(cx).0.clone();
            {
                let st = iv.read(cx).video_state();
                assert!(
                    st.loading && st.error.is_none(),
                    "team A private video must start loading via team A's fetcher even while offline"
                );
            }

            // Stepping to item 1 cancels item 0's pending load task and verifies an unregistered
            // team video reports offline instead of borrowing another workspace's fetcher.
            iv.update(cx, |v, cx| v.step(1, window, cx));
            {
                let st = iv.read(cx).video_state();
                assert!(
                    !st.loading && st.error.is_some(),
                    "unregistered team private video must fail offline without borrowing team A's fetcher"
                );
            }

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });

        crate::media::CoreHttp::unregister_workspace_fetcher(team_a, Some(tok_a));
    }
}
