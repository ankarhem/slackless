//! Device operations the event loop runs off itself (audio device switches, camera and
//! `#content` screen-share starts) and applying their results once they report back.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::connected::{
    SessionRuntime, announce_screen_share_capabilities, withdraw_screen_share_capabilities,
};
use super::controls::send_camera_subscription;
use super::io::{RtcController, SignalSink};
use super::media::{
    AudioSwitch, BackgroundDone, MediaDevices, PendingCameraOp, PendingScreenShareOp,
};
use super::supervisor::LoopExit;
use crate::backend::VideoFrameSink;
use crate::content_share::ContentShareEndedCallback;
use crate::video::VideoTileKey;
use crate::{HuddleAudioConfig, HuddleSessionSnapshot, HuddleUpdate};

impl<M: MediaDevices> SessionRuntime<'_, M> {
    pub(super) fn bump_camera_gen(&mut self) -> u64 {
        self.camera_gen += 1;
        self.camera_latest_gen
            .store(self.camera_gen, Ordering::Release);
        self.camera_gen
    }

    pub(super) fn bump_screen_share_gen(&mut self) -> u64 {
        self.screen_share_gen += 1;
        self.screen_share_latest_gen
            .store(self.screen_share_gen, Ordering::Release);
        self.screen_share_gen
    }

    /// Stop whatever audio is running and restart it on `new` (falling back to `prev`) off the
    /// event loop, so pings and controls keep being handled while the OS opens the devices. A
    /// switch already in flight owns the hardware; newer devices are applied once it reports back.
    pub(super) fn start_audio_switch(&mut self, new: HuddleAudioConfig, prev: HuddleAudioConfig) {
        if self.audio_switch_in_flight {
            return;
        }
        self.audio_switch_in_flight = true;
        let parked = self.parked_inbound_audio.take();
        let switch = self.media.switch_audio(new.clone(), prev.clone(), parked);
        let done_tx = self.bg_done_tx.clone();
        self.audio_op = Some(tokio::spawn(async move {
            let outcome = switch.await;
            if let Err(err) = done_tx.send(BackgroundDone::AudioSwitch { new, prev, outcome })
                && let BackgroundDone::AudioSwitch {
                    outcome: AudioSwitch::Switched(audio) | AudioSwitch::Reverted { audio, .. },
                    ..
                } = err.0
            {
                M::drop_detached_audio(audio).await;
            }
        }));
    }

    /// Sink that publishes a local capture's preview frames as `tile` straight from the capture
    /// thread; the UI keeps only the latest frame per tile.
    fn preview_sink(&self, tile: VideoTileKey) -> VideoFrameSink {
        let updates = self.updates.clone();
        Arc::new(move |frame| {
            let _ = updates.send(HuddleUpdate::VideoFrame {
                tile: tile.clone(),
                frame,
            });
        })
    }

    /// Start the camera off the event loop; serialized per subsystem so rapid toggles never
    /// overlap hardware opens or drops.
    pub(super) fn start_camera(
        &mut self,
        generation: u64,
        device_index: Option<usize>,
        blur: bool,
        compact: bool,
    ) {
        if self.camera_op.is_some() {
            self.pending_camera = Some(PendingCameraOp::Start {
                generation,
                device_index,
                blur,
                compact,
            });
            return;
        }
        self.launch_camera_start(generation, device_index, blur, compact);
    }

    /// Stop the camera off the event loop, serialized behind any in-flight camera op.
    pub(super) fn stop_camera(&mut self) {
        if self.camera_op.is_some() {
            self.pending_camera = Some(PendingCameraOp::Stop);
            return;
        }
        self.launch_camera_stop();
    }

    fn launch_camera_start(
        &mut self,
        generation: u64,
        device_index: Option<usize>,
        blur: bool,
        compact: bool,
    ) {
        let start = self.media.start_camera(
            device_index,
            blur,
            compact,
            self.outbound_h264_tx.clone(),
            self.preview_sink(VideoTileKey::LocalCamera),
            Arc::clone(&self.perf),
        );
        let done_tx = self.bg_done_tx.clone();
        let latest_gen = Arc::clone(&self.camera_latest_gen);
        self.camera_op = Some(tokio::spawn(async move {
            let result = start.await;
            if latest_gen.load(Ordering::Acquire) != generation {
                if let Ok(camera) = result {
                    M::drop_detached_camera(camera).await;
                }
                let _ = done_tx.send(BackgroundDone::CameraOpFinished);
                return;
            }
            if let Err(err) = done_tx.send(BackgroundDone::CameraStart { generation, result })
                && let BackgroundDone::CameraStart {
                    result: Ok(camera), ..
                } = err.0
            {
                M::drop_detached_camera(camera).await;
            }
        }));
    }

    fn launch_camera_stop(&mut self) {
        let stop = self.media.stop_camera();
        let done_tx = self.bg_done_tx.clone();
        self.camera_op = Some(tokio::spawn(async move {
            stop.await;
            let _ = done_tx.send(BackgroundDone::CameraOpFinished);
        }));
    }

    fn drain_pending_camera(&mut self) {
        if self.camera_op.is_some() {
            return;
        }
        match self.pending_camera.take() {
            Some(PendingCameraOp::Start {
                generation,
                device_index,
                blur,
                compact,
            }) if generation == self.camera_gen => {
                self.launch_camera_start(generation, device_index, blur, compact);
            }
            Some(PendingCameraOp::Stop) => self.launch_camera_stop(),
            _ => {}
        }
    }

    /// Start sharing `source_id` off the event loop (a whole second Chime handshake); serialized
    /// so two `<attendee_id>#content` handshakes can never overlap and self-evict.
    pub(super) fn start_screen_share(
        &mut self,
        generation: u64,
        source_id: String,
        share_audio: bool,
    ) {
        if self.screen_share_op.is_some() {
            self.pending_screen_share = Some(PendingScreenShareOp::Start {
                generation,
                source_id,
                share_audio,
            });
            return;
        }
        self.launch_screen_share_start(generation, source_id, share_audio);
    }

    /// Stop sharing off the event loop, serialized behind any in-flight `#content` op.
    pub(super) fn stop_screen_share(&mut self) {
        if self.screen_share_op.is_some() {
            self.pending_screen_share = Some(PendingScreenShareOp::Stop);
            return;
        }
        self.launch_screen_share_stop();
    }

    fn launch_screen_share_start(&mut self, generation: u64, source_id: String, share_audio: bool) {
        let ended_tx = self.bg_done_tx.clone();
        let on_ended: ContentShareEndedCallback = Box::new(move || {
            let _ = ended_tx.send(BackgroundDone::ScreenShareEnded { generation });
        });
        let start = self.media.start_screen_share(
            self.creds.clone(),
            source_id.clone(),
            share_audio,
            self.preview_sink(VideoTileKey::LocalScreen),
            Arc::clone(&self.perf),
            on_ended,
        );
        let done_tx = self.bg_done_tx.clone();
        let latest_gen = Arc::clone(&self.screen_share_latest_gen);
        self.screen_share_op = Some(tokio::spawn(async move {
            let result = start.await;
            if latest_gen.load(Ordering::Acquire) != generation {
                if let Ok(share) = result {
                    M::stop_detached_screen_share(share).await;
                }
                let _ = done_tx.send(BackgroundDone::ScreenShareOpFinished);
                return;
            }
            if let Err(err) = done_tx.send(BackgroundDone::ScreenShareStart {
                generation,
                source_id,
                result,
            }) && let BackgroundDone::ScreenShareStart {
                result: Ok(share), ..
            } = err.0
            {
                M::stop_detached_screen_share(share).await;
            }
        }));
    }

    fn launch_screen_share_stop(&mut self) {
        let stop = self.media.stop_screen_share();
        let done_tx = self.bg_done_tx.clone();
        self.screen_share_op = Some(tokio::spawn(async move {
            stop.await;
            let _ = done_tx.send(BackgroundDone::ScreenShareOpFinished);
        }));
    }

    fn drain_pending_screen_share(&mut self) {
        if self.screen_share_op.is_some() {
            return;
        }
        match self.pending_screen_share.take() {
            Some(PendingScreenShareOp::Start {
                generation,
                source_id,
                share_audio,
            }) if generation == self.screen_share_gen => {
                self.launch_screen_share_start(generation, source_id, share_audio);
            }
            Some(PendingScreenShareOp::Stop) => self.launch_screen_share_stop(),
            _ => {}
        }
    }
}

/// Apply the outcome of a device operation that ran off the event loop (test shim discarding
/// any renegotiation `LoopExit`).
#[cfg(test)]
pub(super) async fn apply_background_done<R: RtcController, S: SignalSink, M: MediaDevices>(
    done: BackgroundDone<M>,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
) {
    let _ = apply_background_done_with_exit(done, config, snap, peer, signal, state).await;
}

/// Apply the outcome of a device operation that ran off the event loop, returning a [`LoopExit`]
/// if a camera renegotiation `SUBSCRIBE` send fails after the local SDP offer was applied.
pub(super) async fn apply_background_done_with_exit<
    R: RtcController,
    S: SignalSink,
    M: MediaDevices,
>(
    done: BackgroundDone<M>,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
) -> Option<LoopExit> {
    match done {
        BackgroundDone::AudioSwitch { new, prev, outcome } => {
            state.audio_switch_in_flight = false;
            state.audio_op = None;
            // A request that arrived meanwhile has already moved `config` on; it is chained below.
            let superseded = config.input_device != new.input_device
                || config.output_device != new.output_device;
            let audio_running = !matches!(outcome, AudioSwitch::Failed { .. });
            let running = match outcome {
                AudioSwitch::Switched(audio) => {
                    state.media.install_audio(audio);
                    snap.error = None;
                    new
                }
                AudioSwitch::Reverted { audio, err } => {
                    tracing::error!(%err, "failed to switch huddle audio devices; reverted");
                    state.media.install_audio(audio);
                    snap.error = Some(err.to_string());
                    prev
                }
                AudioSwitch::Failed {
                    err,
                    revert_err,
                    inbound,
                } => {
                    tracing::error!(%err, "failed to switch huddle audio devices");
                    if let Some(revert_err) = revert_err {
                        tracing::error!(
                            %revert_err,
                            "failed to revert huddle audio devices; preserving inbound stream for retry"
                        );
                    }
                    state.parked_inbound_audio = inbound;
                    snap.error = Some(err.to_string());
                    prev
                }
            };
            if !superseded {
                config.input_device = running.input_device.clone();
                config.output_device = running.output_device.clone();
            }
            snap.input_device = running.input_device.clone();
            snap.output_device = running.output_device.clone();
            let device_differs = config.input_device != running.input_device
                || config.output_device != running.output_device;
            if superseded && (!audio_running || device_differs) {
                state.start_audio_switch(config.clone(), running);
            }
            let _ = state
                .updates
                .send(HuddleUpdate::State(Box::new(snap.clone())));
        }
        BackgroundDone::CameraStart { generation, result } => {
            state.camera_op = None;
            if generation != state.camera_gen {
                if let Ok(camera) = result {
                    let done_tx = state.bg_done_tx.clone();
                    state.camera_op = Some(tokio::spawn(async move {
                        M::drop_detached_camera(camera).await;
                        let _ = done_tx.send(BackgroundDone::CameraOpFinished);
                    }));
                } else {
                    state.drain_pending_camera();
                }
                return None;
            }
            let mut exit = None;
            match result {
                Ok(camera) => {
                    state.media.install_camera(camera);
                    // Settings changed while the start was in flight win over its start arguments.
                    state.media.set_camera_blur(config.blur_background);
                    state.media.set_camera_compact(snap.sharing);
                    snap.video = true;
                    snap.error = None;
                    exit = send_camera_subscription(config, peer, signal, state, true).await;
                }
                Err(err) => {
                    snap.video = false;
                    snap.error = Some(err.to_string());
                }
            }
            let _ = state
                .updates
                .send(HuddleUpdate::State(Box::new(snap.clone())));
            state.drain_pending_camera();
            return exit;
        }
        BackgroundDone::CameraOpFinished => {
            state.camera_op = None;
            state.drain_pending_camera();
        }
        BackgroundDone::ScreenShareStart {
            generation,
            source_id,
            result,
        } => {
            state.screen_share_op = None;
            if generation != state.screen_share_gen {
                if let Ok(share) = result {
                    let done_tx = state.bg_done_tx.clone();
                    state.screen_share_op = Some(tokio::spawn(async move {
                        M::stop_detached_screen_share(share).await;
                        let _ = done_tx.send(BackgroundDone::ScreenShareOpFinished);
                    }));
                } else {
                    state.drain_pending_screen_share();
                }
                return None;
            }
            match result {
                Ok(share) => {
                    snap.screen_audio_device = M::screen_share_loopback(&share);
                    state.media.install_screen_share(share);
                    snap.sharing = true;
                    snap.share_source_id = Some(source_id.clone());
                    snap.error = None;
                    state.media.set_camera_compact(true);
                    announce_screen_share_capabilities(
                        &state.creds.attendee_id,
                        signal,
                        &source_id,
                    )
                    .await;
                }
                Err(err) => {
                    tracing::error!(
                        source_id = %source_id,
                        %err,
                        "failed to start screen share session"
                    );
                    let was_sharing = snap.sharing;
                    snap.sharing = false;
                    snap.share_source_id = None;
                    snap.screen_audio_device = None;
                    snap.error = Some(err.to_string());
                    if was_sharing {
                        state.media.set_camera_compact(false);
                        if !snap.video {
                            state.perf.clear_tx();
                        }
                        withdraw_screen_share_capabilities(&state.creds.attendee_id, signal).await;
                        let _ = state
                            .updates
                            .send(HuddleUpdate::VideoTileClosed(VideoTileKey::LocalScreen));
                    }
                }
            }
            let _ = state
                .updates
                .send(HuddleUpdate::State(Box::new(snap.clone())));
            state.drain_pending_screen_share();
        }
        BackgroundDone::ScreenShareOpFinished => {
            state.screen_share_op = None;
            state.drain_pending_screen_share();
        }
        BackgroundDone::ScreenShareEnded { generation } => {
            if generation != state.screen_share_gen {
                return None;
            }
            state.bump_screen_share_gen();
            state.stop_screen_share();
            snap.sharing = false;
            snap.share_source_id = None;
            snap.screen_audio_device = None;
            state.media.set_camera_compact(false);
            if !snap.video {
                state.perf.clear_tx();
            }
            withdraw_screen_share_capabilities(&state.creds.attendee_id, signal).await;
            let _ = state
                .updates
                .send(HuddleUpdate::VideoTileClosed(VideoTileKey::LocalScreen));
            let _ = state
                .updates
                .send(HuddleUpdate::State(Box::new(snap.clone())));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::time::Duration;

    use slackless_types::{ChannelId, UserId};
    use tokio::sync::{Notify, mpsc};

    use super::*;
    use crate::audio::AudioSharedState;
    use crate::metrics::HuddlePerfCounters;
    use crate::proto::{SdkPingPongFrame, SdkSignalFrame};
    use crate::session::controls::handle_control;
    use crate::session::io::BoxFuture;
    use crate::session::video_rx::VideoRoutingTable;
    use crate::{HuddleControl, HuddleCredentials, HuddleError};

    #[derive(Default)]
    struct StubSignal;

    impl SignalSink for StubSignal {
        fn send_frame<'a>(
            &'a mut self,
            _frame: &'a SdkSignalFrame,
        ) -> BoxFuture<'a, crate::Result<()>> {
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

    type SwitchCall = (Option<String>, Option<u64>);

    struct ScriptedMedia {
        running_audio: Option<u64>,
        switch_gates: VecDeque<Arc<Notify>>,
        switch_outcomes: VecDeque<AudioSwitch<u64, u64>>,
        switch_calls: Arc<Mutex<Vec<SwitchCall>>>,
        stop_share_gate: Option<Arc<Notify>>,
    }

    impl ScriptedMedia {
        fn new() -> Self {
            Self {
                running_audio: Some(1),
                switch_gates: VecDeque::new(),
                switch_outcomes: VecDeque::new(),
                switch_calls: Arc::new(Mutex::new(Vec::new())),
                stop_share_gate: None,
            }
        }
    }

    impl MediaDevices for ScriptedMedia {
        type InboundAudio = u64;
        type Audio = u64;
        type Camera = ();
        type ScreenShare = ();

        fn stop_audio(&mut self) -> BoxFuture<'static, ()> {
            self.running_audio = None;
            Box::pin(async {})
        }

        fn switch_audio(
            &mut self,
            new: HuddleAudioConfig,
            _prev: HuddleAudioConfig,
            parked: Option<Self::InboundAudio>,
        ) -> BoxFuture<'static, AudioSwitch<Self::Audio, Self::InboundAudio>> {
            self.running_audio = None;
            self.switch_calls
                .lock()
                .expect("switch_calls lock")
                .push((new.input_device, parked));
            let gate = self.switch_gates.pop_front();
            let outcome = self
                .switch_outcomes
                .pop_front()
                .unwrap_or(AudioSwitch::Switched(parked.unwrap_or(1)));
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                outcome
            })
        }

        fn install_audio(&mut self, audio: Self::Audio) {
            self.running_audio = Some(audio);
        }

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
            let gate = self.stop_share_gate.clone();
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.notified().await;
                }
            })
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
        media: ScriptedMedia,
    ) -> (
        SessionRuntime<'a, ScriptedMedia>,
        mpsc::UnboundedReceiver<BackgroundDone<ScriptedMedia>>,
    ) {
        let (outbound_h264_tx, _h264_rx) = mpsc::unbounded_channel();
        let (bg_done_tx, bg_done_rx) = mpsc::unbounded_channel();
        let rt = SessionRuntime {
            creds,
            updates,
            wants_compressed: false,
            self_user: UserId::from("U0SELF"),
            self_content_attendee: "att-self#content".into(),
            media,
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
    async fn superseded_revert_after_failed_audio_switch_chains_restart_instead_of_parking() {
        let creds = test_creds();
        let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
        let gate_b = Arc::new(Notify::new());
        let mut media = ScriptedMedia::new();
        let switch_calls = Arc::clone(&media.switch_calls);
        media.switch_gates.push_back(Arc::clone(&gate_b));
        media.switch_outcomes.push_back(AudioSwitch::Failed {
            err: HuddleError::Audio("device B unavailable".into()),
            revert_err: Some(HuddleError::Audio("transient revert error on A".into())),
            inbound: Some(42),
        });
        media.switch_outcomes.push_back(AudioSwitch::Switched(42));

        let (mut rt, mut bg_rx) = make_runtime(&creds, &upd_tx, media);
        let mut sig = StubSignal;
        let rtc = StubRtc;
        let mut config = HuddleAudioConfig {
            input_device: Some("Mic A".into()),
            output_device: Some("Out A".into()),
            ..Default::default()
        };
        let mut snap = HuddleSessionSnapshot {
            input_device: config.input_device.clone(),
            output_device: config.output_device.clone(),
            ..Default::default()
        };

        // 1. Start switching A -> B (blocked on gate_b).
        handle_control(
            Some(HuddleControl::SetAudioDevices {
                input: Some("Mic B".into()),
                output: Some("Out A".into()),
            }),
            &mut config,
            &mut snap,
            &rtc,
            &mut sig,
            &mut rt,
        )
        .await;
        assert!(rt.audio_switch_in_flight);

        // 2. While A -> B is in flight, user switches back B -> A.
        handle_control(
            Some(HuddleControl::SetAudioDevices {
                input: Some("Mic A".into()),
                output: Some("Out A".into()),
            }),
            &mut config,
            &mut snap,
            &rtc,
            &mut sig,
            &mut rt,
        )
        .await;
        assert_eq!(config.input_device.as_deref(), Some("Mic A"));
        assert!(rt.audio_switch_in_flight);

        // 3. First switch fails with parked inbound audio (`Some(42)`). Even though `config`
        //    matches `prev` ("Mic A"), audio is NOT running so the superseded request MUST chain!
        gate_b.notify_one();
        let done1 = tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("timed out waiting for first AudioSwitch")
            .expect("bg_done_tx closed");
        let exit1 =
            apply_background_done_with_exit(done1, &mut config, &mut snap, &rtc, &mut sig, &mut rt)
                .await;
        assert!(exit1.is_none());
        assert!(
            rt.audio_switch_in_flight,
            "superseded revert to Mic A after AudioSwitch::Failed must chain a restart"
        );
        assert!(
            rt.parked_inbound_audio.is_none(),
            "parked inbound audio must be handed to the chained restart"
        );

        // 4. Chained restart succeeds and restores audio on Mic A.
        let done2 = tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
            .await
            .expect("timed out waiting for chained AudioSwitch")
            .expect("bg_done_tx closed");
        let exit2 =
            apply_background_done_with_exit(done2, &mut config, &mut snap, &rtc, &mut sig, &mut rt)
                .await;
        assert!(exit2.is_none());
        assert!(!rt.audio_switch_in_flight);
        assert_eq!(rt.media.running_audio, Some(42));
        assert_eq!(snap.input_device.as_deref(), Some("Mic A"));
        assert!(snap.error.is_none());
        assert_eq!(
            *switch_calls.lock().expect("switch_calls lock"),
            vec![
                (Some("Mic B".to_owned()), None),
                (Some("Mic A".to_owned()), Some(42)),
            ]
        );
    }

    #[tokio::test]
    async fn screen_share_ended_stops_share_off_loop_without_blocking() {
        let creds = test_creds();
        let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
        let stop_gate = Arc::new(Notify::new());
        let mut media = ScriptedMedia::new();
        media.stop_share_gate = Some(Arc::clone(&stop_gate));
        let (mut rt, mut bg_rx) = make_runtime(&creds, &upd_tx, media);
        let mut sig = StubSignal;
        let rtc = StubRtc;
        let mut config = HuddleAudioConfig::default();
        let mut snap = HuddleSessionSnapshot {
            sharing: true,
            share_source_id: Some("monitor:1".into()),
            ..Default::default()
        };
        let active_gen = rt.bump_screen_share_gen();

        // If ScreenShareEnded awaited `stop_screen_share` inline, this would time out because
        // `stop_gate` has not been notified yet.
        let exit = tokio::time::timeout(
            Duration::from_secs(1),
            apply_background_done_with_exit(
                BackgroundDone::ScreenShareEnded {
                    generation: active_gen,
                },
                &mut config,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
            ),
        )
        .await
        .expect("ScreenShareEnded must stop screen share off-loop without blocking");
        assert!(exit.is_none());
        assert!(!snap.sharing);
        assert!(rt.screen_share_op.is_some());

        stop_gate.notify_one();
        let finished = tokio::time::timeout(Duration::from_secs(1), bg_rx.recv())
            .await
            .expect("timed out waiting for ScreenShareOpFinished")
            .expect("bg_done_tx closed");
        assert!(matches!(finished, BackgroundDone::ScreenShareOpFinished));
    }
}
