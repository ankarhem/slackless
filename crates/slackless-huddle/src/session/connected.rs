use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slackless_types::UserId;
use tokio::sync::mpsc;
use webrtc::peer_connection::RTCPeerConnectionState;

use super::background::apply_background_done_with_exit;
use super::controls::handle_control;
use super::handshake::perform_handshake_with_cleanup;
use super::io::{
    LiveSessionFactory, OpusTrackOut, RtcSession, SessionFactory, SignalSession, SignalSink,
    VideoTrackOut,
};
use super::media::{
    AudioSwitch, BackgroundDone, LiveMediaDevices, MediaDevices, PendingCameraOp,
    PendingScreenShareOp,
};
use super::signaling_handlers::{
    SUBSCRIBE_IN_FLIGHT_TIMEOUT, apply_audio_stream_info, apply_index_frame,
    content_share_source_type, handle_signal_frame,
};
use super::supervisor::{LoopExit, classify_handshake_err, classify_signal_close, now_secs};
use super::video_rx::{VideoDecoderThreadArgs, VideoRoutingTable, spawn_video_decoder_thread};
use crate::audio::AudioSharedState;
use crate::metrics::{HuddlePerfCounters, ProcessResourceSampler};
use crate::peer_message::{
    SLACK_DATA_CHANNEL_TOPIC, build_capabilities_message, build_content_share_details_message,
};
use crate::rtc::{InboundVideoPacket, VideoSenderFeedback};
use crate::signaling::{
    RemoteVideoSource, build_client_metric_frame, build_data_message_frame, parse_external_user_id,
};
use crate::video::VideoTileKey;
use crate::{
    HuddleAudioConfig, HuddleAudioLevels, HuddleControl, HuddleCredentials, HuddleError,
    HuddlePhase, HuddleSessionSnapshot, HuddleUpdate,
};

pub(super) struct SessionRuntime<'a, M: MediaDevices = LiveMediaDevices> {
    pub(super) creds: &'a HuddleCredentials,
    pub(super) updates: &'a mpsc::UnboundedSender<HuddleUpdate>,
    pub(super) wants_compressed: bool,
    pub(super) self_user: UserId,
    pub(super) self_content_attendee: String,
    pub(super) media: M,
    /// Preserved inbound audio stream if an audio hot-swap fails to restart both the new and
    /// previous devices, so a subsequent `SetAudioDevices` can recover session audio cleanly.
    pub(super) parked_inbound_audio: Option<M::InboundAudio>,
    /// An audio device switch owns the audio hardware until its result lands on `bg_done_tx`;
    /// `SetAudioDevices` arriving meanwhile only updates the config and is chained afterwards.
    pub(super) audio_switch_in_flight: bool,
    /// In-flight background audio switch task (awaited on teardown so hardware drops cleanly).
    pub(super) audio_op: Option<tokio::task::JoinHandle<()>>,
    /// Generation of the latest camera request; results of older starts are dropped on arrival.
    pub(super) camera_gen: u64,
    /// Shared latest camera generation so superseded in-flight ops drop hardware before exiting.
    pub(super) camera_latest_gen: Arc<AtomicU64>,
    /// In-flight background camera start/stop task (serialized per subsystem, awaited on teardown).
    pub(super) camera_op: Option<tokio::task::JoinHandle<()>>,
    /// Latest camera request queued while `camera_op` is still in flight.
    pub(super) pending_camera: Option<PendingCameraOp>,
    /// Generation of the latest screen-share request; see `camera_gen`.
    pub(super) screen_share_gen: u64,
    /// Shared latest screen-share generation so superseded ops stop `#content` before exiting.
    pub(super) screen_share_latest_gen: Arc<AtomicU64>,
    /// In-flight background `#content` start/stop task (prevents concurrent `#content` handshakes).
    pub(super) screen_share_op: Option<tokio::task::JoinHandle<()>>,
    /// Latest screen-share request queued while `screen_share_op` is still in flight.
    pub(super) pending_screen_share: Option<PendingScreenShareOp>,
    pub(super) shared: AudioSharedState,
    pub(super) remote_sources: Vec<(String, RemoteVideoSource)>,
    pub(super) active_remote_tiles: HashSet<VideoTileKey>,
    pub(super) stream_users: HashMap<u32, UserId>,
    pub(super) attendee_to_user: HashMap<String, UserId>,
    pub(super) muted_peers: HashSet<UserId>,
    pub(super) remote_speakers: Vec<(UserId, f32)>,
    pub(super) ssrc_to_stream_id: HashMap<u32, u32>,
    pub(super) last_sdp_answer: Option<String>,
    /// Timestamp when an unacknowledged renegotiation `SUBSCRIBE` was sent (prevents SDP glare).
    pub(super) subscribe_in_flight: Option<tokio::time::Instant>,
    /// Set when an `INDEX` or remote video change arrives while another `SUBSCRIBE` awaits its ACK.
    pub(super) pending_resubscribe: bool,
    /// Set when a local camera change (toggle or `SetAudioOnly(true)` with active camera) arrives
    /// while another `SUBSCRIBE` awaits its ACK.
    pub(super) pending_camera_resubscribe: bool,
    /// Most recent `SdkIndexFrame` received from Chime (retained across `audio_only` toggles).
    pub(super) last_index: Option<crate::proto::SdkIndexFrame>,
    pub(super) vdec_routing: Arc<Mutex<VideoRoutingTable>>,
    pub(super) vdec_audio_only: Arc<AtomicBool>,
    pub(super) vdec_clear: Arc<AtomicBool>,
    /// Set at teardown so decoder workers drop their backlog instead of decoding it.
    pub(super) vdec_shutdown: Arc<AtomicBool>,
    pub(super) perf: Arc<HuddlePerfCounters>,
    pub(super) outbound_h264_tx: mpsc::UnboundedSender<Vec<u8>>,
    pub(super) bg_done_tx: mpsc::UnboundedSender<BackgroundDone<M>>,
}

/// Announce desktop draw capability + content source details on official `"data-channel"`
/// (`desktop:screen` / `desktop:window` is required by Official Slack to enable remote drawing).
pub(super) async fn announce_screen_share_capabilities<S: SignalSink>(
    attendee_id: &str,
    signal: &mut S,
    src_id: &str,
) {
    let cap_bytes = build_capabilities_message(attendee_id, true);
    if let Err(err) = signal
        .send_frame(&build_data_message_frame(
            SLACK_DATA_CHANNEL_TOPIC,
            cap_bytes,
            300_000,
        ))
        .await
    {
        tracing::warn!(%err, "failed to announce screen share draw capabilities");
    }
    let det_bytes =
        build_content_share_details_message(attendee_id, content_share_source_type(src_id));
    if let Err(err) = signal
        .send_frame(&build_data_message_frame(
            SLACK_DATA_CHANNEL_TOPIC,
            det_bytes,
            300_000,
        ))
        .await
    {
        tracing::warn!(%err, "failed to announce screen share source details");
    }
}

/// Withdraw desktop draw capability on official `"data-channel"` when screen sharing ends.
pub(super) async fn withdraw_screen_share_capabilities<S: SignalSink>(
    attendee_id: &str,
    signal: &mut S,
) {
    let cap_bytes = build_capabilities_message(attendee_id, false);
    let frame = build_data_message_frame(SLACK_DATA_CHANNEL_TOPIC, cap_bytes, 30_000);
    if let Err(err) = signal.send_frame(&frame).await {
        tracing::warn!(%err, "failed to withdraw screen share capabilities");
    }
}

/// Log a recurring per-packet outbound track write failure at most once per 5 s.
#[derive(Default)]
struct WriteWarn(Option<Instant>);

impl WriteWarn {
    fn log(&mut self, err: &HuddleError, track: &'static str) {
        if self.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            self.0 = Some(Instant::now());
            tracing::warn!(%err, track, "outbound track write failed");
        }
    }
}

impl<M: MediaDevices> SessionRuntime<'_, M> {
    /// Stop any active ambient jukebox player and optionally start a new track.
    pub(super) fn set_jukebox_player(
        &mut self,
        output_device: Option<String>,
        song_key: Option<&str>,
    ) {
        self.media.set_jukebox(output_device, song_key);
    }
}

fn finalize_signal_exit(exit: LoopExit, ever_connected: bool, is_reconnect: bool) -> LoopExit {
    match exit {
        LoopExit::Reconnect { err, .. } => {
            if ever_connected || is_reconnect {
                LoopExit::Reconnect {
                    err,
                    was_connected: ever_connected,
                }
            } else {
                LoopExit::Fatal(err)
            }
        }
        other => other,
    }
}

pub(super) async fn run_connected_loop(
    creds: &HuddleCredentials,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    ctrl_rx: &mut mpsc::UnboundedReceiver<HuddleControl>,
    pending_controls: &mut VecDeque<HuddleControl>,
    updates: &mpsc::UnboundedSender<HuddleUpdate>,
    is_reconnect: bool,
) -> LoopExit {
    let mut factory = LiveSessionFactory;
    run_connected_loop_with(
        &mut factory,
        creds,
        config,
        snap,
        ctrl_rx,
        pending_controls,
        updates,
        is_reconnect,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_connected_loop_with<F: SessionFactory>(
    factory: &mut F,
    creds: &HuddleCredentials,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    ctrl_rx: &mut mpsc::UnboundedReceiver<HuddleControl>,
    pending_controls: &mut VecDeque<HuddleControl>,
    updates: &mpsc::UnboundedSender<HuddleUpdate>,
    is_reconnect: bool,
) -> LoopExit {
    // Allow `HuddleControl::Leave` to cancel an in-flight handshake immediately instead of
    // waiting up to 10-20s for signaling/TURN timeouts; non-Leave controls are queued for once
    // connected.
    let (cleanup_tx, mut cleanup_rx) = mpsc::unbounded_channel::<tokio::task::JoinHandle<()>>();
    let hs = {
        let handshake = perform_handshake_with_cleanup(
            factory,
            creds,
            config,
            snap,
            is_reconnect,
            Some(cleanup_tx),
        );
        tokio::pin!(handshake);
        loop {
            tokio::select! {
                res = &mut handshake => {
                    match res {
                        Ok(hs) => break Some(hs),
                        Err(exit) => return exit,
                    }
                }
                ctrl = ctrl_rx.recv() => {
                    match ctrl {
                        Some(HuddleControl::Leave) | None => break None,
                        Some(other) => pending_controls.push_back(other),
                    }
                }
            }
        }
    };
    let Some(hs) = hs else {
        // `handshake` was just dropped above; wait briefly for any drop-guard teardown tasks
        // (`signal.send_leave_and_close`, `peer.close`, `audio.stop_audio`) so cancelling
        // mid-handshake never leaves a ghost attendee, leaked WebRTC peer, or open audio device.
        let _ = tokio::time::timeout(Duration::from_millis(800), async {
            let mut handles = Vec::new();
            while let Some(handle) = cleanup_rx.recv().await {
                handles.push(handle);
            }
            futures_util::future::join_all(handles).await;
        })
        .await;
        return LoopExit::LeftCleanly;
    };

    let mut signal = hs.signal;
    let peer = hs.peer;
    let mut outbound_opus_rx = hs.outbound_opus_rx;
    let inbound_video_rx = hs.inbound_video_rx;
    let mut outbound_h264_rx = hs.outbound_h264_rx;
    let mut pc_state_rx = hs.pc_state_rx;
    let mut keyframe_req_rx = hs.keyframe_req_rx;
    let mut codec_rx = hs.codec_rx;
    let mut cam_fb_rx = hs.cam_fb_rx;
    let mut pending_index = hs.pending_index;
    let mut pending_audio_info = hs.pending_audio_info;

    let perf = Arc::new(HuddlePerfCounters::default());
    let mut res_sampler = ProcessResourceSampler::new();
    let vdec_audio_only = Arc::new(AtomicBool::new(snap.audio_only));
    let vdec_clear = Arc::new(AtomicBool::new(false));
    let vdec_shutdown = Arc::new(AtomicBool::new(false));
    let vdec_routing = Arc::new(Mutex::new(VideoRoutingTable {
        ssrc_to_stream_id: hs.ssrc_to_stream_id.clone(),
        remote_sources: Vec::new(),
    }));
    let (vdec_tx, vdec_rx) = std::sync::mpsc::channel::<Option<InboundVideoPacket>>();
    let vdec_tx_fwd = vdec_tx.clone();
    let vdec_fwd = tokio::spawn(async move {
        let mut rx = inbound_video_rx;
        while let Some(pkt) = rx.recv().await {
            if vdec_tx_fwd.send(Some(pkt)).is_err() {
                break;
            }
        }
    });
    let vdec_handle = spawn_video_decoder_thread(VideoDecoderThreadArgs {
        inbound_video_rx: vdec_rx,
        audio_only: Arc::clone(&vdec_audio_only),
        clear_decoders: Arc::clone(&vdec_clear),
        shutdown: Arc::clone(&vdec_shutdown),
        idle_timeout: super::video_rx::TRACK_IDLE_TIMEOUT,
        routing: Arc::clone(&vdec_routing),
        perf: Arc::clone(&perf),
        updates: updates.clone(),
        keyframe_req_tx: hs.keyframe_req_tx,
        codec_tx: hs.codec_tx,
    });

    let mut ever_connected = peer.connection_state() == RTCPeerConnectionState::Connected;
    if ever_connected {
        snap.phase = HuddlePhase::Connected;
        if !is_reconnect || snap.started_at_secs == 0 {
            snap.started_at_secs = now_secs();
        }
        let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
    }
    let connect_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut disconnected_deadline: Option<tokio::time::Instant> = None;

    // A slow control or signaling arm must never hold back 20 ms audio, so Opus packets are
    // written by their own task like camera video.
    let opus_tx_task = {
        let opus_sender = peer.opus_sender();
        tokio::spawn(async move {
            let mut write_warn = WriteWarn::default();
            while let Some(opus_pkt) = outbound_opus_rx.recv().await {
                if let Err(err) = opus_sender.write_opus_frame(opus_pkt).await {
                    write_warn.log(&err, "opus");
                }
            }
        })
    };

    let mut metric_tick = tokio::time::interval(Duration::from_secs(1));
    metric_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut perf_tick = tokio::time::interval(Duration::from_secs(5));
    perf_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut level_tick = tokio::time::interval(Duration::from_millis(120));
    level_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let self_user =
        parse_external_user_id(&creds.external_user_id).unwrap_or_else(|| UserId::from("U0SELF"));
    let self_content_attendee = format!("{}#content", creds.attendee_id);

    if let Ok(mut su) = hs.shared.self_user.lock() {
        *su = self_user.clone();
    }
    if config.transcription_provider.is_local()
        && let Some(tap) = crate::transcribe::LocalTranscriber::try_start(
            config.transcription_provider,
            updates.clone(),
        )
        && let Ok(mut guard) = hs.shared.transcribe_tap.lock()
    {
        tracing::info!(
            provider = ?config.transcription_provider,
            "local multilingual transcriber active for huddle"
        );
        *guard = Some(Arc::new(tap));
    }

    let (bg_done_tx, mut bg_done_rx) = mpsc::unbounded_channel::<BackgroundDone<F::Media>>();
    let mut state = SessionRuntime {
        creds,
        updates,
        wants_compressed: hs.wants_compressed,
        self_user,
        self_content_attendee,
        media: hs.media,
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
        shared: hs.shared,
        remote_sources: Vec::new(),
        active_remote_tiles: HashSet::new(),
        stream_users: HashMap::new(),
        attendee_to_user: HashMap::new(),
        muted_peers: HashSet::new(),
        remote_speakers: Vec::new(),
        ssrc_to_stream_id: hs.ssrc_to_stream_id,
        last_sdp_answer: hs.last_sdp_answer,
        subscribe_in_flight: None,
        pending_resubscribe: false,
        pending_camera_resubscribe: false,
        last_index: None,
        vdec_routing,
        vdec_audio_only,
        vdec_clear,
        vdec_shutdown,
        perf,
        outbound_h264_tx: hs.outbound_h264_tx,
        bg_done_tx,
    };

    // Apply any AUDIO_STREAM_ID_INFO and INDEX frames captured during the initial handshake.
    let mut exit_reason: Option<LoopExit> = None;
    for info in pending_audio_info.drain(..) {
        let _ = apply_audio_stream_info(info, &mut state);
    }
    if let Some(index) = pending_index.take()
        && let Some(exit) =
            apply_index_frame(&index, config, snap, &peer, &mut signal, &mut state).await
    {
        exit_reason = Some(finalize_signal_exit(exit, ever_connected, is_reconnect));
    }

    let video_tx_task = {
        let video_sender = peer.video_sender();
        let cam_fb_tx = hs.cam_fb_tx;
        tokio::spawn(async move {
            let mut write_warn = WriteWarn::default();
            while let Some(h264_frame) = outbound_h264_rx.recv().await {
                let (h264_frame, dropped, needs_keyframe) = crate::video::trim_h264_backlog(
                    h264_frame,
                    &mut outbound_h264_rx,
                    crate::video::MAX_H264_EGRESS_BACKLOG,
                );
                if dropped > 0 {
                    tracing::warn!(
                        dropped,
                        needs_keyframe,
                        "camera H.264 egress backlog trimmed"
                    );
                    if needs_keyframe {
                        let _ = cam_fb_tx.send(VideoSenderFeedback::ForceKeyframe);
                    }
                }
                if let Err(err) = video_sender
                    .write_h264_frame(h264_frame, Duration::from_millis(42))
                    .await
                {
                    write_warn.log(&err, "camera video");
                }
            }
        })
    };

    let mut last_levels_rms_bucket: u8 = 0;
    let mut last_audio_rx = crate::audio::AudioRxSnapshot::default();
    let mut last_levels_speakers: Vec<(UserId, f32)> = Vec::new();
    let mut last_levels_muted: Vec<UserId> = Vec::new();

    while exit_reason.is_none() {
        let connect_timeout = async {
            if ever_connected {
                std::future::pending::<()>().await;
            } else {
                tokio::time::sleep_until(connect_deadline).await;
            }
        };
        let disconnect_watchdog = async {
            if let Some(deadline) = disconnected_deadline {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let subscribe_deadline = state
            .subscribe_in_flight
            .map(|started| started + SUBSCRIBE_IN_FLIGHT_TIMEOUT);
        let subscribe_watchdog = async {
            if let Some(deadline) = subscribe_deadline {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = connect_timeout => {
                exit_reason = Some(classify_handshake_err(HuddleError::UdpBlocked, is_reconnect));
            }
            _ = disconnect_watchdog => {
                tracing::warn!("RTCPeerConnection remained Disconnected past watchdog; reconnecting");
                exit_reason = Some(LoopExit::Reconnect {
                    err: HuddleError::Signaling("ICE disconnected timeout".to_owned()),
                    was_connected: ever_connected,
                });
            }
            _ = subscribe_watchdog => {
                tracing::warn!(
                    timeout_secs = SUBSCRIBE_IN_FLIGHT_TIMEOUT.as_secs(),
                    "renegotiation SUBSCRIBE_ACK timed out; reconnecting"
                );
                exit_reason = Some(LoopExit::Reconnect {
                    err: HuddleError::Signaling(
                        "renegotiation SUBSCRIBE_ACK timed out".to_owned(),
                    ),
                    was_connected: ever_connected,
                });
            }
            Some(fb) = cam_fb_rx.recv() => {
                match fb {
                    VideoSenderFeedback::ForceKeyframe => state.media.force_camera_keyframe(),
                    VideoSenderFeedback::TargetBitrateBps(bps) => {
                        state.media.set_camera_target_bitrate(bps.clamp(350_000, 1_500_000));
                    }
                }
            }
            Some(ssrc) = keyframe_req_rx.recv() => {
                peer.request_keyframe(ssrc).await;
            }
            Some(codec) = codec_rx.recv() => {
                if snap.active_video_codec.as_deref() != Some(codec.as_str()) {
                    snap.active_video_codec = Some(codec);
                    let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
                }
            }
            Some(pc_state) = pc_state_rx.recv() => {
                tracing::info!(state = ?pc_state, "huddle RTCPeerConnection state changed");
                match pc_state {
                    RTCPeerConnectionState::Connected => {
                        disconnected_deadline = None;
                        if !ever_connected {
                            ever_connected = true;
                            if !is_reconnect || snap.started_at_secs == 0 {
                                snap.started_at_secs = now_secs();
                            }
                        }
                        if snap.phase != HuddlePhase::Connected {
                            snap.phase = HuddlePhase::Connected;
                            snap.packets_sent = peer.total_packets_sent();
                            snap.packets_received = peer.total_packets_received();
                            let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
                        }
                    }
                    RTCPeerConnectionState::Disconnected => {
                        if disconnected_deadline.is_none() {
                            disconnected_deadline =
                                Some(tokio::time::Instant::now() + Duration::from_secs(10));
                        }
                        snap.phase = HuddlePhase::Reconnecting;
                        let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
                    }
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        exit_reason = Some(if ever_connected || is_reconnect {
                            LoopExit::Reconnect {
                                err: HuddleError::UdpBlocked,
                                was_connected: ever_connected,
                            }
                        } else {
                            LoopExit::Fatal(HuddleError::UdpBlocked)
                        });
                    }
                    _ => {}
                }
            }
            Some(done) = bg_done_rx.recv() => {
                if let Some(exit) = apply_background_done_with_exit(
                    done,
                    config,
                    snap,
                    &peer,
                    &mut signal,
                    &mut state,
                )
                .await
                {
                    exit_reason = Some(finalize_signal_exit(exit, ever_connected, is_reconnect));
                }
            }
            frame_res = signal.next_frame() => {
                match frame_res {
                    Ok(Some(frame)) => {
                        if let Some(exit) = handle_signal_frame(
                            frame,
                            config,
                            snap,
                            &peer,
                            &mut signal,
                            &mut state,
                            ever_connected,
                        )
                        .await
                        {
                            exit_reason = Some(exit);
                        }
                    }
                    Ok(None) => {
                        exit_reason = Some(classify_signal_close(ever_connected, is_reconnect));
                    }
                    Err(e) => {
                        exit_reason = Some(if ever_connected || is_reconnect {
                            LoopExit::Reconnect {
                                err: e,
                                was_connected: ever_connected,
                            }
                        } else {
                            LoopExit::Fatal(e)
                        });
                    }
                }
            }
            _ = metric_tick.tick() => {
                let stats = peer.take_metrics_snapshot(state.shared.local_rms());
                if let Err(err) = signal.send_frame(&build_client_metric_frame(stats)).await {
                    tracing::warn!(%err, "failed to send CLIENT_METRIC; reconnecting");
                    exit_reason = Some(if ever_connected || is_reconnect {
                        LoopExit::Reconnect {
                            err,
                            was_connected: ever_connected,
                        }
                    } else {
                        LoopExit::Fatal(err)
                    });
                    continue;
                }
                let tx_pkts = peer.total_packets_sent();
                let rx_pkts = peer.total_packets_received();
                let tx_bytes = peer.total_bytes_sent();
                let rx_bytes = peer.total_bytes_received();
                if snap.packets_sent != tx_pkts
                    || snap.packets_received != rx_pkts
                    || snap.bytes_sent != tx_bytes
                    || snap.bytes_received != rx_bytes
                {
                    snap.packets_sent = tx_pkts;
                    snap.packets_received = rx_pkts;
                    snap.bytes_sent = tx_bytes;
                    snap.bytes_received = rx_bytes;
                    let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
                }
            }
            _ = perf_tick.tick() => {
                let (dt, cpu_tenths, rss_mb) = res_sampler.sample();
                let perf_snap = state.perf.sample(dt, cpu_tenths, rss_mb);
                // Remote audio over this window: a healthy call conceals ~0% and sits near its
                // target delay; padding packets are skipped, never concealed.
                let audio_now = state.shared.rx_stats.lock().map(|s| *s).unwrap_or(last_audio_rx);
                let audio = audio_now.since(&last_audio_rx);
                last_audio_rx = audio_now;
                tracing::info!(
                    cpu_pct = format_args!("{}.{}", perf_snap.cpu_tenths_pct / 10, perf_snap.cpu_tenths_pct % 10),
                    rss_mb = perf_snap.rss_mb,
                    tx_backend = perf_snap.tx_backend.as_deref().unwrap_or("none"),
                    tx_res = perf_snap.tx_resolution.as_deref().unwrap_or("-"),
                    tx_fps = format_args!("{}.{}", perf_snap.tx_fps_tenths / 10, perf_snap.tx_fps_tenths % 10),
                    tx_enc_ms = format_args!("{:.2}", perf_snap.tx_encode_us as f64 / 1000.0),
                    tx_kbps = perf_snap.tx_kbps,
                    rx_backend = perf_snap.rx_backend.as_deref().unwrap_or("none"),
                    rx_res = perf_snap.rx_resolution.as_deref().unwrap_or("-"),
                    rx_fps = format_args!("{}.{}", perf_snap.rx_fps_tenths / 10, perf_snap.rx_fps_tenths % 10),
                    rx_dec_ms = format_args!("{:.2}", perf_snap.rx_decode_us as f64 / 1000.0),
                    rx_kbps = perf_snap.rx_kbps,
                    rx_decoders = perf_snap.rx_decoders,
                    rx_seq_gaps = perf_snap.rx_seq_gaps,
                    rx_loss_pct = format_args!("{:.1}", perf_snap.rx_loss_pct),
                    audio_rx_pkts = audio.packets,
                    audio_rx_padding = audio.padding,
                    audio_rx_errors = audio.errors,
                    audio_conceal_pct = format_args!("{:.1}", audio.pct_of_played(audio.audible_concealed_samples())),
                    audio_silence_pct = format_args!("{:.1}", audio.pct_of_played(audio.silent_concealed_samples)),
                    audio_accel_pct = format_args!("{:.2}", audio.pct_of_played(audio.accelerated_samples)),
                    audio_decel_pct = format_args!("{:.2}", audio.pct_of_played(audio.decelerated_samples)),
                    audio_delay_ms = audio.current_delay_ms,
                    audio_target_ms = audio.target_delay_ms,
                    audio_underruns = audio.underruns,
                    audio_streams = audio.streams,
                    degraded = perf_snap.is_degraded(),
                    "huddle perf"
                );
                if snap.perf != perf_snap {
                    snap.perf = perf_snap;
                    let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
                }
            }
            _ = level_tick.tick() => {
                // Skip emitting 8.3 Hz audio-level UI updates during silence when neither local
                // RMS bucket nor remote speakers/muted peers changed.
                let local_rms = state.shared.local_rms();
                let rms_bucket = if local_rms < 0.005 {
                    0
                } else {
                    ((local_rms * 32.0).round() as u8).clamp(1, 32)
                };
                let mut cur_muted: Vec<UserId> = state.muted_peers.iter().cloned().collect();
                cur_muted.sort();
                if rms_bucket != last_levels_rms_bucket
                    || state.remote_speakers != last_levels_speakers
                    || cur_muted != last_levels_muted
                {
                    last_levels_rms_bucket = rms_bucket;
                    last_levels_speakers = state.remote_speakers.clone();
                    last_levels_muted = cur_muted.clone();
                    if let Ok(mut active) = state.shared.active_remote_speaker.lock() {
                        *active = state
                            .remote_speakers
                            .iter()
                            .filter(|(u, _)| *u != state.self_user)
                            .max_by(|a, b| a.1.total_cmp(&b.1))
                            .map(|(u, _)| u.clone());
                    }
                    let _ = updates.send(HuddleUpdate::AudioLevels(HuddleAudioLevels {
                        local_rms: if rms_bucket == 0 { 0.0 } else { local_rms },
                        active_speakers: state.remote_speakers.clone(),
                        muted_peers: cur_muted,
                    }));
                }
            }
            ctrl = async {
                if let Some(c) = pending_controls.pop_front() {
                    Some(c)
                } else {
                    ctrl_rx.recv().await
                }
            } => {
                if let Some(exit) =
                    handle_control(ctrl, config, snap, &peer, &mut signal, &mut state).await
                {
                    exit_reason = Some(finalize_signal_exit(exit, ever_connected, is_reconnect));
                }
            }
        }
    }

    // 7. Clean teardown: stop captures, content share, music, send Chime LEAVE, close peer & WS.
    tracing::info!("tearing down huddle session cleanly");
    state.pending_camera = None;
    state.pending_screen_share = None;
    state.camera_latest_gen.fetch_add(1, Ordering::Release);
    state
        .screen_share_latest_gen
        .fetch_add(1, Ordering::Release);
    bg_done_rx.close();
    let mut drain_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    while let Ok(done) = bg_done_rx.try_recv() {
        match done {
            BackgroundDone::AudioSwitch {
                outcome: AudioSwitch::Switched(audio) | AudioSwitch::Reverted { audio, .. },
                ..
            } => drain_tasks.push(tokio::spawn(
                <F::Media as MediaDevices>::drop_detached_audio(audio),
            )),
            BackgroundDone::CameraStart {
                result: Ok(camera), ..
            } => drain_tasks.push(tokio::spawn(
                <F::Media as MediaDevices>::drop_detached_camera(camera),
            )),
            BackgroundDone::ScreenShareStart {
                result: Ok(share), ..
            } => drain_tasks.push(tokio::spawn(
                <F::Media as MediaDevices>::stop_detached_screen_share(share),
            )),
            _ => {}
        }
    }
    let camera_stop = state.media.stop_camera();
    let share_stop = state.media.stop_screen_share();
    tokio::join!(camera_stop, share_stop);
    state.media.set_jukebox(None, None);
    if snap.video {
        snap.video = false;
        let _ = updates.send(HuddleUpdate::VideoTileClosed(VideoTileKey::LocalCamera));
    }
    if snap.sharing {
        snap.sharing = false;
        snap.share_source_id = None;
        snap.screen_audio_device = None;
        let _ = updates.send(HuddleUpdate::VideoTileClosed(VideoTileKey::LocalScreen));
    }
    snap.jukebox_song = None;
    for tile in state.active_remote_tiles.drain() {
        let _ = updates.send(HuddleUpdate::VideoTileClosed(tile));
    }
    snap.packets_sent = peer.total_packets_sent();
    snap.packets_received = peer.total_packets_received();
    if matches!(exit_reason, Some(LoopExit::Reconnect { .. })) {
        // Reconnecting: close the socket without sending Chime `LEAVE` so our session can
        // immediately rejoin cleanly without evicting our attendee state.
        signal.close().await;
    } else {
        snap.phase = HuddlePhase::Leaving;
        let _ = updates.send(HuddleUpdate::State(Box::new(snap.clone())));
        signal
            .send_leave_and_close(Duration::from_millis(800))
            .await;
    }
    state.media.stop_audio().await;
    let audio_op = state.audio_op.take();
    let camera_op = state.camera_op.take();
    let screen_share_op = state.screen_share_op.take();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            async {
                if let Some(handle) = audio_op {
                    let _ = handle.await;
                }
            },
            async {
                if let Some(handle) = camera_op {
                    let _ = handle.await;
                }
            },
            async {
                if let Some(handle) = screen_share_op {
                    let _ = handle.await;
                }
            },
            async {
                for handle in drain_tasks {
                    let _ = handle.await;
                }
            },
        );
    })
    .await;
    opus_tx_task.abort();
    video_tx_task.abort();
    // Workers exit without decoding their backlog and the dispatcher drops its queue instead of
    // routing it, so the join is short; it still blocks, so it runs on the blocking pool.
    state.vdec_shutdown.store(true, Ordering::Relaxed);
    vdec_fwd.abort();
    let _ = vdec_tx.send(None);
    peer.close().await;
    drop(peer);
    if let Some(handle) = vdec_handle {
        let _ = tokio::task::spawn_blocking(move || handle.join()).await;
    }
    let transcriber = state
        .shared
        .transcribe_tap
        .lock()
        .ok()
        .and_then(|mut g| g.take());
    if let Some(transcriber) = transcriber {
        let _ = tokio::task::spawn_blocking(move || drop(transcriber)).await;
    }
    tracing::info!("huddle session teardown complete");

    exit_reason.unwrap_or(LoopExit::LeftCleanly)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use slackless_types::ChannelId;

    use super::super::io::{BoxFuture, RtcController};
    use super::*;
    use crate::backend::VideoFrameSink;
    use crate::content_share::ContentShareEndedCallback;
    use crate::proto::{
        SdkJoinAckFrame, SdkPingPongFrame, SdkSignalFrame, SdkSubscribeAckFrame, SdkTurnCredentials,
    };
    use crate::rtc::InboundAudioPacket;
    use crate::signaling::ClientMetricsSnapshot;

    #[derive(Default)]
    struct TeardownCounters {
        leave_and_close: AtomicUsize,
        peer_close: AtomicUsize,
        audio_stop: AtomicUsize,
        sub_ack_reached: tokio::sync::Notify,
    }

    struct StubVideoOut;
    impl VideoTrackOut for StubVideoOut {
        fn write_h264_frame<'a>(
            &'a self,
            _annex_b: Vec<u8>,
            _duration: Duration,
        ) -> BoxFuture<'a, crate::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubOpusOut;
    impl OpusTrackOut for StubOpusOut {
        fn write_opus_frame<'a>(
            &'a self,
            _opus_bytes: bytes::Bytes,
        ) -> BoxFuture<'a, crate::Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubSignal {
        counters: Arc<TeardownCounters>,
    }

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

    impl SignalSession for StubSignal {
        fn next_frame<'a>(&'a mut self) -> BoxFuture<'a, crate::Result<Option<SdkSignalFrame>>> {
            Box::pin(async { Ok(None) })
        }

        fn wait_for_join_ack<'a>(
            &'a mut self,
            _timeout: Duration,
            _on_other: &'a mut (dyn FnMut(&mut SdkSignalFrame) + Send),
        ) -> BoxFuture<'a, crate::Result<SdkJoinAckFrame>> {
            Box::pin(async {
                Ok(SdkJoinAckFrame {
                    turn_credentials: Some(SdkTurnCredentials {
                        username: Some("u".into()),
                        password: Some("p".into()),
                        ttl: Some(3600),
                        uris: vec!["turn:127.0.0.1:3478?transport=udp".into()],
                    }),
                    ..Default::default()
                })
            })
        }

        fn wait_for_subscribe_ack<'a>(
            &'a mut self,
            _timeout: Duration,
            _on_other: &'a mut (dyn FnMut(&mut SdkSignalFrame) + Send),
        ) -> BoxFuture<'a, crate::Result<SdkSubscribeAckFrame>> {
            let counters = Arc::clone(&self.counters);
            Box::pin(async move {
                counters.sub_ack_reached.notify_one();
                Ok(SdkSubscribeAckFrame {
                    sdp_answer: Some("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n".into()),
                    ..Default::default()
                })
            })
        }

        fn send_leave_and_close<'a>(self, _drain_timeout: Duration) -> BoxFuture<'a, ()>
        where
            Self: 'a,
        {
            Box::pin(async move {
                self.counters.leave_and_close.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    struct StubRtc {
        counters: Arc<TeardownCounters>,
    }

    impl RtcController for StubRtc {
        fn set_remote_answer<'a>(&'a self, _answer: String) -> BoxFuture<'a, crate::Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn create_gathered_offer<'a>(&'a self) -> BoxFuture<'a, crate::Result<String>> {
            Box::pin(async { Ok("v=0\r\n".into()) })
        }

        fn prepare_video_receive_offer<'a>(
            &'a self,
            _count: usize,
        ) -> BoxFuture<'a, crate::Result<(String, Vec<String>)>> {
            Box::pin(async { Ok(("v=0\r\n".into(), Vec::new())) })
        }
    }

    impl RtcSession for StubRtc {
        type VideoSender = StubVideoOut;
        type OpusSender = StubOpusOut;

        fn attach_video_feedback<'a>(
            &'a self,
            _tx: mpsc::UnboundedSender<VideoSenderFeedback>,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }

        fn video_sender(&self) -> Self::VideoSender {
            StubVideoOut
        }

        fn opus_sender(&self) -> Self::OpusSender {
            StubOpusOut
        }

        fn request_keyframe<'a>(&'a self, _ssrc: u32) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }

        fn connection_state(&self) -> RTCPeerConnectionState {
            RTCPeerConnectionState::Connected
        }

        fn total_packets_sent(&self) -> u64 {
            0
        }

        fn total_packets_received(&self) -> u64 {
            0
        }

        fn total_bytes_sent(&self) -> u64 {
            0
        }

        fn total_bytes_received(&self) -> u64 {
            0
        }

        fn take_metrics_snapshot(&self, _local_rms: f32) -> ClientMetricsSnapshot {
            ClientMetricsSnapshot::default()
        }

        fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                self.counters.peer_close.fetch_add(1, Ordering::SeqCst);
            })
        }
    }

    struct StubMedia {
        counters: Arc<TeardownCounters>,
    }

    impl MediaDevices for StubMedia {
        type InboundAudio = ();
        type Audio = ();
        type Camera = ();
        type ScreenShare = ();

        fn stop_audio(&mut self) -> BoxFuture<'static, ()> {
            let counters = Arc::clone(&self.counters);
            Box::pin(async move {
                counters.audio_stop.fetch_add(1, Ordering::SeqCst);
            })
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

    struct BlockingAudioFactory {
        counters: Arc<TeardownCounters>,
        audio_release: Arc<tokio::sync::Notify>,
    }

    impl SessionFactory for BlockingAudioFactory {
        type Signal = StubSignal;
        type Rtc = StubRtc;
        type Media = StubMedia;

        fn connect_signal<'a>(
            &'a mut self,
            _creds: &'a HuddleCredentials,
        ) -> BoxFuture<'a, crate::Result<Self::Signal>> {
            let counters = Arc::clone(&self.counters);
            Box::pin(async move { Ok(StubSignal { counters }) })
        }

        fn spawn_audio_start(
            &mut self,
            _config: HuddleAudioConfig,
            _shared: AudioSharedState,
            _outbound_opus_tx: mpsc::UnboundedSender<bytes::Bytes>,
            _inbound_opus_rx: mpsc::UnboundedReceiver<InboundAudioPacket>,
        ) -> tokio::task::JoinHandle<crate::Result<Self::Media>> {
            let counters = Arc::clone(&self.counters);
            let release = Arc::clone(&self.audio_release);
            tokio::spawn(async move {
                release.notified().await;
                Ok(StubMedia { counters })
            })
        }

        fn create_rtc<'a>(
            &'a mut self,
            _turn: &'a SdkTurnCredentials,
            _inbound_opus_tx: mpsc::UnboundedSender<InboundAudioPacket>,
            _inbound_video_tx: mpsc::UnboundedSender<InboundVideoPacket>,
            _pc_state_tx: mpsc::UnboundedSender<RTCPeerConnectionState>,
        ) -> BoxFuture<'a, crate::Result<Self::Rtc>> {
            let counters = Arc::clone(&self.counters);
            Box::pin(async move { Ok(StubRtc { counters }) })
        }
    }

    #[tokio::test]
    async fn leave_during_handshake_sends_chime_leave_and_closes_rtc_peer() {
        let counters = Arc::new(TeardownCounters::default());
        let audio_release = Arc::new(tokio::sync::Notify::new());
        let mut factory = BlockingAudioFactory {
            counters: Arc::clone(&counters),
            audio_release: Arc::clone(&audio_release),
        };
        let creds = HuddleCredentials {
            channel: ChannelId::from("C01"),
            call_id: "R01".into(),
            meeting_id: "M01".into(),
            attendee_id: "A01".into(),
            external_user_id: "T01:U01".into(),
            join_token: "tok".into(),
            signaling_url: "wss://example.invalid".into(),
            audio_host_url: "127.0.0.1:3478".into(),
            turn_control_url: "https://example.invalid".into(),
            thread_root_ts: None,
            canvas_file_id: None,
            huddle_link: None,
        };
        let mut config = HuddleAudioConfig::default();
        let mut snap = HuddleSessionSnapshot::default();
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
        let mut pending = VecDeque::new();
        let (upd_tx, _upd_rx) = mpsc::unbounded_channel();

        // Wait until the handshake has completed SUBSCRIBE_ACK + set_remote_answer and is parked
        // in `audio_guard.finish().await`, then send `HuddleControl::Leave`.
        let counters_for_leave = Arc::clone(&counters);
        let leave_task = tokio::spawn(async move {
            counters_for_leave.sub_ack_reached.notified().await;
            tokio::task::yield_now().await;
            let _ = ctrl_tx.send(HuddleControl::Leave);
        });

        let exit = run_connected_loop_with(
            &mut factory,
            &creds,
            &mut config,
            &mut snap,
            &mut ctrl_rx,
            &mut pending,
            &upd_tx,
            false,
        )
        .await;
        let _ = leave_task.await;

        assert!(matches!(exit, LoopExit::LeftCleanly));
        assert_eq!(
            counters.leave_and_close.load(Ordering::SeqCst),
            1,
            "cancelling handshake via Leave must send Chime LEAVE and close signaling"
        );
        assert_eq!(
            counters.peer_close.load(Ordering::SeqCst),
            1,
            "cancelling handshake via Leave must close ChimeRtcPeer"
        );

        // Once the blocked audio startup eventually finishes, AudioStartGuard::drop stops it too.
        audio_release.notify_one();
        tokio::time::timeout(Duration::from_secs(1), async {
            while counters.audio_stop.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("AudioStartGuard::drop must stop delayed audio startup");
    }
}
