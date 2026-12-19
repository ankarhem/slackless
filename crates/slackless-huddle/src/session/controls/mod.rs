//! Applying [`HuddleControl`]s from the UI to a running session: one [`Control`] method per
//! control (the `PeerMessage` ones live in [`peer_messages`]).

mod peer_messages;

use std::sync::atomic::Ordering;

use super::connected::{SessionRuntime, withdraw_screen_share_capabilities};
use super::io::{RtcController, SignalSink};
use super::media::MediaDevices;
use super::signaling_handlers::apply_index_frame;
use super::supervisor::LoopExit;
use crate::signaling::{
    build_audio_control_frame, build_remote_video_update_frame, build_subscribe_frame,
};
use crate::video::VideoTileKey;
use crate::{
    HuddleAudioConfig, HuddleControl, HuddleDataEvent, HuddleSessionSnapshot, HuddleUpdate,
};

/// Renegotiate the `SUBSCRIBE` so Chime knows whether our camera video track is live.
pub(super) async fn send_camera_subscription<R: RtcController, S: SignalSink, M: MediaDevices>(
    config: &HuddleAudioConfig,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
    video: bool,
) -> Option<LoopExit> {
    if state.subscribe_in_flight.is_some() {
        state.pending_resubscribe = true;
        state.pending_camera_resubscribe = true;
        return None;
    }
    let offer = match peer.create_gathered_offer().await {
        Ok(offer) => offer,
        Err(err) => {
            tracing::warn!(%err, video, "failed to create the camera SUBSCRIBE offer");
            return None;
        }
    };
    let frame = match build_subscribe_frame(
        state.creds,
        &offer,
        state.wants_compressed,
        config.muted,
        video,
        &state.remote_sources,
    ) {
        Ok(frame) => frame,
        Err(err) => {
            tracing::error!(
                %err,
                video,
                "failed to build the camera SUBSCRIBE frame; reconnecting"
            );
            return Some(LoopExit::Reconnect {
                err,
                was_connected: true,
            });
        }
    };
    crate::flight_recorder::record_subscribe(true, video, &frame, &offer);
    if let Err(err) = signal.send_frame(&frame).await {
        tracing::error!(
            %err,
            video,
            "failed to send the camera SUBSCRIBE; reconnecting"
        );
        return Some(LoopExit::Reconnect {
            err,
            was_connected: true,
        });
    }
    state.subscribe_in_flight = Some(tokio::time::Instant::now());
    None
}

pub(super) async fn handle_control<R: RtcController, S: SignalSink, M: MediaDevices>(
    ctrl: Option<HuddleControl>,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
) -> Option<LoopExit> {
    let mut ctl = Control {
        config,
        snap,
        peer,
        signal,
        state,
    };
    match ctrl {
        Some(HuddleControl::SetMuted(muted)) => ctl.set_muted(muted).await,
        Some(HuddleControl::SetAudioDevices { input, output }) => {
            ctl.set_audio_devices(input, output);
        }
        Some(HuddleControl::SetAudioProcessing { aec, ns, agc }) => {
            ctl.set_audio_processing(aec, ns, agc);
        }
        Some(HuddleControl::SetCamera {
            enabled,
            device_index,
            blur,
        }) => return ctl.set_camera(enabled, device_index, blur).await,
        Some(HuddleControl::SetBlurBackground(blur)) => ctl.set_blur_background(blur),
        Some(HuddleControl::SetScreenShare {
            source_id,
            share_audio,
        }) => ctl.set_screen_share(source_id, share_audio).await,
        Some(HuddleControl::SendReaction {
            emoji,
            kind,
            emoji_url,
        }) => ctl.send_reaction(emoji, kind, emoji_url).await,
        Some(HuddleControl::SetHandRaised(raised)) => ctl.set_hand_raised(raised).await,
        Some(HuddleControl::SetStickyEmoji(emoji)) => ctl.set_sticky_emoji(emoji).await,
        Some(HuddleControl::SendDraw(draw_msg)) => ctl.send_draw(draw_msg).await,
        Some(HuddleControl::SetJukebox(song_key)) => ctl.set_jukebox(song_key).await,
        Some(HuddleControl::MutePeer(peer_id)) => ctl.mute_peer(peer_id).await,
        Some(HuddleControl::SetTopic(topic)) => ctl.set_topic(topic),
        Some(HuddleControl::SetBackground(bg_id)) => ctl.set_background(bg_id),
        Some(HuddleControl::SetCaptionsEnabled(enabled)) => ctl.set_captions_enabled(enabled),
        Some(HuddleControl::SetAudioOnly(audio_only)) => {
            return ctl.set_audio_only(audio_only).await;
        }
        Some(HuddleControl::Leave) | None => return Some(LoopExit::LeftCleanly),
    }
    None
}

/// What handling one [`HuddleControl`] may touch; one method per control.
struct Control<'c, 'a, R, S, M: MediaDevices> {
    config: &'c mut HuddleAudioConfig,
    snap: &'c mut HuddleSessionSnapshot,
    peer: &'c R,
    signal: &'c mut S,
    state: &'c mut SessionRuntime<'a, M>,
}

impl<R: RtcController, S: SignalSink, M: MediaDevices> Control<'_, '_, R, S, M> {
    fn publish(&self, update: HuddleUpdate) {
        let _ = self.state.updates.send(update);
    }

    fn publish_state(&self) {
        self.publish(HuddleUpdate::State(Box::new(self.snap.clone())));
    }

    fn close_local_camera_tile(&mut self) {
        if self.snap.video {
            self.snap.video = false;
            self.publish(HuddleUpdate::VideoTileClosed(VideoTileKey::LocalCamera));
        }
    }

    async fn set_muted(&mut self, muted: bool) {
        self.config.muted = muted;
        self.state.shared.muted.store(muted, Ordering::Relaxed);
        self.snap.muted = muted;
        if let Err(err) = self
            .signal
            .send_frame(&build_audio_control_frame(muted))
            .await
        {
            tracing::warn!(%err, muted, "failed to send AUDIO_CONTROL mute state");
        }
        self.publish_state();
    }

    fn set_audio_processing(&mut self, aec: bool, ns: bool, agc: bool) {
        self.config.aec = aec;
        self.config.ns = ns;
        self.config.agc = agc;
        self.snap.aec = aec;
        self.snap.ns = ns;
        self.snap.agc = agc;
        self.state.shared.aec.store(aec, Ordering::Relaxed);
        self.state.shared.ns.store(ns, Ordering::Relaxed);
        self.state.shared.agc.store(agc, Ordering::Relaxed);
        self.publish_state();
    }

    fn set_audio_devices(&mut self, input: Option<String>, output: Option<String>) {
        let prev = self.config.clone();
        self.config.input_device = input.clone();
        self.config.output_device = output.clone();
        self.snap.input_device = input;
        self.snap.output_device = output;
        self.state.start_audio_switch(self.config.clone(), prev);
        self.publish_state();
    }

    async fn set_camera(
        &mut self,
        enabled: bool,
        device_index: Option<usize>,
        blur: bool,
    ) -> Option<LoopExit> {
        self.config.camera_device = device_index;
        self.config.blur_background = blur;
        self.snap.blur_background = blur;
        if enabled
            && self.snap.audio_only
            && let Some(exit) = self.set_audio_only(false).await
        {
            // Explicitly enabling the local camera exits audio-only mode so `snap.audio_only`
            // and `snap.video` can never be active simultaneously.
            return Some(exit);
        }
        let generation = self.state.bump_camera_gen();
        let mut exit = None;
        if enabled {
            let compact = self.snap.sharing;
            self.state
                .start_camera(generation, device_index, blur, compact);
        } else {
            self.state.stop_camera();
            self.close_local_camera_tile();
            if !self.snap.sharing {
                self.state.perf.clear_tx();
            }
            exit = send_camera_subscription(self.config, self.peer, self.signal, self.state, false)
                .await;
        }
        self.publish_state();
        exit
    }

    fn set_blur_background(&mut self, blur: bool) {
        self.config.blur_background = blur;
        self.snap.blur_background = blur;
        self.state.media.set_camera_blur(blur);
        self.publish_state();
    }

    async fn set_screen_share(&mut self, source_id: Option<String>, share_audio: bool) {
        let generation = self.state.bump_screen_share_gen();
        if let Some(src_id) = source_id {
            // Native `#content` second Chime session — runs simultaneously with camera!
            self.state
                .start_screen_share(generation, src_id, share_audio);
        } else {
            self.state.stop_screen_share();
            self.snap.sharing = false;
            self.snap.share_source_id = None;
            self.snap.screen_audio_device = None;
            self.state.media.set_camera_compact(false);
            if !self.snap.video {
                self.state.perf.clear_tx();
            }
            withdraw_screen_share_capabilities(&self.state.creds.attendee_id, self.signal).await;
            self.publish(HuddleUpdate::VideoTileClosed(VideoTileKey::LocalScreen));
        }
        self.publish_state();
    }

    fn set_topic(&mut self, topic: String) {
        self.snap.topic = (!topic.trim().is_empty()).then(|| topic.clone());
        self.publish(HuddleUpdate::DataEvent(HuddleDataEvent::Topic {
            user: self.state.self_user.clone(),
            topic,
        }));
        self.publish_state();
    }

    fn set_background(&mut self, bg_id: Option<String>) {
        self.snap.background_id = bg_id;
        self.publish_state();
    }

    fn set_captions_enabled(&mut self, enabled: bool) {
        self.snap.captions_enabled = enabled;
        self.publish_state();
    }

    async fn set_audio_only(&mut self, audio_only: bool) -> Option<LoopExit> {
        self.snap.audio_only = audio_only;
        self.state
            .vdec_audio_only
            .store(audio_only, Ordering::Relaxed);
        let mut exit = None;
        if audio_only {
            let had_video = self.snap.video;
            self.state.bump_camera_gen();
            self.state.stop_camera();
            self.close_local_camera_tile();
            if self.state.subscribe_in_flight.is_some() {
                // Keep `remote_sources` intact while a `SUBSCRIBE_ACK` is in flight so its SDP
                // normalization (`mid_to_ssrc`) still maps the subscribed mids; flush the
                // unsubscribe right after `SUBSCRIBE_ACK` finishes.
                if had_video && !self.snap.sharing {
                    self.state.perf.clear_tx();
                }
                if !self.state.remote_sources.is_empty() || had_video {
                    self.state.pending_resubscribe = true;
                }
                if had_video {
                    self.state.pending_camera_resubscribe = true;
                }
            } else {
                let removed_mids: Vec<String> = self
                    .state
                    .remote_sources
                    .drain(..)
                    .map(|(m, _)| m)
                    .collect();
                if let Ok(mut rt) = self.state.vdec_routing.lock() {
                    rt.remote_sources.clear();
                }
                if had_video {
                    if !self.snap.sharing {
                        self.state.perf.clear_tx();
                    }
                    exit = send_camera_subscription(
                        self.config,
                        self.peer,
                        self.signal,
                        self.state,
                        false,
                    )
                    .await;
                }
                if exit.is_none() && !removed_mids.is_empty() {
                    crate::flight_recorder::record_remote_video_update(&removed_mids);
                    let upd = build_remote_video_update_frame(Vec::new(), removed_mids);
                    if let Err(err) = self.signal.send_frame(&upd).await {
                        tracing::warn!(%err, "failed to send audio-only REMOTE_VIDEO_UPDATE");
                    }
                }
            }
            self.state.vdec_clear.store(true, Ordering::Relaxed);
            for tile in self.state.active_remote_tiles.drain() {
                let _ = self.state.updates.send(HuddleUpdate::VideoTileClosed(tile));
            }
        } else if let Some(index) = self.state.last_index.clone() {
            exit = apply_index_frame(
                &index,
                self.config,
                self.snap,
                self.peer,
                self.signal,
                self.state,
            )
            .await;
        }
        self.publish_state();
        exit
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use slackless_types::{ChannelId, UserId};
    use tokio::sync::mpsc;

    use super::*;
    use crate::HuddleCredentials;
    use crate::audio::AudioSharedState;
    use crate::backend::VideoFrameSink;
    use crate::content_share::ContentShareEndedCallback;
    use crate::metrics::HuddlePerfCounters;
    use crate::proto::{SdkPingPongFrame, SdkSignalFrame};
    use crate::session::background::apply_background_done_with_exit;
    use crate::session::io::BoxFuture;
    use crate::session::media::{AudioSwitch, BackgroundDone};
    use crate::session::video_rx::VideoRoutingTable;

    #[derive(Default)]
    struct StubSignal {
        sent: Vec<SdkSignalFrame>,
    }

    impl SignalSink for StubSignal {
        fn send_frame<'a>(
            &'a mut self,
            frame: &'a SdkSignalFrame,
        ) -> BoxFuture<'a, crate::Result<()>> {
            self.sent.push(frame.clone());
            Box::pin(async { Ok(()) })
        }

        fn reply_ping_if_needed<'a>(
            &'a mut self,
            _pp: &'a SdkPingPongFrame,
        ) -> BoxFuture<'a, bool> {
            Box::pin(async { false })
        }
    }

    #[derive(Default)]
    struct StubRtc;

    impl RtcController for StubRtc {
        fn set_remote_answer<'a>(&'a self, _answer: String) -> BoxFuture<'a, crate::Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn create_gathered_offer<'a>(&'a self) -> BoxFuture<'a, crate::Result<String>> {
            Box::pin(async { Ok("v=0\r\n".into()) })
        }

        fn prepare_video_receive_offer<'a>(
            &'a self,
            count: usize,
        ) -> BoxFuture<'a, crate::Result<(String, Vec<String>)>> {
            let mids = (0..count).map(|i| (i + 2).to_string()).collect();
            Box::pin(async move { Ok(("v=0\r\n".into(), mids)) })
        }
    }

    #[derive(Default)]
    struct StubMedia;

    impl MediaDevices for StubMedia {
        type InboundAudio = ();
        type Audio = ();
        type Camera = ();
        type ScreenShare = ();

        fn stop_audio(&mut self) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }

        fn switch_audio(
            &mut self,
            _new: HuddleAudioConfig,
            _prev: HuddleAudioConfig,
            _parked: Option<Self::InboundAudio>,
        ) -> BoxFuture<'static, AudioSwitch<Self::Audio, Self::InboundAudio>> {
            Box::pin(async { AudioSwitch::Switched(()) })
        }

        fn install_audio(&mut self, _audio: Self::Audio) {}

        fn start_camera(
            &mut self,
            _device_index: Option<usize>,
            _blur: bool,
            _compact: bool,
            _outbound_h264_tx: mpsc::UnboundedSender<Vec<u8>>,
            _on_preview: VideoFrameSink,
            _perf: Arc<HuddlePerfCounters>,
        ) -> BoxFuture<'static, crate::Result<Self::Camera>> {
            Box::pin(async { Ok(()) })
        }

        fn install_camera(&mut self, _camera: Self::Camera) {}
        fn stop_camera(&mut self) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
        fn set_camera_blur(&mut self, _blur: bool) {}
        fn set_camera_compact(&mut self, _compact: bool) {}
        fn force_camera_keyframe(&mut self) {}
        fn set_camera_target_bitrate(&mut self, _bps: u32) {}

        fn start_screen_share(
            &mut self,
            _creds: HuddleCredentials,
            _source_id: String,
            _share_audio: bool,
            _on_preview: VideoFrameSink,
            _perf: Arc<HuddlePerfCounters>,
            _on_ended: ContentShareEndedCallback,
        ) -> BoxFuture<'static, crate::Result<Self::ScreenShare>> {
            Box::pin(async { Ok(()) })
        }

        fn screen_share_loopback(_share: &Self::ScreenShare) -> Option<String> {
            None
        }

        fn install_screen_share(&mut self, _share: Self::ScreenShare) {}
        fn stop_screen_share(&mut self) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
        fn set_jukebox(&mut self, _output_device: Option<String>, _song_key: Option<&str>) {}
    }

    fn test_creds() -> HuddleCredentials {
        HuddleCredentials {
            channel: ChannelId::from("C01"),
            call_id: "R01".into(),
            meeting_id: "M01".into(),
            attendee_id: "att-self".into(),
            external_user_id: "T01:U0SELF".into(),
            join_token: "tok".into(),
            signaling_url: "wss://example.invalid".into(),
            audio_host_url: "127.0.0.1:3478".into(),
            turn_control_url: "https://example.invalid".into(),
            thread_root_ts: None,
            canvas_file_id: None,
            huddle_link: None,
        }
    }

    fn make_runtime<'a>(
        creds: &'a HuddleCredentials,
        updates: &'a mpsc::UnboundedSender<HuddleUpdate>,
    ) -> (
        SessionRuntime<'a, StubMedia>,
        mpsc::UnboundedReceiver<BackgroundDone<StubMedia>>,
    ) {
        let (outbound_h264_tx, _h264_rx) = mpsc::unbounded_channel();
        let (bg_done_tx, bg_done_rx) = mpsc::unbounded_channel();
        let rt = SessionRuntime {
            creds,
            updates,
            wants_compressed: false,
            self_user: UserId::from("U0SELF"),
            self_content_attendee: "att-self#content".into(),
            media: StubMedia,
            parked_inbound_audio: None,
            audio_switch_in_flight: false,
            audio_op: None,
            camera_gen: 0,
            camera_latest_gen: Arc::new(AtomicU64::new(0)),
            camera_op: None,
            pending_camera: None,
            screen_share_gen: 0,
            screen_share_latest_gen: Arc::new(AtomicU64::new(0)),
            screen_share_op: None,
            pending_screen_share: None,
            shared: AudioSharedState::from_config(&HuddleAudioConfig::default()),
            remote_sources: Vec::new(),
            active_remote_tiles: HashSet::new(),
            stream_users: HashMap::new(),
            attendee_to_user: HashMap::new(),
            muted_peers: HashSet::new(),
            remote_speakers: Vec::new(),
            ssrc_to_stream_id: HashMap::new(),
            last_sdp_answer: None,
            subscribe_in_flight: None,
            pending_resubscribe: false,
            pending_camera_resubscribe: false,
            last_index: None,
            vdec_routing: Arc::new(Mutex::new(VideoRoutingTable::default())),
            vdec_audio_only: Arc::new(AtomicBool::new(false)),
            vdec_clear: Arc::new(AtomicBool::new(false)),
            vdec_shutdown: Arc::new(AtomicBool::new(false)),
            perf: Arc::new(HuddlePerfCounters::default()),
            outbound_h264_tx,
            bg_done_tx,
        };
        (rt, bg_done_rx)
    }

    #[tokio::test]
    async fn set_camera_enabled_while_audio_only_exits_audio_only_and_enforces_invariant() {
        let creds = test_creds();
        let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
        let (mut rt, mut bg_rx) = make_runtime(&creds, &upd_tx);
        let mut sig = StubSignal::default();
        let rtc = StubRtc;
        let mut cfg = HuddleAudioConfig::default();
        let mut snap = HuddleSessionSnapshot::default();

        let exit = handle_control(
            Some(HuddleControl::SetAudioOnly(true)),
            &mut cfg,
            &mut snap,
            &rtc,
            &mut sig,
            &mut rt,
        )
        .await;
        assert!(exit.is_none());
        assert!(snap.audio_only);
        assert!(!snap.video);
        assert!(rt.vdec_audio_only.load(Ordering::Relaxed));

        let exit = handle_control(
            Some(HuddleControl::SetCamera {
                enabled: true,
                device_index: Some(0),
                blur: false,
            }),
            &mut cfg,
            &mut snap,
            &rtc,
            &mut sig,
            &mut rt,
        )
        .await;
        assert!(exit.is_none());
        assert!(
            !snap.audio_only,
            "enabling camera must exit audio-only mode"
        );
        assert!(!rt.vdec_audio_only.load(Ordering::Relaxed));
        assert!(!(snap.audio_only && snap.video));

        // Drain background stop (from SetAudioOnly) and CameraStart until camera is installed.
        for _ in 0..4 {
            let Ok(Some(done)) = tokio::time::timeout(Duration::from_secs(1), bg_rx.recv()).await
            else {
                break;
            };
            let done_exit =
                apply_background_done_with_exit(done, &mut cfg, &mut snap, &rtc, &mut sig, &mut rt)
                    .await;
            assert!(done_exit.is_none());
            assert!(!(snap.audio_only && snap.video));
            if snap.video {
                break;
            }
        }
        assert!(snap.video);
        assert!(!snap.audio_only);
        assert!(sig.sent.iter().any(|f| f.sub.is_some()));
    }
}
