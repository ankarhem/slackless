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

/// Apply the outcome of a device operation that ran off the event loop.
pub(super) async fn apply_background_done<R: RtcController, S: SignalSink, M: MediaDevices>(
    done: BackgroundDone<M>,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
) {
    match done {
        BackgroundDone::AudioSwitch { new, prev, outcome } => {
            state.audio_switch_in_flight = false;
            state.audio_op = None;
            // A request that arrived meanwhile has already moved `config` on; it is chained below.
            let superseded = config.input_device != new.input_device
                || config.output_device != new.output_device;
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
            if config.input_device != running.input_device
                || config.output_device != running.output_device
            {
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
                return;
            }
            match result {
                Ok(camera) => {
                    state.media.install_camera(camera);
                    // Settings changed while the start was in flight win over its start arguments.
                    state.media.set_camera_blur(config.blur_background);
                    state.media.set_camera_compact(snap.sharing);
                    snap.video = true;
                    snap.error = None;
                    send_camera_subscription(config, peer, signal, state, true).await;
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
                return;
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
                return;
            }
            state.bump_screen_share_gen();
            state.media.stop_screen_share().await;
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
}
