use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use slackless_types::UserId;

use super::connected::{SessionRuntime, announce_screen_share_capabilities};
use super::controls::send_camera_subscription;
use super::io::{RtcController, SignalSink};
use super::media::MediaDevices;
use super::supervisor::LoopExit;
use super::video_rx::same_remote_video_sources;
use crate::peer_message::{
    CHIME_TRANSCRIPTION_TOPIC, SLACK_DATA_CHANNEL_TOPIC, decode_chime_transcript_frame,
    decode_slack_peer_message, is_kick_notification_for_self,
};
use crate::proto::{
    SdkAudioStreamIdInfoFrame, SdkDataMessagePayload, SdkIndexFrame, SdkSignalFrame,
    sdk_signal_frame,
};
use crate::signaling::{
    RemoteVideoSource, build_audio_control_frame, build_remote_video_update_frame,
    build_subscribe_frame, decode_sdp_answer_with_prev, now_ms, parse_external_user_id,
    parse_index_sources_with_lookup,
};
use crate::video::VideoTileKey;
use crate::{
    HuddleAudioConfig, HuddleDataEvent, HuddleError, HuddlePhase, HuddleSessionSnapshot,
    HuddleUpdate,
};

fn with_ever_connected(exit: LoopExit, ever_connected: bool) -> LoopExit {
    match exit {
        LoopExit::Reconnect { err, .. } => LoopExit::Reconnect {
            err,
            was_connected: ever_connected,
        },
        other => other,
    }
}

/// Maximum time we hold a renegotiation `SUBSCRIBE` in flight before assuming the ACK was lost.
pub(super) const SUBSCRIBE_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) async fn handle_signal_frame<R: RtcController, S: SignalSink, M: MediaDevices>(
    frame: SdkSignalFrame,
    config: &mut HuddleAudioConfig,
    snap: &mut HuddleSessionSnapshot,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
    ever_connected: bool,
) -> Option<LoopExit> {
    // Check server error BEFORE `Type::Leave` / `frame.leave` because Chime often pairs an
    // `SdkErrorFrame` (4xx fatal or 5xx transient) with `Type::Leave`.
    if let Some(err) = frame.error {
        let status = err.status.unwrap_or(500);
        let protocol_err = HuddleError::Protocol {
            status,
            description: err.description.unwrap_or_default(),
        };
        return Some(if (400..500).contains(&status) {
            LoopExit::Fatal(protocol_err)
        } else {
            LoopExit::Reconnect {
                err: protocol_err,
                was_connected: ever_connected,
            }
        });
    }
    if frame.r#type == Some(sdk_signal_frame::Type::Leave as i32) || frame.leave.is_some() {
        tracing::info!("received server-initiated Chime LEAVE; ending huddle cleanly");
        return Some(LoopExit::LeftCleanly);
    }
    if let Some(pp) = frame.ping_pong
        && signal.reply_ping_if_needed(&pp).await
    {
        snap.pongs_sent = snap.pongs_sent.saturating_add(1);
    }
    if let Some(index) = frame.index
        && let Some(exit) = apply_index_frame(&index, config, snap, peer, signal, state).await
    {
        return Some(with_ever_connected(exit, ever_connected));
    }
    if let Some(ack) = frame.suback {
        state.subscribe_in_flight = None;
        let mut ack_stream_to_ssrc: HashMap<u32, u32> = HashMap::new();
        for tm in &ack.tracks {
            if let (Some(ssrc), Some(sid)) = (tm.ssrc, tm.stream_id) {
                state.ssrc_to_stream_id.insert(ssrc, sid);
                ack_stream_to_ssrc.insert(sid, ssrc);
            }
        }
        if let Ok(mut rt) = state.vdec_routing.lock() {
            rt.ssrc_to_stream_id = state.ssrc_to_stream_id.clone();
        }
        let mut mid_to_ssrc: HashMap<String, u32> = HashMap::new();
        for (mid, src) in &state.remote_sources {
            if let Some(&ssrc) = ack_stream_to_ssrc.get(&src.stream_id).or_else(|| {
                state
                    .ssrc_to_stream_id
                    .iter()
                    .find(|&(_, &sid)| sid == src.stream_id)
                    .map(|(ssrc, _)| ssrc)
            }) {
                mid_to_ssrc.insert(mid.clone(), ssrc);
            }
        }
        tracing::info!(
            tracks = ack.tracks.len(),
            mapped_ssrcs = state.ssrc_to_stream_id.len(),
            mid_ssrcs = ?mid_to_ssrc,
            "received renegotiation SUBSCRIBE_ACK"
        );
        match decode_sdp_answer_with_prev(
            ack.sdp_answer.as_deref(),
            ack.compressed_sdp_answer.as_deref(),
            state.last_sdp_answer.as_deref(),
        ) {
            Ok(answer) => {
                let normalized = crate::rtc::normalize_chime_sdp_answer(&answer, &mid_to_ssrc);
                let apply_res = peer.set_remote_answer(normalized.clone()).await;
                let mut mid_pairs: Vec<(String, u32)> =
                    mid_to_ssrc.iter().map(|(m, &s)| (m.clone(), s)).collect();
                mid_pairs.sort_by(|a, b| a.0.cmp(&b.0));
                crate::flight_recorder::record_global(
                    crate::flight_recorder::FlightEvent::SubscribeAck {
                        renegotiation: true,
                        tracks: ack
                            .tracks
                            .iter()
                            .map(crate::flight_recorder::RecordedTrackMapping::from)
                            .collect(),
                        mid_to_ssrc: mid_pairs,
                        sdp_answer_raw: crate::flight_recorder::sanitize_sdp(&answer),
                        sdp_answer_normalized: crate::flight_recorder::sanitize_sdp(&normalized),
                        apply_error: apply_res.as_ref().err().map(ToString::to_string),
                    },
                );
                if let Err(err) = apply_res {
                    tracing::error!(%err, "renegotiation set_remote_answer failed; reconnecting");
                    return Some(LoopExit::Reconnect {
                        err,
                        was_connected: ever_connected,
                    });
                }
                // Only advance XOR-diff baseline once the peer actually applied the answer
                // (keep the raw Chime SDP string so future XOR diffs match byte-for-byte).
                state.last_sdp_answer = Some(answer);
            }
            Err(err) => {
                tracing::error!(%err, "renegotiation decode_sdp_answer failed; reconnecting");
                return Some(LoopExit::Reconnect {
                    err,
                    was_connected: ever_connected,
                });
            }
        }
        if state.pending_resubscribe || state.pending_camera_resubscribe {
            state.pending_resubscribe = false;
            let camera_resubscribe = std::mem::take(&mut state.pending_camera_resubscribe);
            if let Some(index) = state.last_index.clone() {
                if let Some(exit) =
                    apply_index_frame(&index, config, snap, peer, signal, state).await
                {
                    return Some(with_ever_connected(exit, ever_connected));
                }
            } else if snap.audio_only && !state.remote_sources.is_empty() {
                let removed_mids: Vec<String> =
                    state.remote_sources.drain(..).map(|(m, _)| m).collect();
                if let Ok(mut rt) = state.vdec_routing.lock() {
                    rt.remote_sources.clear();
                }
                crate::flight_recorder::record_remote_video_update(&removed_mids);
                let upd = build_remote_video_update_frame(Vec::new(), removed_mids);
                if let Err(err) = signal.send_frame(&upd).await {
                    tracing::warn!(%err, "failed to send deferred audio-only REMOTE_VIDEO_UPDATE");
                }
            }
            if camera_resubscribe
                && state.subscribe_in_flight.is_none()
                && let Some(exit) =
                    send_camera_subscription(config, peer, signal, state, snap.video).await
            {
                return Some(with_ever_connected(exit, ever_connected));
            }
        }
    }
    if let Some(dm) = frame.data_message {
        for msg in dm.messages {
            if msg.topic.as_deref() == Some(SLACK_DATA_CHANNEL_TOPIC)
                && let Some(data) = msg.data.as_deref()
                && is_kick_notification_for_self(data, &state.self_user, &state.creds.attendee_id)
            {
                tracing::info!("received PeerMessage kick_notification for self; leaving huddle");
                return Some(LoopExit::LeftCleanly);
            }
            let local_stt_active = state
                .shared
                .transcribe_tap
                .lock()
                .ok()
                .is_some_and(|g| g.is_some());
            for ev in parse_incoming_data_message(&msg, &state.creds.attendee_id) {
                if local_stt_active && matches!(ev, HuddleDataEvent::Caption { .. }) {
                    // Local STT (Parakeet / Whisper) owns live captions when active; suppress
                    // Chime's server-side captions so they never double-emit alongside local STT.
                    continue;
                }
                match &ev {
                    HuddleDataEvent::Topic { topic, .. } => {
                        snap.topic = (!topic.is_empty()).then(|| topic.clone());
                        let _ = state
                            .updates
                            .send(HuddleUpdate::State(Box::new(snap.clone())));
                    }
                    HuddleDataEvent::MutedByPeer { .. } => {
                        config.muted = true;
                        state.shared.muted.store(true, Ordering::Relaxed);
                        snap.muted = true;
                        let _ = signal.send_frame(&build_audio_control_frame(true)).await;
                        let _ = state
                            .updates
                            .send(HuddleUpdate::State(Box::new(snap.clone())));
                    }
                    HuddleDataEvent::Jukebox { song_key, .. } => {
                        state.set_jukebox_player(config.output_device.clone(), song_key.as_deref());
                        snap.jukebox_song = song_key.clone();
                        let _ = state
                            .updates
                            .send(HuddleUpdate::State(Box::new(snap.clone())));
                    }
                    _ => {}
                }
                let _ = state.updates.send(HuddleUpdate::DataEvent(ev));
            }
        }
    }
    if let Some(info) = frame.audio_stream_id_info {
        let new_peer_joined = apply_audio_stream_info(info, state);
        // Re-announce desktop draw capabilities + content source details when
        // a new peer joins while we are already sharing so late joiners can
        // immediately draw on our screen share.
        if new_peer_joined
            && snap.sharing
            && let Some(src_id) = snap.share_source_id.as_deref()
        {
            announce_screen_share_capabilities(&state.creds.attendee_id, signal, src_id).await;
        }
    }
    if let Some(meta) = frame.audio_metadata {
        state.remote_speakers.clear();
        for st in meta.attendee_states {
            let Some(sid) = st.audio_stream_id else {
                continue;
            };
            let Some(uid) = state.stream_users.get(&sid).cloned() else {
                continue;
            };
            let is_muted = st.muted.unwrap_or(false);
            if is_muted {
                state.muted_peers.insert(uid.clone());
            } else {
                state.muted_peers.remove(&uid);
                let vol = st.volume.unwrap_or(0) as f32 / 100.0;
                if vol > 0.05 {
                    state.remote_speakers.push((uid, vol.clamp(0.0, 1.0)));
                }
            }
        }
        state
            .remote_speakers
            .sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        // Update `active_remote_speaker` immediately (without waiting for the 120 ms UI level
        // tick) and exclude `self_user`: Chime's remote audio mix only carries remote peers, so
        // allowing our own volume entry here would misattribute a peer's speech to us.
        if let Ok(mut active) = state.shared.active_remote_speaker.lock() {
            *active = state
                .remote_speakers
                .iter()
                .find(|(u, _)| *u != state.self_user)
                .map(|(u, _)| u.clone());
        }
    }
    None
}

/// Fold one `AUDIO_STREAM_ID_INFO` frame into `state` (attendee mapping, active stream users,
/// muted peers, and dropped-stream cleanup). Shared between buffered handshake frames and live
/// signaling so mute/unmute/drop transitions during handshake never drift.
///
/// Returns `true` if at least one new non-self peer joined in this frame.
pub(super) fn apply_audio_stream_info<M: MediaDevices>(
    info: SdkAudioStreamIdInfoFrame,
    state: &mut SessionRuntime<'_, M>,
) -> bool {
    let mut new_peer_joined = false;
    for stream in info.streams {
        if let (Some(att), Some(uid)) = (
            stream.attendee_id.as_deref(),
            stream
                .external_user_id
                .as_deref()
                .and_then(parse_external_user_id),
        ) {
            let base = att.strip_suffix("#content").unwrap_or(att);
            state.attendee_to_user.insert(base.to_owned(), uid);
        }
        let Some(sid) = stream.audio_stream_id else {
            continue;
        };
        if stream.dropped == Some(true) {
            if let Some(uid) = state.stream_users.remove(&sid) {
                state.muted_peers.remove(&uid);
            }
            continue;
        }
        if let Some(uid) = stream
            .external_user_id
            .as_deref()
            .and_then(parse_external_user_id)
        {
            if state.stream_users.insert(sid, uid.clone()).is_none() && uid != state.self_user {
                new_peer_joined = true;
            }
            if stream.muted == Some(true) {
                state.muted_peers.insert(uid);
            } else {
                state.muted_peers.remove(&uid);
            }
        }
    }
    new_peer_joined
}

pub(super) async fn apply_index_frame<R: RtcController, S: SignalSink, M: MediaDevices>(
    index: &SdkIndexFrame,
    config: &HuddleAudioConfig,
    snap: &HuddleSessionSnapshot,
    peer: &R,
    signal: &mut S,
    state: &mut SessionRuntime<'_, M>,
) -> Option<LoopExit> {
    // Remember the latest INDEX even while `audio_only` is active so turning `audio_only` off
    // immediately re-subscribes to active remote cameras and screen shares.
    state.last_index = Some(index.clone());

    // Ignore our own camera and our own `#content` screen share.
    let next_raw: Vec<RemoteVideoSource> = if snap.audio_only {
        Vec::new()
    } else {
        parse_index_sources_with_lookup(index, &state.creds.attendee_id, &state.attendee_to_user)
            .into_iter()
            .filter(|s| s.attendee_id != state.self_content_attendee)
            .collect()
    };

    let next_tiles: HashSet<VideoTileKey> = next_raw
        .iter()
        .map(|s| {
            if s.is_content {
                VideoTileKey::RemoteScreen(s.user_id.clone())
            } else {
                VideoTileKey::RemoteCamera(s.user_id.clone())
            }
        })
        .collect();
    for removed in state.active_remote_tiles.difference(&next_tiles) {
        let _ = state
            .updates
            .send(HuddleUpdate::VideoTileClosed(removed.clone()));
    }

    let cur_raw: Vec<&RemoteVideoSource> = state.remote_sources.iter().map(|(_, s)| s).collect();
    let same_sources = same_remote_video_sources(&cur_raw, &next_raw);

    if !same_sources {
        crate::flight_recorder::record_index(index, &next_raw, snap.audio_only);
        tracing::info!(
            raw_descriptors = index.sources.len(),
            deduped = next_raw.len(),
            codec_intersection = ?index.supported_receive_codec_intersection,
            sources = ?next_raw,
            "Chime INDEX updated remote video sources"
        );
        // Serialize SDP renegotiations (and defer clearing `remote_sources` / sending
        // `REMOTE_VIDEO_UPDATE` while a SUBSCRIBE is in flight) so an incoming `SUBSCRIBE_ACK`
        // always has `state.remote_sources` intact when building `mid_to_ssrc` for SDP
        // normalization.
        if state.subscribe_in_flight.is_some() {
            state.pending_resubscribe = true;
            state.active_remote_tiles = next_tiles;
            return None;
        }
        if next_raw.is_empty() {
            let removed_mids: Vec<String> = state
                .remote_sources
                .iter()
                .map(|(m, _)| m.clone())
                .collect();
            if !removed_mids.is_empty() {
                crate::flight_recorder::record_remote_video_update(&removed_mids);
                let upd = build_remote_video_update_frame(Vec::new(), removed_mids);
                if let Err(err) = signal.send_frame(&upd).await {
                    tracing::warn!(%err, "failed to send REMOTE_VIDEO_UPDATE unsubscribe");
                }
            }
            state.remote_sources.clear();
            if let Ok(mut rt) = state.vdec_routing.lock() {
                rt.remote_sources.clear();
            }
        } else {
            let prev_mids: Vec<String> = state
                .remote_sources
                .iter()
                .map(|(m, _)| m.clone())
                .collect();
            match peer.prepare_video_receive_offer(next_raw.len()).await {
                Ok((offer, mids)) => {
                    let paired = assign_stable_mids(&state.remote_sources, next_raw, &mids);
                    let next_mid_set: HashSet<&str> =
                        paired.iter().map(|(m, _)| m.as_str()).collect();
                    let removed_mids: Vec<String> = prev_mids
                        .into_iter()
                        .filter(|m| !next_mid_set.contains(m.as_str()))
                        .collect();
                    if !removed_mids.is_empty() {
                        crate::flight_recorder::record_remote_video_update(&removed_mids);
                        let upd = build_remote_video_update_frame(Vec::new(), removed_mids);
                        if let Err(err) = signal.send_frame(&upd).await {
                            tracing::warn!(%err, "failed to send shrinking REMOTE_VIDEO_UPDATE");
                        }
                    }
                    tracing::info!(
                        count = paired.len(),
                        mids = ?paired.iter().map(|(m, s)| (m.as_str(), s.stream_id, s.is_content)).collect::<Vec<_>>(),
                        send_video = snap.video,
                        "sending renegotiation SUBSCRIBE for remote video/screen sources"
                    );
                    match build_subscribe_frame(
                        state.creds,
                        &offer,
                        state.wants_compressed,
                        config.muted,
                        snap.video,
                        &paired,
                    ) {
                        Ok(sub_f) => {
                            crate::flight_recorder::record_subscribe(
                                true, snap.video, &sub_f, &offer,
                            );
                            if let Err(err) = signal.send_frame(&sub_f).await {
                                tracing::error!(
                                    %err,
                                    "failed to send renegotiation SUBSCRIBE; reconnecting"
                                );
                                state.active_remote_tiles = next_tiles;
                                return Some(LoopExit::Reconnect {
                                    err,
                                    was_connected: snap.phase == HuddlePhase::Connected,
                                });
                            }
                            state.subscribe_in_flight = Some(tokio::time::Instant::now());
                            state.remote_sources = paired.clone();
                            if let Ok(mut rt) = state.vdec_routing.lock() {
                                rt.remote_sources = paired;
                            }
                        }
                        Err(err) => {
                            tracing::error!(
                                %err,
                                "failed to build renegotiation SUBSCRIBE; reconnecting"
                            );
                            state.active_remote_tiles = next_tiles;
                            return Some(LoopExit::Reconnect {
                                err,
                                was_connected: snap.phase == HuddlePhase::Connected,
                            });
                        }
                    }
                }
                Err(err) => {
                    tracing::error!(%err, "prepare_video_receive_offer failed");
                }
            }
        }
    }
    state.active_remote_tiles = next_tiles;
    None
}

pub(super) fn parse_incoming_data_message(
    msg: &SdkDataMessagePayload,
    self_attendee_id: &str,
) -> Vec<HuddleDataEvent> {
    let topic = msg.topic.as_deref().unwrap_or("");
    let data = msg.data.as_deref().unwrap_or(&[]);
    let at_ms = msg
        .ingest_time_ns
        .map(|ns| (ns.max(0) as u64) / 1_000_000)
        .unwrap_or_else(now_ms);

    if topic == CHIME_TRANSCRIPTION_TOPIC {
        return decode_chime_transcript_frame(data, at_ms);
    }

    let sender = msg
        .sender_external_user_id
        .as_deref()
        .and_then(parse_external_user_id)
        .unwrap_or_else(|| UserId::from("U0PEER"));
    let sender_att = msg.sender_attendee_id.as_deref().unwrap_or("");

    if topic == SLACK_DATA_CHANNEL_TOPIC {
        return decode_slack_peer_message(&sender, sender_att, self_attendee_id, data, at_ms);
    }

    Vec::new()
}

/// Assign SDP `mid`s to `next` remote video sources while preserving each already-subscribed
/// `(attendee_id, group_id)`'s existing `mid` whenever that slot is still in `available_mids`.
///
/// Output is ordered to match `available_mids` so `receive_stream_ids` aligns positionally with
/// the SDP offer's `m=video` sections (required by Chime's `fixUpSubscriptionOrder`).
pub(super) fn assign_stable_mids(
    prev: &[(String, RemoteVideoSource)],
    next: Vec<RemoteVideoSource>,
    available_mids: &[String],
) -> Vec<(String, RemoteVideoSource)> {
    let available_pos: HashMap<&str, usize> = available_mids
        .iter()
        .enumerate()
        .map(|(ix, mid)| (mid.as_str(), ix))
        .collect();
    let prev_mid_by_key: HashMap<(&str, u32), &str> = prev
        .iter()
        .map(|(mid, src)| ((src.attendee_id.as_str(), src.group_id), mid.as_str()))
        .collect();

    let mut assigned: Vec<(String, RemoteVideoSource)> = Vec::with_capacity(next.len());
    let mut used_mids: HashSet<String> = HashSet::with_capacity(next.len());
    let mut unassigned: Vec<RemoteVideoSource> = Vec::new();

    for src in next {
        if let Some(&old_mid) = prev_mid_by_key.get(&(src.attendee_id.as_str(), src.group_id))
            && available_pos.contains_key(old_mid)
            && used_mids.insert(old_mid.to_owned())
        {
            assigned.push((old_mid.to_owned(), src));
        } else {
            unassigned.push(src);
        }
    }

    let mut free_mids = available_mids
        .iter()
        .filter(|mid| !used_mids.contains(mid.as_str()));
    for src in unassigned {
        let Some(mid) = free_mids.next() else {
            break;
        };
        assigned.push((mid.clone(), src));
    }

    assigned.sort_by_key(|(mid, _)| {
        available_pos
            .get(mid.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    });
    assigned
}

/// Official Slack `ContentShareDetails.source_type` string expected by Slack desktop/web clients
/// to unlock remote drawing (`["desktop:screen", "desktop:window"]`).
pub(super) fn content_share_source_type(source_id: &str) -> &'static str {
    if source_id.starts_with("monitor:") {
        "desktop:screen"
    } else {
        "desktop:window"
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::{Arc, Mutex};

    use slackless_types::ChannelId;
    use tokio::sync::mpsc;

    use super::super::controls::handle_control;
    use super::super::io::BoxFuture;
    use super::super::media::{AudioSwitch, BackgroundDone};
    use super::super::video_rx::VideoRoutingTable;
    use super::*;
    use crate::audio::AudioSharedState;
    use crate::backend::VideoFrameSink;
    use crate::content_share::ContentShareEndedCallback;
    use crate::metrics::HuddlePerfCounters;
    use crate::proto::{
        SdkPingPongFrame, SdkStreamDescriptor, SdkSubscribeAckFrame, SdkTrackMapping,
    };
    use crate::{HuddleControl, HuddleCredentials};

    #[derive(Default)]
    struct RecordingSignal {
        sent: Vec<SdkSignalFrame>,
        fail_subscribe: bool,
    }

    impl SignalSink for RecordingSignal {
        fn send_frame<'a>(
            &'a mut self,
            frame: &'a SdkSignalFrame,
        ) -> BoxFuture<'a, crate::Result<()>> {
            if self.fail_subscribe && frame.sub.is_some() {
                return Box::pin(async {
                    Err(HuddleError::Signaling(
                        "injected SUBSCRIBE send error".into(),
                    ))
                });
            }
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
    struct RecordingRtc {
        remote_answers: Mutex<Vec<String>>,
    }

    impl RtcController for RecordingRtc {
        fn set_remote_answer<'a>(&'a self, answer: String) -> BoxFuture<'a, crate::Result<()>> {
            self.remote_answers
                .lock()
                .expect("answers lock")
                .push(answer);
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
    struct NoopMedia;

    impl MediaDevices for NoopMedia {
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
        SessionRuntime<'a, NoopMedia>,
        mpsc::UnboundedReceiver<BackgroundDone<NoopMedia>>,
    ) {
        let (outbound_h264_tx, _h264_rx) = mpsc::unbounded_channel();
        let (bg_done_tx, bg_done_rx) = mpsc::unbounded_channel();
        let rt = SessionRuntime {
            creds,
            updates,
            wants_compressed: false,
            self_user: UserId::from("U0SELF"),
            self_content_attendee: "att-self#content".into(),
            media: NoopMedia,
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

    fn non_empty_index() -> SdkIndexFrame {
        SdkIndexFrame {
            sources: vec![SdkStreamDescriptor {
                stream_id: Some(7),
                group_id: Some(7),
                attendee_id: Some("att-peer".into()),
                external_user_id: Some("U0PEER".into()),
                max_bitrate_kbps: Some(600),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn suback_for_stream_7() -> SdkSignalFrame {
        SdkSignalFrame {
            r#type: Some(sdk_signal_frame::Type::SubscribeAck as i32),
            suback: Some(SdkSubscribeAckFrame {
                sdp_answer: Some(
                    concat!(
                        "v=0\r\n",
                        "o=- 1 2 IN IP4 127.0.0.1\r\n",
                        "s=-\r\n",
                        "t=0 0\r\n",
                        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
                        "a=mid:0\r\n",
                        "a=sendrecv\r\n",
                        "m=video 9 UDP/TLS/RTP/SAVPF 45 108\r\n",
                        "a=mid:2\r\n",
                        "a=sendonly\r\n",
                    )
                    .to_owned(),
                ),
                tracks: vec![SdkTrackMapping {
                    stream_id: Some(7),
                    ssrc: Some(9999),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn empty_index_and_audio_only_defer_clearing_remote_sources_until_after_subscribe_ack() {
        let creds = test_creds();

        // Scenario 1: non-empty INDEX -> empty INDEX arrives before SUBSCRIBE_ACK.
        {
            let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
            let (mut rt, _bg_rx) = make_runtime(&creds, &upd_tx);
            let mut sig = RecordingSignal::default();
            let rtc = RecordingRtc::default();
            let mut cfg = HuddleAudioConfig::default();
            let mut snap = HuddleSessionSnapshot::default();

            apply_index_frame(&non_empty_index(), &cfg, &snap, &rtc, &mut sig, &mut rt).await;
            assert_eq!(sig.sent.len(), 1);
            assert!(sig.sent[0].sub.is_some());
            assert!(rt.subscribe_in_flight.is_some());
            assert_eq!(rt.remote_sources.len(), 1);
            assert_eq!(rt.remote_sources[0].0, "2");

            // Empty INDEX while SUBSCRIBE is still in flight must NOT clear `remote_sources`
            // or send `REMOTE_VIDEO_UPDATE` yet.
            apply_index_frame(
                &SdkIndexFrame::default(),
                &cfg,
                &snap,
                &rtc,
                &mut sig,
                &mut rt,
            )
            .await;
            assert_eq!(
                sig.sent.len(),
                1,
                "REMOTE_VIDEO_UPDATE must be deferred while SUBSCRIBE is in flight"
            );
            assert_eq!(
                rt.remote_sources.len(),
                1,
                "remote_sources must stay intact for in-flight SUBSCRIBE_ACK mid_to_ssrc"
            );
            assert!(rt.pending_resubscribe);

            // SUBSCRIBE_ACK normalizes SDP with intact `mid_to_ssrc` ("2" -> 9999), then flushes
            // `REMOTE_VIDEO_UPDATE` for mid "2".
            let exit = handle_signal_frame(
                suback_for_stream_7(),
                &mut cfg,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
                true,
            )
            .await;
            assert!(exit.is_none());

            let answers = rtc.remote_answers.lock().expect("answers lock");
            assert_eq!(answers.len(), 1);
            assert!(
                answers[0].contains("a=ssrc:9999 cname:chime-2"),
                "SUBSCRIBE_ACK SDP normalization must preserve mid_to_ssrc mapping:\n{}",
                answers[0]
            );

            let upd = sig
                .sent
                .iter()
                .find_map(|f| f.remote_video_update.as_ref())
                .expect("deferred REMOTE_VIDEO_UPDATE must fire right after SUBSCRIBE_ACK");
            assert_eq!(upd.removed_video_subscription_mids, vec!["2".to_owned()]);
            assert!(rt.remote_sources.is_empty());
            assert_eq!(
                sig.sent.iter().filter(|f| f.sub.is_some()).count(),
                1,
                "deferred empty INDEX without camera change must NOT send an extra SUBSCRIBE"
            );
            assert!(rt.subscribe_in_flight.is_none());
        }

        // Scenario 2: non-empty INDEX -> SetAudioOnly(true) (had_video == false) arrives before SUBSCRIBE_ACK.
        {
            let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
            let (mut rt, _bg_rx) = make_runtime(&creds, &upd_tx);
            let mut sig = RecordingSignal::default();
            let rtc = RecordingRtc::default();
            let mut cfg = HuddleAudioConfig::default();
            let mut snap = HuddleSessionSnapshot::default();

            apply_index_frame(&non_empty_index(), &cfg, &snap, &rtc, &mut sig, &mut rt).await;
            assert_eq!(sig.sent.len(), 1);
            assert!(rt.subscribe_in_flight.is_some());
            assert_eq!(rt.remote_sources.len(), 1);

            handle_control(
                Some(HuddleControl::SetAudioOnly(true)),
                &mut cfg,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
            )
            .await;
            assert!(snap.audio_only);
            assert_eq!(
                sig.sent.len(),
                1,
                "SetAudioOnly(true) must defer REMOTE_VIDEO_UPDATE while SUBSCRIBE is in flight"
            );
            assert_eq!(
                rt.remote_sources.len(),
                1,
                "SetAudioOnly(true) must keep remote_sources intact for in-flight SUBSCRIBE_ACK"
            );
            assert!(rt.pending_resubscribe);
            assert!(!rt.pending_camera_resubscribe);

            let exit = handle_signal_frame(
                suback_for_stream_7(),
                &mut cfg,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
                true,
            )
            .await;
            assert!(exit.is_none());

            let answers = rtc.remote_answers.lock().expect("answers lock");
            assert_eq!(answers.len(), 1);
            assert!(
                answers[0].contains("a=ssrc:9999 cname:chime-2"),
                "SUBSCRIBE_ACK SDP normalization must preserve mid_to_ssrc mapping under SetAudioOnly:\n{}",
                answers[0]
            );

            let upd = sig
                .sent
                .iter()
                .find_map(|f| f.remote_video_update.as_ref())
                .expect("deferred audio-only REMOTE_VIDEO_UPDATE must fire after SUBSCRIBE_ACK");
            assert_eq!(upd.removed_video_subscription_mids, vec!["2".to_owned()]);
            assert!(rt.remote_sources.is_empty());
            assert_eq!(
                sig.sent.iter().filter(|f| f.sub.is_some()).count(),
                1,
                "SetAudioOnly(true) with had_video == false must NOT send an extra SUBSCRIBE after SUBSCRIBE_ACK"
            );
            assert!(rt.subscribe_in_flight.is_none());
        }

        // Scenario 3: non-empty INDEX -> SetAudioOnly(true) with active camera (had_video == true)
        // arrives before SUBSCRIBE_ACK -> MUST send camera-off SUBSCRIBE after SUBSCRIBE_ACK.
        {
            let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
            let (mut rt, _bg_rx) = make_runtime(&creds, &upd_tx);
            let mut sig = RecordingSignal::default();
            let rtc = RecordingRtc::default();
            let mut cfg = HuddleAudioConfig::default();
            let mut snap = HuddleSessionSnapshot {
                video: true,
                ..Default::default()
            };

            apply_index_frame(&non_empty_index(), &cfg, &snap, &rtc, &mut sig, &mut rt).await;
            assert_eq!(sig.sent.len(), 1);
            assert!(rt.subscribe_in_flight.is_some());

            handle_control(
                Some(HuddleControl::SetAudioOnly(true)),
                &mut cfg,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
            )
            .await;
            assert!(snap.audio_only);
            assert!(!snap.video);
            assert!(rt.pending_resubscribe);
            assert!(rt.pending_camera_resubscribe);

            let exit = handle_signal_frame(
                suback_for_stream_7(),
                &mut cfg,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
                true,
            )
            .await;
            assert!(exit.is_none());

            assert!(
                sig.sent.iter().any(|f| f.remote_video_update.is_some()),
                "deferred REMOTE_VIDEO_UPDATE must fire after SUBSCRIBE_ACK"
            );
            assert_eq!(
                sig.sent.iter().filter(|f| f.sub.is_some()).count(),
                2,
                "SetAudioOnly(true) with had_video == true must send camera-off SUBSCRIBE after SUBSCRIBE_ACK"
            );
            assert!(!rt.pending_camera_resubscribe);
            assert!(rt.subscribe_in_flight.is_some());
        }
    }

    #[tokio::test]
    async fn failed_subscribe_send_in_apply_index_frame_returns_reconnect_exit() {
        let creds = test_creds();
        let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
        let (mut rt, _bg_rx) = make_runtime(&creds, &upd_tx);
        let mut sig = RecordingSignal {
            fail_subscribe: true,
            ..Default::default()
        };
        let rtc = RecordingRtc::default();
        let mut cfg = HuddleAudioConfig::default();
        let mut snap = HuddleSessionSnapshot {
            phase: HuddlePhase::Connected,
            ..Default::default()
        };

        let exit =
            apply_index_frame(&non_empty_index(), &cfg, &snap, &rtc, &mut sig, &mut rt).await;
        assert!(
            matches!(
                exit,
                Some(LoopExit::Reconnect {
                    err: HuddleError::Signaling(_),
                    was_connected: true,
                })
            ),
            "failed SUBSCRIBE send in apply_index_frame must return Reconnect exit, got {exit:?}"
        );
        assert!(rt.subscribe_in_flight.is_none());
        assert!(rt.remote_sources.is_empty());

        // Through handle_signal_frame, `was_connected` tracks `ever_connected`.
        let frame = SdkSignalFrame {
            index: Some(non_empty_index()),
            ..Default::default()
        };
        let exit_unconnected =
            handle_signal_frame(frame, &mut cfg, &mut snap, &rtc, &mut sig, &mut rt, false).await;
        assert!(
            matches!(
                exit_unconnected,
                Some(LoopExit::Reconnect {
                    err: HuddleError::Signaling(_),
                    was_connected: false,
                })
            ),
            "handle_signal_frame must preserve ever_connected=false, got {exit_unconnected:?}"
        );
    }

    #[tokio::test]
    async fn failed_subscribe_send_in_set_camera_returns_reconnect_exit() {
        let creds = test_creds();
        // 1. SetCamera { enabled: false } sends camera-off SUBSCRIBE directly inside handle_control.
        {
            let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
            let (mut rt, _bg_rx) = make_runtime(&creds, &upd_tx);
            let mut sig = RecordingSignal {
                fail_subscribe: true,
                ..Default::default()
            };
            let rtc = RecordingRtc::default();
            let mut cfg = HuddleAudioConfig::default();
            let mut snap = HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                video: true,
                ..Default::default()
            };

            let exit = handle_control(
                Some(HuddleControl::SetCamera {
                    enabled: false,
                    device_index: None,
                    blur: false,
                }),
                &mut cfg,
                &mut snap,
                &rtc,
                &mut sig,
                &mut rt,
            )
            .await;
            assert!(
                matches!(
                    exit,
                    Some(LoopExit::Reconnect {
                        err: HuddleError::Signaling(_),
                        ..
                    })
                ),
                "failed camera-off SUBSCRIBE in SetCamera must return Reconnect exit, got {exit:?}"
            );
            assert!(rt.subscribe_in_flight.is_none());
        }

        // 2. SetCamera { enabled: true } sends camera-on SUBSCRIBE when BackgroundDone::CameraStart lands.
        {
            let (upd_tx, _upd_rx) = mpsc::unbounded_channel();
            let (mut rt, mut bg_rx) = make_runtime(&creds, &upd_tx);
            let mut sig = RecordingSignal {
                fail_subscribe: true,
                ..Default::default()
            };
            let rtc = RecordingRtc::default();
            let mut cfg = HuddleAudioConfig::default();
            let mut snap = HuddleSessionSnapshot {
                phase: HuddlePhase::Connected,
                ..Default::default()
            };

            let start_exit = handle_control(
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
            assert!(start_exit.is_none());

            let done = tokio::time::timeout(Duration::from_secs(2), bg_rx.recv())
                .await
                .expect("timed out waiting for CameraStart")
                .expect("bg_done_tx closed");
            let done_exit = super::super::background::apply_background_done_with_exit(
                done, &mut cfg, &mut snap, &rtc, &mut sig, &mut rt,
            )
            .await;
            assert!(
                matches!(
                    done_exit,
                    Some(LoopExit::Reconnect {
                        err: HuddleError::Signaling(_),
                        ..
                    })
                ),
                "failed camera-on SUBSCRIBE in CameraStart must return Reconnect exit, got {done_exit:?}"
            );
            assert!(rt.subscribe_in_flight.is_none());
        }
    }
}
