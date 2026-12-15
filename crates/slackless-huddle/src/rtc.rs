//! `webrtc-rs` PeerConnection configured specifically for Amazon Chime SDK's SFU constraints:
//! - Offer `SRTP_AES128_CM_HMAC_SHA1_80` first and exclude `AEAD_AES_256_GCM`
//! - Enforce `RTCIceTransportPolicy::Relay`
//! - Use UDP-only TURN URIs from `JOIN_ACK` (`turn:...?transport=udp`)
//! - Opus 48kHz without RED (RFC 2198) + BUNDLEd `recvonly` video placeholder
//! - Full non-trickle SDP offer gathering

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rtc::interceptor::{
    Attribute, AttributedPacket, Interceptor, Packet as InterceptorPacket, Slot, StreamInfo,
    TaggedPacket,
};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_AV1, MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine,
};
use rtc::peer_connection::event::RTCPeerConnectionIceEvent;
use rtc::peer_connection::transport::RTCIceCandidateType;
use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RTCRtpHeaderExtensionCapability, RtpCodecKind,
};
use rtc::rtp_transceiver::{PayloadType, RTCRtpTransceiverId};
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, RTCIceServer, RTCIceTransportPolicy, RTCPeerConnectionState,
    RTCSessionDescription, Registry, SettingEngine, SettingEngineBuilder, SrtpProtectionProfile,
    register_default_interceptors,
};
use webrtc::rtp_transceiver::{
    RTCRtpTransceiverDirection, RTCRtpTransceiverInit, RtpSender, RtpTransceiver,
};

use crate::proto::SdkTurnCredentials;
use crate::signaling::{ClientMetricsSnapshot, PLACEHOLDER_STUN_RTT_MS};
use crate::{HuddleError, Result};

const OPUS_PAYLOAD_TYPE: PayloadType = 111;
const AV1_PAYLOAD_TYPE: PayloadType = 45;
const AV1_RTX_PAYLOAD_TYPE: PayloadType = 46;
const H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE: PayloadType = 102;
const H264_CONSTRAINED_BASELINE_RTX_PAYLOAD_TYPE: PayloadType = 103;
const H264_PAYLOAD_TYPE: PayloadType = 108;
const H264_RTX_PAYLOAD_TYPE: PayloadType = 109;
const H264_MAIN_PAYLOAD_TYPE: PayloadType = 114;
const H264_MAIN_RTX_PAYLOAD_TYPE: PayloadType = 115;
const H264_HIGH_PAYLOAD_TYPE: PayloadType = 122;
const H264_HIGH_RTX_PAYLOAD_TYPE: PayloadType = 123;
const H264_CONSTRAINED_HIGH_PAYLOAD_TYPE: PayloadType = 124;
const H264_CONSTRAINED_HIGH_RTX_PAYLOAD_TYPE: PayloadType = 125;
const H264_CONSTRAINED_BASELINE_FMTP_LINE: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f";
const H264_FMTP_LINE: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f";
const H264_MAIN_FMTP_LINE: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f";
const H264_HIGH_FMTP_LINE: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f";
const H264_CONSTRAINED_HIGH_FMTP_LINE: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f";
const OPUS_FMTP_LINE: &str = "minptime=10;useinbandfec=1";

fn fallback_video_mime_for_payload_type(pt: u8) -> &'static str {
    match pt {
        AV1_PAYLOAD_TYPE => MIME_TYPE_AV1,
        H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE
        | H264_PAYLOAD_TYPE
        | H264_MAIN_PAYLOAD_TYPE
        | H264_HIGH_PAYLOAD_TYPE
        | H264_CONSTRAINED_HIGH_PAYLOAD_TYPE => MIME_TYPE_H264,
        _ => "",
    }
}

/// Primary outbound H.264 profile matching our active encoder:
/// - macOS VideoToolbox encodes High Profile (CABAC, `64001f`).
/// - Portable OpenH264 encodes Constrained Baseline (`42e01f`).
fn outbound_h264_profile(caps: crate::backend::MediaCapabilities) -> (PayloadType, &'static str) {
    if caps.hw_h264_encode {
        (H264_HIGH_PAYLOAD_TYPE, H264_HIGH_FMTP_LINE)
    } else {
        (
            H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE,
            H264_CONSTRAINED_BASELINE_FMTP_LINE,
        )
    }
}

/// Choose the negotiated outbound H.264 payload type whose `profile-level-id` best matches our
/// active H.264 encoder, falling back to any negotiated `video/H264` codec.
fn select_outbound_h264_payload_type(
    codecs: &[RTCRtpCodecParameters],
    hw_h264_encode: bool,
) -> Option<PayloadType> {
    let preferred_prefixes: &[&str] = if hw_h264_encode {
        &[
            "profile-level-id=6400",
            "profile-level-id=640c",
            "profile-level-id=4d00",
            "profile-level-id=42e0",
            "profile-level-id=4200",
        ]
    } else {
        &["profile-level-id=42e0", "profile-level-id=4200"]
    };
    for prefix in preferred_prefixes {
        if let Some(c) = codecs.iter().find(|c| {
            c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264)
                && c.rtp_codec
                    .sdp_fmtp_line
                    .to_ascii_lowercase()
                    .contains(prefix)
        }) {
            return Some(c.payload_type);
        }
    }
    codecs
        .iter()
        .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264))
        .or_else(|| codecs.first())
        .map(|c| c.payload_type)
}

/// Normalize a Chime `SUBSCRIBE_ACK` SDP answer before handing it to `webrtc 0.21` / `rtc 0.21`:
/// 1. Every receivable (`sendonly` / `sendrecv`) audio/video m-section must carry a valid 2-token
///    `a=msid:<stream> <track>` BEFORE any `a=ssrc:` lines. Without it, `rtc`'s sequential SDP
///    parser leaves `track_id == ""`, which causes `webrtc 0.21`'s `track_remote_events_tx` map
///    (keyed by `track_id`) to collide mid-2+ video tracks with mid-0 audio and silently skip
///    `on_track`.
/// 2. If a receivable m-section omits `a=ssrc:` (relying on `ack.tracks` + `sdes:mid`), `rtc 0.21`
///    either rejects `set_remote_description` with `ErrRTPReceiverForSSRCTrackStreamNotFound` or
///    drops inbound packets because `bind_by_rid` requires non-empty `rid`. Injecting the SSRC
///    from `mid_to_ssrc` (populated from `SUBSCRIBE_ACK.tracks`) binds the receiver cleanly.
///
/// The helper is idempotent and leaves sections that already declare valid `a=msid:` and `a=ssrc:`
/// untouched.
pub fn normalize_chime_sdp_answer(sdp_answer: &str, mid_to_ssrc: &HashMap<String, u32>) -> String {
    if sdp_answer.is_empty() {
        return String::new();
    }
    let sep = if sdp_answer.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let trailing_newline = sdp_answer.ends_with('\n');
    let raw_lines: Vec<&str> = sdp_answer.lines().collect();

    let mut sections: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in raw_lines {
        if line.starts_with("m=") && !current.is_empty() {
            sections.push(std::mem::take(&mut current));
        }
        current.push(line.to_owned());
    }
    if !current.is_empty() {
        sections.push(current);
    }

    for section in &mut sections {
        let Some(first) = section.first() else {
            continue;
        };
        if !(first.starts_with("m=audio ") || first.starts_with("m=video ")) {
            continue;
        }
        let mut mid: Option<String> = None;
        let mut mid_idx: Option<usize> = None;
        let mut is_recv_or_inactive = false;
        let mut repair_ssrcs: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut ssrcs: Vec<u32> = Vec::new();
        let mut has_rid = false;
        let mut existing_msid: Option<(String, String)> = None;

        for (idx, line) in section.iter().enumerate() {
            if let Some(m) = line.strip_prefix("a=mid:") {
                let trimmed = m.trim();
                if !trimmed.is_empty() {
                    mid = Some(trimmed.to_owned());
                    mid_idx = Some(idx);
                }
            } else if line == "a=recvonly" || line == "a=inactive" {
                is_recv_or_inactive = true;
            } else if line.starts_with("a=rid:") {
                has_rid = true;
            } else if let Some(group_val) = line.strip_prefix("a=ssrc-group:") {
                let parts: Vec<&str> = group_val.split(' ').collect();
                if parts.len() == 3
                    && matches!(parts[0], "FID" | "FEC-FR")
                    && let Ok(repair) = parts[2].parse::<u32>()
                {
                    repair_ssrcs.insert(repair);
                }
            } else if let Some(msid_val) = line.strip_prefix("a=msid:") {
                let mut parts = msid_val.split(' ');
                if let (Some(sid), Some(tid), None) = (parts.next(), parts.next(), parts.next())
                    && !sid.is_empty()
                    && !tid.is_empty()
                {
                    existing_msid = Some((sid.to_owned(), tid.to_owned()));
                }
            } else if let Some(ssrc_val) = line.strip_prefix("a=ssrc:") {
                let parts: Vec<&str> = ssrc_val.split(' ').collect();
                if let Ok(ssrc) = parts[0].parse::<u32>() {
                    ssrcs.push(ssrc);
                }
                if parts.len() == 3
                    && let Some(sid) = parts[1].strip_prefix("msid:")
                    && !sid.is_empty()
                    && !parts[2].is_empty()
                    && existing_msid.is_none()
                {
                    existing_msid = Some((sid.to_owned(), parts[2].to_owned()));
                }
            }
        }
        let has_primary_ssrc = ssrcs.iter().any(|s| !repair_ssrcs.contains(s));

        if is_recv_or_inactive || has_rid {
            continue;
        }
        let (Some(mid), Some(mid_idx)) = (mid, mid_idx) else {
            continue;
        };

        let inject_ssrc = if !has_primary_ssrc {
            mid_to_ssrc.get(&mid).copied().filter(|&s| s != 0)
        } else {
            None
        };
        if !has_primary_ssrc && inject_ssrc.is_none() {
            // Do not synthesize a bare `a=msid:` without a primary `a=ssrc:`: `rtc-0.21`'s
            // `start_rtp` rejects multi-transceiver tracks that have `a=msid:` and no SSRC with
            // `ErrRTPReceiverForSSRCTrackStreamNotFound`.
            continue;
        }

        let (msid_sid, msid_tid) = if let Some(pair) = existing_msid {
            pair
        } else {
            let sid = format!("chime-stream-{mid}");
            let tid = format!("chime-track-{mid}");
            // Insert BEFORE any `a=ssrc:` lines so `rtc-0.21`'s sequential parser sees non-empty
            // `stream_id` / `track_id` when constructing `TrackDetails`.
            section.insert(mid_idx + 1, format!("a=msid:{sid} {tid}"));
            (sid, tid)
        };

        if let Some(ssrc) = inject_ssrc {
            section.push(format!("a=ssrc:{ssrc} cname:chime-{mid}"));
            section.push(format!("a=ssrc:{ssrc} msid:{msid_sid} {msid_tid}"));
        }
    }

    let mut out = sections
        .into_iter()
        .flatten()
        .collect::<Vec<String>>()
        .join(sep);
    if trailing_newline {
        out.push_str(sep);
    }
    out
}

/// Filter Chime `JOIN_ACK` TURN URIs to UDP-only (`webrtc-rs` does not support TURN-over-TLS/TCP).
pub fn filter_udp_turn_uris(uris: &[String]) -> Vec<String> {
    uris.iter()
        .filter(|u| {
            let lower = u.to_ascii_lowercase();
            if !lower.starts_with("turn:") {
                return false;
            }
            match lower.split_once('?') {
                Some((_, query)) => query
                    .split('&')
                    .filter_map(|kv| kv.strip_prefix("transport="))
                    .all(|val| val == "udp"),
                None => true,
            }
        })
        .cloned()
        .collect()
}

fn turn_uri_host(uri: &str) -> Option<&str> {
    let rest = uri
        .split_once("://")
        .map(|(_, after)| after)
        .or_else(|| uri.strip_prefix("turn:"))
        .or_else(|| uri.strip_prefix("turns:"))?;
    let authority = rest.split(['?', '/']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next()
    } else {
        host_port.split(':').next()
    }
}

/// Select UDP bind addresses for TURN allocation: bind loopback for local test TURN servers and
/// wildcard (`0.0.0.0:0`, which `webrtc 0.21` expands to usable IPv4 interfaces) for remote servers.
fn udp_bind_addrs_for_turn(udp_uris: &[String]) -> Vec<String> {
    let uses_loopback = udp_uris.iter().any(|u| {
        let lower = u.to_ascii_lowercase();
        matches!(
            turn_uri_host(&lower),
            Some("127.0.0.1" | "localhost" | "::1")
        )
    });
    if uses_loopback {
        vec!["127.0.0.1:0".to_owned()]
    } else {
        vec!["0.0.0.0:0".to_owned()]
    }
}

/// Build `SettingEngine` with Chime's mandatory SRTP protection profile order.
pub fn chime_setting_engine() -> SettingEngine {
    // Chime silently drops packets when AEAD_AES_128_GCM is chosen over AES128_CM_SHA1_80,
    // and webrtc-srtp panics on AEAD_AES_256_GCM.
    SettingEngineBuilder::new()
        .with_srtp_protection_profiles(vec![SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_80])
        .build()
}

/// Build the Chime-compatible `MediaEngine` matching official Slack's exact codec order, payload
/// types, RFC 4588 RTX streams, RTCP feedback, and `sdes:mid` RTP header extensions on BOTH audio
/// and video (required for BUNDLEd SFU tracks whose SSRCs arrive dynamically).
pub fn chime_media_engine() -> Result<MediaEngine> {
    chime_media_engine_for_caps(crate::backend::platform_backend().capabilities())
}

fn chime_video_codec_parameters(
    caps: crate::backend::MediaCapabilities,
) -> Vec<RTCRtpCodecParameters> {
    let video_fb = || {
        vec![
            RTCPFeedback {
                typ: "goog-remb".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "transport-cc".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "ccm".to_owned(),
                parameter: "fir".to_owned(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
        ]
    };

    // Register only video codecs we decode natively (`AV1` + `H.264`).
    // Advertise all H.264 profiles our active decoder handles so Chime's SFU matches official
    // Slack's Constrained Baseline (`42e01f`), Main (`4d001f`), High (`64001f`), and Constrained
    // High (`640c1f`) camera/screen streams instead of collapsing `codec_intersection` to Baseline
    // (`42001f`) alone (which causes Chime to withhold incompatible H.264 streams).
    // - HW H.264 decode (macOS VideoToolbox): all 5 profiles (High/Constrained High/Main/CB/B).
    // - SW H.264 decode (OpenH264): Constrained Baseline + Baseline (OpenH264 does not support
    //   High Profile 8x8 transform).
    let av1 = (MIME_TYPE_AV1, AV1_PAYLOAD_TYPE, AV1_RTX_PAYLOAD_TYPE, "");
    let h264_profiles: Vec<(&str, PayloadType, PayloadType, &str)> = if caps.hw_h264_decode {
        if caps.hw_h264_encode {
            vec![
                (
                    MIME_TYPE_H264,
                    H264_HIGH_PAYLOAD_TYPE,
                    H264_HIGH_RTX_PAYLOAD_TYPE,
                    H264_HIGH_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_CONSTRAINED_HIGH_PAYLOAD_TYPE,
                    H264_CONSTRAINED_HIGH_RTX_PAYLOAD_TYPE,
                    H264_CONSTRAINED_HIGH_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_MAIN_PAYLOAD_TYPE,
                    H264_MAIN_RTX_PAYLOAD_TYPE,
                    H264_MAIN_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE,
                    H264_CONSTRAINED_BASELINE_RTX_PAYLOAD_TYPE,
                    H264_CONSTRAINED_BASELINE_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_PAYLOAD_TYPE,
                    H264_RTX_PAYLOAD_TYPE,
                    H264_FMTP_LINE,
                ),
            ]
        } else {
            vec![
                (
                    MIME_TYPE_H264,
                    H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE,
                    H264_CONSTRAINED_BASELINE_RTX_PAYLOAD_TYPE,
                    H264_CONSTRAINED_BASELINE_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_PAYLOAD_TYPE,
                    H264_RTX_PAYLOAD_TYPE,
                    H264_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_MAIN_PAYLOAD_TYPE,
                    H264_MAIN_RTX_PAYLOAD_TYPE,
                    H264_MAIN_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_HIGH_PAYLOAD_TYPE,
                    H264_HIGH_RTX_PAYLOAD_TYPE,
                    H264_HIGH_FMTP_LINE,
                ),
                (
                    MIME_TYPE_H264,
                    H264_CONSTRAINED_HIGH_PAYLOAD_TYPE,
                    H264_CONSTRAINED_HIGH_RTX_PAYLOAD_TYPE,
                    H264_CONSTRAINED_HIGH_FMTP_LINE,
                ),
            ]
        }
    } else {
        vec![
            (
                MIME_TYPE_H264,
                H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE,
                H264_CONSTRAINED_BASELINE_RTX_PAYLOAD_TYPE,
                H264_CONSTRAINED_BASELINE_FMTP_LINE,
            ),
            (
                MIME_TYPE_H264,
                H264_PAYLOAD_TYPE,
                H264_RTX_PAYLOAD_TYPE,
                H264_FMTP_LINE,
            ),
        ]
    };

    // Codec order adapts dynamically to runtime hardware capabilities (never assumes M3+):
    // - M3/M4 Macs (`hw_av1_decode == true`): AV1 first (both AV1 & H.264 decode in HW).
    // - M1/M2 Macs (`hw_h264_decode && !hw_av1_decode`): H.264 first so peers prefer HW-decoded
    //   H.264 while still allowing seamless `rav1d` fallback when Chime forces AV1.
    let mut ordered = Vec::with_capacity(h264_profiles.len() + 1);
    if caps.prefer_h264_over_av1() {
        ordered.extend(h264_profiles);
        ordered.push(av1);
    } else {
        ordered.push(av1);
        ordered.extend(h264_profiles);
    }

    let mut params = Vec::with_capacity(ordered.len() * 2);
    for &(mime, pt, _, fmtp) in &ordered {
        params.push(RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: mime.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: video_fb(),
            },
            payload_type: pt,
        });
    }
    for &(_, primary, rtx_pt, _) in &ordered {
        params.push(RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "video/rtx".to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: format!("apt={primary}"),
                rtcp_feedback: Vec::new(),
            },
            payload_type: rtx_pt,
        });
    }
    params
}

/// Build the Chime-compatible `MediaEngine` for explicit [`crate::backend::MediaCapabilities`]
/// (deterministically selecting AV1-first vs H.264-first video codec ordering).
pub fn chime_media_engine_for_caps(caps: crate::backend::MediaCapabilities) -> Result<MediaEngine> {
    let mut m = MediaEngine::default();
    m.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: OPUS_FMTP_LINE.to_owned(),
                rtcp_feedback: vec![RTCPFeedback {
                    typ: "transport-cc".to_owned(),
                    parameter: String::new(),
                }],
            },
            payload_type: OPUS_PAYLOAD_TYPE,
        },
        RtpCodecKind::Audio,
    )
    .map_err(|e| HuddleError::WebRtc(e.to_string()))?;

    for codec in chime_video_codec_parameters(caps) {
        m.register_codec(codec, RtpCodecKind::Video)
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
    }

    for (uri, kind) in [
        ("urn:ietf:params:rtp-hdrext:sdes:mid", RtpCodecKind::Audio),
        ("urn:ietf:params:rtp-hdrext:sdes:mid", RtpCodecKind::Video),
        (
            "urn:ietf:params:rtp-hdrext:ssrc-audio-level",
            RtpCodecKind::Audio,
        ),
        (
            "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time",
            RtpCodecKind::Audio,
        ),
        (
            "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time",
            RtpCodecKind::Video,
        ),
        (
            "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
            RtpCodecKind::Audio,
        ),
        (
            "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
            RtpCodecKind::Video,
        ),
    ] {
        m.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: uri.to_owned(),
            },
            kind,
            None,
        )
        .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
    }

    Ok(m)
}

/// Inbound RTCP feedback received on an outbound local video `RtpSender`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoSenderFeedback {
    /// Remote SFU/viewer requested an immediate IDR keyframe (RTCP PLI or FIR).
    ForceKeyframe,
    /// Remote SFU/viewer estimated available uplink bandwidth in bits per second (RTCP REMB).
    TargetBitrateBps(u32),
}

/// Classify an inbound RTCP packet on an outbound video sender into [`VideoSenderFeedback`].
pub(crate) fn classify_rtcp_video_feedback(
    pkt: &dyn rtc::rtcp::Packet,
) -> Option<VideoSenderFeedback> {
    let any = pkt.as_any();
    if any.downcast_ref::<PictureLossIndication>().is_some()
        || any.downcast_ref::<FullIntraRequest>().is_some()
    {
        Some(VideoSenderFeedback::ForceKeyframe)
    } else if let Some(remb) = any.downcast_ref::<ReceiverEstimatedMaximumBitrate>() {
        if !remb.bitrate.is_finite() {
            return None;
        }
        let bps = remb.bitrate.clamp(100_000.0, 10_000_000.0) as u32;
        Some(VideoSenderFeedback::TargetBitrateBps(bps))
    } else {
        None
    }
}

/// Application-most interceptor that marks inbound video feedback RTCP (`PLI`, `FIR`, `REMB`) with
/// [`Attribute::DeliverToApplication`] so `webrtc 0.21` surfaces them via `TrackLocal::poll`.
///
/// In `webrtc 0.21`, inbound RTCP stops at the end of the interceptor chain unless an interceptor
/// explicitly marks packets for application delivery.
#[derive(Default)]
struct VideoFeedbackRtcpInterceptor {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for VideoFeedbackRtcpInterceptor {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> std::result::Result<(), Self::Error> {
        if let InterceptorPacket::Rtcp(packets) = &msg.message.packet {
            for pkt in packets {
                if classify_rtcp_video_feedback(pkt.as_ref()).is_some() {
                    let mut attributes = msg.message.attributes.clone();
                    attributes.push(Attribute::DeliverToApplication);
                    self.read_queue.push_back(TaggedPacket {
                        now: msg.now,
                        transport: msg.transport,
                        message: AttributedPacket {
                            attributes,
                            packet: InterceptorPacket::Rtcp(vec![pkt.clone()]),
                        },
                    });
                }
            }
            return Ok(());
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> std::result::Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for VideoFeedbackRtcpInterceptor {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// One inbound RTP packet read from a remote Opus audio track.
#[derive(Debug, Clone)]
pub struct InboundAudioPacket {
    pub ssrc: u32,
    pub seq: u16,
    /// RTP timestamp (48 kHz samples).
    pub timestamp: u32,
    pub marker: bool,
    /// Opus payload. Empty for a padding-only packet: Chime follows every 20 ms frame with a few
    /// of them (transport-cc bandwidth probing) that reuse the frame's timestamp but take their
    /// own sequence numbers, so they are neither media nor loss.
    pub payload: Bytes,
    /// When the packet was read from the track.
    pub arrival: Instant,
}

/// One inbound RTP video packet read from a remote Chime video/content track. `mid` and
/// `mime_type` are resolved once per track and shared by its packets.
#[derive(Debug, Clone)]
pub struct InboundVideoPacket {
    pub ssrc: u32,
    pub mid: Arc<str>,
    pub mime_type: Arc<str>,
    pub seq: u16,
    pub payload: Bytes,
    pub marker: bool,
}

/// Monotonic RTP packet/byte totals, recorded by the track tasks and read by the session loop,
/// which also takes per-second deltas from them for Chime's `CLIENT_METRIC`.
#[derive(Default)]
struct TrafficCounters {
    packets: AtomicU64,
    bytes: AtomicU64,
    reported_packets: AtomicU64,
    reported_bytes: AtomicU64,
}

impl TrafficCounters {
    fn record(&self, bytes: usize) {
        self.packets.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn packets(&self) -> u64 {
        self.packets.load(Ordering::Relaxed)
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Packets and bytes recorded since the previous call.
    fn take_delta(&self) -> (u64, u64) {
        let (packets, bytes) = (self.packets(), self.bytes());
        (
            packets.saturating_sub(self.reported_packets.swap(packets, Ordering::Relaxed)),
            bytes.saturating_sub(self.reported_bytes.swap(bytes, Ordering::Relaxed)),
        )
    }
}

struct ChimePeerHandler {
    pc: Arc<OnceLock<Weak<dyn PeerConnection>>>,
    inbound_opus_tx: mpsc::UnboundedSender<InboundAudioPacket>,
    inbound_video_tx: mpsc::UnboundedSender<InboundVideoPacket>,
    state_tx: mpsc::UnboundedSender<RTCPeerConnectionState>,
    connection_state: Arc<StdMutex<RTCPeerConnectionState>>,
    gather_complete_tx: watch::Sender<u64>,
    relay_candidate_tx: watch::Sender<u64>,
    remote_tracks: Arc<StdMutex<HashMap<u32, Arc<dyn TrackRemote>>>>,
    received: Arc<TrafficCounters>,
}

async fn resolve_track_mid(
    pc_cell: &OnceLock<Weak<dyn PeerConnection>>,
    receiver_id: Option<rtc::rtp_transceiver::RTCRtpReceiverId>,
    track_id: &str,
) -> String {
    let Some(pc) = pc_cell.get().and_then(Weak::upgrade) else {
        return String::new();
    };
    let transceivers = pc.get_transceivers().await;
    if let Some(rx_id) = receiver_id {
        let tid: RTCRtpTransceiverId = rx_id.into();
        if let Some(t) = transceivers.iter().find(|t| t.id() == tid) {
            return t.mid().await.ok().flatten().unwrap_or_default();
        }
    }
    for t in transceivers {
        if let Ok(Some(receiver)) = t.receiver().await
            && receiver.track().track_id().await == track_id
        {
            return t.mid().await.ok().flatten().unwrap_or_default();
        }
    }
    String::new()
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for ChimePeerHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if event.candidate.typ == RTCIceCandidateType::Relay {
            self.relay_candidate_tx
                .send_modify(|seq| *seq = seq.wrapping_add(1));
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gather_complete_tx
                .send_modify(|seq| *seq = seq.wrapping_add(1));
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if let Ok(mut guard) = self.connection_state.lock() {
            *guard = state;
        }
        crate::flight_recorder::record_global(crate::flight_recorder::FlightEvent::PeerState {
            state: format!("{state:?}"),
        });
        let _ = self.state_tx.send(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let audio_tx = self.inbound_opus_tx.clone();
        let video_tx = self.inbound_video_tx.clone();
        let pc_cell = Arc::clone(&self.pc);
        let remote_tracks = Arc::clone(&self.remote_tracks);
        let received = Arc::clone(&self.received);

        tokio::spawn(async move {
            match track.kind().await {
                RtpCodecKind::Audio => {
                    while let Some(evt) = track.poll().await {
                        match evt {
                            TrackRemoteEvent::OnRtpPacket(rtp) => {
                                if !rtp.payload.is_empty() {
                                    received.record(rtp.payload.len());
                                }
                                // Keep polling when nobody listens (the `#content` peer, session
                                // teardown): an unpolled track backs up the driver, which then
                                // logs an error for every packet.
                                let _ = audio_tx.send(InboundAudioPacket {
                                    ssrc: rtp.header.ssrc,
                                    seq: rtp.header.sequence_number,
                                    timestamp: rtp.header.timestamp,
                                    marker: rtp.header.marker,
                                    payload: rtp.payload,
                                    arrival: Instant::now(),
                                });
                            }
                            TrackRemoteEvent::OnEnded | TrackRemoteEvent::OnError => break,
                            _ => {}
                        }
                    }
                }
                RtpCodecKind::Video => {
                    let mut ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
                    let track_id = track.track_id().await;
                    let mut mime_type: Arc<str> = if ssrc != 0 {
                        track
                            .codec(ssrc)
                            .await
                            .map(|c| c.mime_type)
                            .unwrap_or_default()
                            .into()
                    } else {
                        Arc::from("")
                    };
                    let mut mid: Arc<str> =
                        resolve_track_mid(&pc_cell, None, &track_id).await.into();
                    if ssrc != 0
                        && let Ok(mut map) = remote_tracks.lock()
                    {
                        map.insert(ssrc, Arc::clone(&track));
                    }
                    let mut logged_attach = false;
                    let mut logged_first_pkt = false;

                    while let Some(evt) = track.poll().await {
                        match evt {
                            TrackRemoteEvent::OnOpen(init) => {
                                if init.ssrc != 0 {
                                    if init.ssrc != ssrc
                                        && let Ok(mut map) = remote_tracks.lock()
                                    {
                                        if ssrc != 0 {
                                            map.remove(&ssrc);
                                        }
                                        map.insert(init.ssrc, Arc::clone(&track));
                                    } else if let Ok(mut map) = remote_tracks.lock() {
                                        map.insert(init.ssrc, Arc::clone(&track));
                                    }
                                    ssrc = init.ssrc;
                                    // Always refresh `mime_type` on `OnOpen`: a reused receive
                                    // transceiver (`mid:2+`) may switch codec (e.g. H.264 <-> AV1)
                                    // when a new remote stream attaches.
                                    if let Some(c) = track.codec(ssrc).await
                                        && !c.mime_type.is_empty()
                                    {
                                        mime_type = c.mime_type.into();
                                    }
                                }
                                if mid.is_empty() {
                                    mid = resolve_track_mid(
                                        &pc_cell,
                                        Some(init.receiver_id),
                                        &track_id,
                                    )
                                    .await
                                    .into();
                                }
                                if !logged_attach {
                                    logged_attach = true;
                                    crate::flight_recorder::record_global(
                                        crate::flight_recorder::FlightEvent::RemoteTrackAttached {
                                            ssrc,
                                            mid: mid.to_string(),
                                            track_id: track_id.clone(),
                                            mime: mime_type.to_string(),
                                            pt: None,
                                            source: "on_open".to_owned(),
                                        },
                                    );
                                    tracing::info!(
                                        ssrc,
                                        mid = %mid,
                                        track_id = %track_id,
                                        mime = %mime_type,
                                        "remote video track attached"
                                    );
                                }
                            }
                            TrackRemoteEvent::OnRtpPacket(rtp) => {
                                if rtp.payload.is_empty() {
                                    continue;
                                }
                                let pkt_ssrc = rtp.header.ssrc;
                                if pkt_ssrc != 0 && pkt_ssrc != ssrc {
                                    if let Ok(mut map) = remote_tracks.lock() {
                                        if ssrc != 0 {
                                            map.remove(&ssrc);
                                        }
                                        map.insert(pkt_ssrc, Arc::clone(&track));
                                    }
                                    ssrc = pkt_ssrc;
                                    mime_type = track
                                        .codec(ssrc)
                                        .await
                                        .map(|c| c.mime_type)
                                        .unwrap_or_default()
                                        .into();
                                } else if mime_type.is_empty() && ssrc != 0 {
                                    mime_type = track
                                        .codec(ssrc)
                                        .await
                                        .map(|c| c.mime_type)
                                        .unwrap_or_default()
                                        .into();
                                }
                                if mime_type.is_empty() {
                                    let fallback = fallback_video_mime_for_payload_type(
                                        rtp.header.payload_type,
                                    );
                                    if !fallback.is_empty() {
                                        mime_type = Arc::from(fallback);
                                    }
                                }
                                if mid.is_empty() {
                                    let resolved =
                                        resolve_track_mid(&pc_cell, None, &track_id).await;
                                    if !resolved.is_empty() {
                                        mid = resolved.into();
                                    }
                                }
                                if !logged_attach {
                                    logged_attach = true;
                                    crate::flight_recorder::record_global(
                                        crate::flight_recorder::FlightEvent::RemoteTrackAttached {
                                            ssrc,
                                            mid: mid.to_string(),
                                            track_id: track_id.clone(),
                                            mime: mime_type.to_string(),
                                            pt: Some(rtp.header.payload_type),
                                            source: "first_rtp".to_owned(),
                                        },
                                    );
                                    tracing::info!(
                                        ssrc,
                                        mid = %mid,
                                        track_id = %track_id,
                                        mime = %mime_type,
                                        pt = rtp.header.payload_type,
                                        "remote video track attached"
                                    );
                                }
                                if !logged_first_pkt {
                                    logged_first_pkt = true;
                                    crate::flight_recorder::record_global(
                                        crate::flight_recorder::FlightEvent::RemoteFirstPacket {
                                            ssrc,
                                            mid: mid.to_string(),
                                            mime: mime_type.to_string(),
                                            pt: rtp.header.payload_type,
                                            seq: rtp.header.sequence_number,
                                            marker: rtp.header.marker,
                                            bytes: rtp.payload.len(),
                                        },
                                    );
                                    tracing::info!(
                                        ssrc,
                                        mid = %mid,
                                        mime = %mime_type,
                                        seq = rtp.header.sequence_number,
                                        marker = rtp.header.marker,
                                        bytes = rtp.payload.len(),
                                        "received first RTP video packet"
                                    );
                                }
                                received.record(rtp.payload.len());
                                // As for audio: keep the track drained even without a consumer.
                                if video_tx.is_closed() {
                                    continue;
                                }
                                let _ = video_tx.send(InboundVideoPacket {
                                    ssrc,
                                    mid: Arc::clone(&mid),
                                    mime_type: Arc::clone(&mime_type),
                                    seq: rtp.header.sequence_number,
                                    payload: rtp.payload,
                                    marker: rtp.header.marker,
                                });
                            }
                            TrackRemoteEvent::OnEnded | TrackRemoteEvent::OnError => break,
                            _ => {}
                        }
                    }
                    if ssrc != 0
                        && let Ok(mut map) = remote_tracks.lock()
                    {
                        map.remove(&ssrc);
                    }
                    tracing::info!(ssrc, mid = %mid, "remote video track ended");
                }
                _ => {}
            }
        });
    }
}

/// Active `webrtc-rs` connection wired to Chime's TURN SFU.
pub struct ChimeRtcPeer {
    pc: Arc<dyn PeerConnection>,
    audio_track: Arc<TrackLocalStaticSample>,
    audio_sender: Arc<dyn RtpSender>,
    audio_ssrc: u32,
    audio_payload_type: Arc<AtomicU8>,
    video_track: Arc<TrackLocalStaticSample>,
    video_sender: Arc<dyn RtpSender>,
    video_ssrc: u32,
    video_payload_type: Arc<AtomicU8>,
    hw_h264_encode: bool,
    receive_video_transceivers: AsyncMutex<Vec<Arc<dyn RtpTransceiver>>>,
    connection_state: Arc<StdMutex<RTCPeerConnectionState>>,
    gather_complete_tx: watch::Sender<u64>,
    relay_candidate_tx: watch::Sender<u64>,
    remote_tracks: Arc<StdMutex<HashMap<u32, Arc<dyn TrackRemote>>>>,
    sent: Arc<TrafficCounters>,
    received: Arc<TrafficCounters>,
}

fn non_zero_random_ssrc() -> u32 {
    loop {
        let ssrc = rand::random::<u32>();
        if ssrc != 0 {
            return ssrc;
        }
    }
}

impl ChimeRtcPeer {
    /// Create the PeerConnection with relay-only UDP TURN credentials from `JOIN_ACK`.
    pub async fn new(
        turn: &SdkTurnCredentials,
        inbound_opus_tx: mpsc::UnboundedSender<InboundAudioPacket>,
        inbound_video_tx: mpsc::UnboundedSender<InboundVideoPacket>,
        state_tx: mpsc::UnboundedSender<RTCPeerConnectionState>,
    ) -> Result<Self> {
        let udp_uris = filter_udp_turn_uris(&turn.uris);
        if udp_uris.is_empty() {
            return Err(HuddleError::WebRtc(
                "JOIN_ACK returned no UDP TURN URIs".to_owned(),
            ));
        }

        let udp_bind_addrs = udp_bind_addrs_for_turn(&udp_uris);
        let mut media = chime_media_engine()?;
        let registry = register_default_interceptors(Registry::new(), &mut media)
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?
            .with(Slot::from(14_000), VideoFeedbackRtcpInterceptor::default());

        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(vec![RTCIceServer {
                urls: udp_uris,
                username: turn.username.clone().unwrap_or_default(),
                credential: turn.password.clone().unwrap_or_default(),
            }])
            .with_ice_transport_policy(RTCIceTransportPolicy::Relay)
            .build();

        let pc_cell: Arc<OnceLock<Weak<dyn PeerConnection>>> = Arc::new(OnceLock::new());
        let connection_state = Arc::new(StdMutex::new(RTCPeerConnectionState::New));
        let (gather_complete_tx, _) = watch::channel(0u64);
        let (relay_candidate_tx, _) = watch::channel(0u64);
        let remote_tracks: Arc<StdMutex<HashMap<u32, Arc<dyn TrackRemote>>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let received = Arc::new(TrafficCounters::default());

        let handler = Arc::new(ChimePeerHandler {
            pc: Arc::clone(&pc_cell),
            inbound_opus_tx,
            inbound_video_tx,
            state_tx,
            connection_state: Arc::clone(&connection_state),
            gather_complete_tx: gather_complete_tx.clone(),
            relay_candidate_tx: relay_candidate_tx.clone(),
            remote_tracks: Arc::clone(&remote_tracks),
            received: Arc::clone(&received),
        });

        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(chime_setting_engine())
                .with_handler(handler)
                .with_udp_addrs(udp_bind_addrs)
                .build()
                .await
                .map_err(|e| HuddleError::WebRtc(e.to_string()))?,
        );
        let _ = pc_cell.set(Arc::downgrade(&pc));

        let audio_ssrc = non_zero_random_ssrc();
        let audio_track = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "AmazonChimeExpressAudio".to_owned(),
                    "AmazonChimeExpressAudio".to_owned(),
                    "AmazonChimeExpressAudio".to_owned(),
                    RtpCodecKind::Audio,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(audio_ssrc),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_OPUS.to_owned(),
                            clock_rate: 48_000,
                            channels: 2,
                            sdp_fmtp_line: OPUS_FMTP_LINE.to_owned(),
                            rtcp_feedback: Vec::new(),
                        },
                        ..Default::default()
                    }],
                ),
            )
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?,
        );
        let audio_sender = pc
            .add_track(Arc::clone(&audio_track) as Arc<dyn TrackLocal>)
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;

        // Local H.264 video track on mid 1 (official Slack camera slot).
        let caps = crate::backend::platform_backend().capabilities();
        let (default_video_pt, outbound_h264_fmtp) = outbound_h264_profile(caps);
        let video_ssrc = non_zero_random_ssrc();
        let video_track = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "AmazonChimeExpressVideo".to_owned(),
                    "AmazonChimeExpressVideo".to_owned(),
                    "AmazonChimeExpressVideo".to_owned(),
                    RtpCodecKind::Video,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(video_ssrc),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_H264.to_owned(),
                            clock_rate: 90_000,
                            channels: 0,
                            sdp_fmtp_line: outbound_h264_fmtp.to_owned(),
                            rtcp_feedback: Vec::new(),
                        },
                        ..Default::default()
                    }],
                ),
            )
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?,
        );
        let video_sender = pc
            .add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal>)
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;

        // CRITICAL (`webrtc 0.21` / `rtc 0.21`): `add_track` restricts the mid-1 video
        // transceiver's `preferred_codecs` strictly to `video_track`'s outbound codec (`H.264`).
        // Without restoring the full video codec list (`AV1` + `H.264` + RTX) on mid 1, the
        // initial `SUBSCRIBE` offer omits AV1 and other H.264 profiles, Chime's initial answer
        // only negotiates that one profile, and `rtc::MediaEngine::update_from_remote_description`
        // permanently erases the rest from `negotiated_video_codecs` — breaking mid-2+ remote
        // screen shares and cameras!
        let full_video_codecs = chime_video_codec_parameters(caps);
        let video_tid: RTCRtpTransceiverId = video_sender.id().into();
        for transceiver in pc.get_transceivers().await {
            if transceiver.id() == video_tid {
                transceiver
                    .set_codec_preferences(full_video_codecs.clone())
                    .await
                    .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
            }
        }

        Ok(Self {
            pc,
            audio_track,
            audio_sender,
            audio_ssrc,
            audio_payload_type: Arc::new(AtomicU8::new(OPUS_PAYLOAD_TYPE)),
            video_track,
            video_sender,
            video_ssrc,
            video_payload_type: Arc::new(AtomicU8::new(default_video_pt)),
            hw_h264_encode: caps.hw_h264_encode,
            receive_video_transceivers: AsyncMutex::new(Vec::new()),
            connection_state,
            gather_complete_tx,
            relay_candidate_tx,
            remote_tracks,
            sent: Arc::default(),
            received,
        })
    }

    /// Create a `#content` sender PeerConnection (identical media engine & SRTP profile, audio on
    /// mid 0 and H.264 content video on mid 1). It only sends: whatever Chime sends back on its
    /// tracks is read and discarded.
    pub async fn new_content_sender(
        turn: &SdkTurnCredentials,
        state_tx: mpsc::UnboundedSender<RTCPeerConnectionState>,
    ) -> Result<Self> {
        let (inbound_opus_tx, _) = mpsc::unbounded_channel();
        let (inbound_video_tx, _) = mpsc::unbounded_channel();
        Self::new(turn, inbound_opus_tx, inbound_video_tx, state_tx).await
    }

    /// Ensure at least `count` dedicated `Recvonly` video transceivers exist AFTER the mid-1
    /// camera slot (matching official Slack / Chime SFU expectations for subscribing to remote
    /// cameras and `#content` screen shares), then return the freshly gathered offer SDP and the
    /// assigned `mid` strings for those receive transceivers.
    pub async fn prepare_video_receive_offer(&self, count: usize) -> Result<(String, Vec<String>)> {
        let mut rx_transceivers = self.receive_video_transceivers.lock().await;
        while rx_transceivers.len() < count {
            let transceiver = self
                .pc
                .add_transceiver_from_kind(
                    RtpCodecKind::Video,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Recvonly,
                        streams: Vec::new(),
                        send_encodings: Vec::new(),
                    }),
                )
                .await
                .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
            rx_transceivers.push(transceiver);
        }

        let offer = self.create_gathered_offer().await?;
        let mut mids = Vec::with_capacity(count);
        for (ix, transceiver) in rx_transceivers.iter().take(count).enumerate() {
            let mid = transceiver
                .mid()
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| (ix + 2).to_string());
            mids.push(mid);
        }
        Ok((offer, mids))
    }

    /// Spawn a lightweight RTCP feedback reader on the local outbound video `TrackLocal` so
    /// incoming PLI/FIR trigger instant IDR keyframes (enabling longer 10s GOPs without pulsing)
    /// and incoming REMB smoothly adapts encoder bitrate.
    pub async fn attach_video_feedback(&self, tx: mpsc::UnboundedSender<VideoSenderFeedback>) {
        let track = Arc::clone(&self.video_track);
        tokio::spawn(async move {
            while let Some(evt) = track.poll().await {
                if let TrackLocalEvent::OnRtcpPacket(packets) = evt {
                    for pkt in packets {
                        if let Some(fb) = classify_rtcp_video_feedback(pkt.as_ref())
                            && tx.send(fb).is_err()
                        {
                            return;
                        }
                    }
                }
            }
        });
    }

    /// Send RTCP PLI + FIR to request an immediate keyframe for `media_ssrc` (prevents frozen
    /// screen shares or cameras after packet loss).
    pub async fn request_keyframe(&self, media_ssrc: u32) {
        static FIR_SEQ: AtomicU8 = AtomicU8::new(0);
        let pli = PictureLossIndication {
            sender_ssrc: 0,
            media_ssrc,
        };
        let fir = FullIntraRequest {
            sender_ssrc: 0,
            media_ssrc,
            fir: vec![FirEntry {
                ssrc: media_ssrc,
                sequence_number: FIR_SEQ.fetch_add(1, Ordering::Relaxed),
            }],
        };
        let pkts: Vec<Box<dyn rtc::rtcp::Packet>> = vec![Box::new(pli), Box::new(fir)];

        let remote_track = self
            .remote_tracks
            .lock()
            .ok()
            .and_then(|map| map.get(&media_ssrc).cloned());
        if let Some(track) = remote_track {
            let _ = track.write_rtcp(pkts).await;
        } else {
            let _ = self.video_track.write_rtcp(pkts).await;
        }
    }

    /// Create and fully gather a non-trickle SDP offer containing the relay candidate.
    pub async fn create_gathered_offer(&self) -> Result<String> {
        let offer = self
            .pc
            .create_offer(None)
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;

        // Subscribe before `set_local_description` so fast gathering completion cannot race.
        let mut gather_rx = self.gather_complete_tx.subscribe();
        gather_rx.borrow_and_update();
        let mut relay_rx = self.relay_candidate_tx.subscribe();
        relay_rx.borrow_and_update();

        self.pc
            .set_local_description(offer)
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;

        // Fast path: on renegotiation (or if gathering finished synchronously), the local SDP
        // already carries our TURN relay candidate.
        let already_has_relay = self
            .pc
            .local_description()
            .await
            .is_some_and(|d| d.sdp.contains("typ relay"));
        if !already_has_relay {
            // Wait up to 6s for gathering to complete, or return shortly after the first TURN
            // relay candidate arrives so dead secondary/IPv6 interfaces never stall huddle join.
            tokio::select! {
                _ = gather_rx.changed() => {}
                res = relay_rx.changed() => {
                    if res.is_ok() {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(150),
                            gather_rx.changed(),
                        )
                        .await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(6)) => {}
            }
        }

        let local =
            self.pc.local_description().await.ok_or_else(|| {
                HuddleError::WebRtc("missing local SDP after gathering".to_owned())
            })?;
        if !local.sdp.contains("typ relay") {
            return Err(HuddleError::UdpBlocked);
        }
        Ok(local.sdp)
    }

    /// Apply Chime's `SUBSCRIBE_ACK` SDP answer.
    pub async fn set_remote_answer(&self, sdp_answer: String) -> Result<()> {
        let normalized = normalize_chime_sdp_answer(&sdp_answer, &HashMap::new());
        let answer = RTCSessionDescription::answer(normalized)
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
        self.pc
            .set_remote_description(answer)
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;

        // Update outbound payload types from the negotiated sender parameters so RTP writes
        // match the payload types accepted in Chime's SDP answer.
        if let Ok(params) = self.audio_sender.get_parameters().await
            && let Some(codec) = params.rtp_parameters.codecs.first()
        {
            self.audio_payload_type
                .store(codec.payload_type, Ordering::Relaxed);
        }
        if let Ok(params) = self.video_sender.get_parameters().await
            && let Some(pt) = select_outbound_h264_payload_type(
                &params.rtp_parameters.codecs,
                self.hw_h264_encode,
            )
        {
            self.video_payload_type.store(pt, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Cloneable handle for writing outbound H.264 frames on a dedicated async task without
    /// blocking the main audio/signaling select loop during large IDR keyframe bursts.
    pub fn video_sender(&self) -> VideoTrackSender {
        VideoTrackSender {
            video_track: Arc::clone(&self.video_track),
            video_ssrc: self.video_ssrc,
            video_payload_type: Arc::clone(&self.video_payload_type),
            sent: Arc::clone(&self.sent),
        }
    }

    /// Cloneable handle for writing outbound Opus packets on a dedicated async task, so audio
    /// keeps flowing while the signaling loop is busy.
    pub fn opus_sender(&self) -> OpusTrackSender {
        OpusTrackSender {
            audio_track: Arc::clone(&self.audio_track),
            audio_ssrc: self.audio_ssrc,
            audio_payload_type: Arc::clone(&self.audio_payload_type),
            sent: Arc::clone(&self.sent),
        }
    }

    pub fn connection_state(&self) -> RTCPeerConnectionState {
        self.connection_state
            .lock()
            .map(|guard| *guard)
            .unwrap_or(RTCPeerConnectionState::Closed)
    }

    pub fn total_packets_sent(&self) -> u64 {
        self.sent.packets()
    }

    pub fn total_packets_received(&self) -> u64 {
        self.received.packets()
    }

    pub fn total_bytes_sent(&self) -> u64 {
        self.sent.bytes()
    }

    pub fn total_bytes_received(&self) -> u64 {
        self.received.bytes()
    }

    /// Traffic since the previous call, for Chime's once-a-second `CLIENT_METRIC` frame.
    pub fn take_metrics_snapshot(&self, local_rms: f32) -> ClientMetricsSnapshot {
        let (tx_pkts, tx_bytes) = self.sent.take_delta();
        let (rx_pkts, rx_bytes) = self.received.take_delta();
        ClientMetricsSnapshot {
            stun_rtt_ms: PLACEHOLDER_STUN_RTT_MS,
            mic_pps: tx_pkts as f64,
            mic_bitrate_bps: tx_bytes as f64 * 8.0,
            mic_audio_level: (local_rms as f64 * 32767.0).clamp(0.0, 32767.0),
            spk_pps: rx_pkts as f64,
            spk_bitrate_bps: rx_bytes as f64 * 8.0,
        }
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

/// Dedicated outbound H.264 RTP track sender so video frame writes run concurrently with
/// 20 ms Opus audio and Chime signaling.
#[derive(Clone)]
pub struct VideoTrackSender {
    video_track: Arc<TrackLocalStaticSample>,
    video_ssrc: u32,
    video_payload_type: Arc<AtomicU8>,
    sent: Arc<TrafficCounters>,
}

impl VideoTrackSender {
    pub async fn write_h264_frame(&self, annex_b: Vec<u8>, duration: Duration) -> Result<()> {
        let len = annex_b.len();
        let sample = Sample {
            data: Bytes::from(annex_b),
            duration,
            ..Sample::new(Instant::now())
        };
        self.video_track
            .write_sample(
                self.video_ssrc,
                self.video_payload_type.load(Ordering::Relaxed),
                &sample,
                &[],
            )
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
        self.sent.record(len);
        Ok(())
    }
}

/// Dedicated outbound Opus RTP track writer so 20 ms audio packets keep flowing concurrently with
/// Chime signaling and video.
#[derive(Clone)]
pub struct OpusTrackSender {
    audio_track: Arc<TrackLocalStaticSample>,
    audio_ssrc: u32,
    audio_payload_type: Arc<AtomicU8>,
    sent: Arc<TrafficCounters>,
}

impl OpusTrackSender {
    /// Write one encoded 20ms Opus packet onto the local track (zero-copy `Bytes`).
    pub async fn write_opus_frame(&self, opus_bytes: Bytes) -> Result<()> {
        let len = opus_bytes.len();
        let sample = Sample {
            data: opus_bytes,
            duration: Duration::from_millis(20),
            ..Sample::new(Instant::now())
        };
        self.audio_track
            .write_sample(
                self.audio_ssrc,
                self.audio_payload_type.load(Ordering::Relaxed),
                &sample,
                &[],
            )
            .await
            .map_err(|e| HuddleError::WebRtc(e.to_string()))?;
        self.sent.record(len);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::AtomicUsize;

    #[derive(Clone)]
    struct NoopHandler;

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for NoopHandler {}

    #[test]
    fn filters_turn_uris_to_udp_only() {
        let uris = vec![
            "turn:ice.z2.ec1.m.chime.aws:3478?transport=udp".to_owned(),
            "turns:ice.z2.ec1.m.chime.aws:443?transport=tcp".to_owned(),
            "turn:ice.z2.ec1.m.chime.aws:3478?transport=tcp".to_owned(),
        ];
        assert_eq!(
            filter_udp_turn_uris(&uris),
            vec!["turn:ice.z2.ec1.m.chime.aws:3478?transport=udp".to_owned()]
        );
    }

    #[test]
    fn media_and_setting_engines_configure_cleanly() {
        let _settings = chime_setting_engine();
        let _media = chime_media_engine().expect("chime media engine builds");
    }

    #[test]
    fn filter_udp_turn_uris_handles_case_schemes_and_empty() {
        assert!(filter_udp_turn_uris(&[]).is_empty());
        let uris = vec![
            "TURN:ice.example:3478?transport=UDP".to_owned(),
            "turn:ice.example:3478".to_owned(),
            "TURN:ice.example:3478?TRANSPORT=TCP".to_owned(),
            "turns:ice.example:443?transport=udp".to_owned(),
            "stun:stun.example:3478".to_owned(),
        ];
        assert_eq!(
            filter_udp_turn_uris(&uris),
            vec![
                "TURN:ice.example:3478?transport=UDP".to_owned(),
                "turn:ice.example:3478".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn chime_media_engine_for_caps_orders_av1_vs_h264_deterministically() {
        async fn video_m_line(caps: crate::backend::MediaCapabilities) -> String {
            let media = chime_media_engine_for_caps(caps).unwrap();
            let pc = PeerConnectionBuilder::new()
                .with_media_engine(media)
                .with_handler(Arc::new(NoopHandler))
                .with_udp_addrs(vec!["127.0.0.1:0"])
                .build()
                .await
                .unwrap();
            pc.add_transceiver_from_kind(RtpCodecKind::Video, None)
                .await
                .unwrap();
            let offer = pc.create_offer(None).await.unwrap();
            let line = offer
                .sdp
                .lines()
                .find(|l| l.starts_with("m=video "))
                .expect("SDP must include m=video")
                .to_owned();
            let _ = pc.close().await;
            line
        }

        // M3+ (HW AV1 + HW H.264) -> AV1 (PT 45) advertised ahead of H.264 (PT 108).
        let m3_line = video_m_line(crate::backend::MediaCapabilities {
            hw_h264_decode: true,
            hw_av1_decode: true,
            ..Default::default()
        })
        .await;
        let av1_pos_m3 = m3_line.find(" 45").expect("AV1 PT 45");
        let h264_pos_m3 = m3_line.find(" 108").expect("H.264 PT 108");
        assert!(
            av1_pos_m3 < h264_pos_m3,
            "M3+ should advertise AV1 before H.264: {m3_line}"
        );

        // M1/M2 (HW H.264 only, no HW AV1) -> H.264 (PT 108) advertised ahead of AV1 (PT 45).
        let m1_line = video_m_line(crate::backend::MediaCapabilities {
            hw_h264_decode: true,
            hw_av1_decode: false,
            ..Default::default()
        })
        .await;
        let av1_pos_m1 = m1_line.find(" 45").expect("AV1 PT 45");
        let h264_pos_m1 = m1_line.find(" 108").expect("H.264 PT 108");
        assert!(
            h264_pos_m1 < av1_pos_m1,
            "M1/M2 should advertise H.264 before AV1: {m1_line}"
        );
    }

    #[tokio::test]
    async fn chime_media_engine_advertises_h264_profiles_and_selects_outbound_pt_by_caps() {
        async fn offer_sdp(caps: crate::backend::MediaCapabilities) -> String {
            let media = chime_media_engine_for_caps(caps).unwrap();
            let pc = PeerConnectionBuilder::new()
                .with_media_engine(media)
                .with_handler(Arc::new(NoopHandler))
                .with_udp_addrs(vec!["127.0.0.1:0"])
                .build()
                .await
                .unwrap();
            pc.add_transceiver_from_kind(RtpCodecKind::Video, None)
                .await
                .unwrap();
            let offer = pc.create_offer(None).await.unwrap();
            let _ = pc.close().await;
            offer.sdp
        }

        // macOS HW encode + decode: advertises AV1 + all 5 H.264 profiles with matching RTX.
        let hw_sdp = offer_sdp(crate::backend::MediaCapabilities {
            hw_h264_encode: true,
            hw_h264_decode: true,
            hw_av1_decode: true,
            ..Default::default()
        })
        .await;
        for required in [
            "a=rtpmap:45 AV1/90000",
            "a=fmtp:46 apt=45",
            "a=fmtp:122 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f",
            "a=fmtp:123 apt=122",
            "a=fmtp:124 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f",
            "a=fmtp:125 apt=124",
            "a=fmtp:114 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f",
            "a=fmtp:115 apt=114",
            "a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
            "a=fmtp:103 apt=102",
            "a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
            "a=fmtp:109 apt=108",
        ] {
            assert!(
                hw_sdp.contains(required),
                "HW offer missing {required:?}:\n{hw_sdp}"
            );
        }

        // Portable SW decode (OpenH264): advertises Constrained Baseline + Baseline only (no High/Main).
        let sw_sdp = offer_sdp(crate::backend::MediaCapabilities::default()).await;
        for required in [
            "a=rtpmap:45 AV1/90000",
            "profile-level-id=42e01f",
            "profile-level-id=42001f",
            "a=fmtp:103 apt=102",
            "a=fmtp:109 apt=108",
        ] {
            assert!(
                sw_sdp.contains(required),
                "SW offer missing {required:?}:\n{sw_sdp}"
            );
        }
        for excluded in [
            "profile-level-id=64001f",
            "profile-level-id=640c1f",
            "profile-level-id=4d001f",
        ] {
            assert!(
                !sw_sdp.contains(excluded),
                "SW offer must not advertise {excluded:?} for OpenH264:\n{sw_sdp}"
            );
        }

        // Outbound PT selection matches encoder profile and falls back cleanly.
        let full = chime_video_codec_parameters(crate::backend::MediaCapabilities {
            hw_h264_encode: true,
            hw_h264_decode: true,
            hw_av1_decode: true,
            ..Default::default()
        });
        assert_eq!(
            select_outbound_h264_payload_type(&full, true),
            Some(H264_HIGH_PAYLOAD_TYPE)
        );
        assert_eq!(
            select_outbound_h264_payload_type(&full, false),
            Some(H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE)
        );
        let baseline_only = vec![RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: H264_FMTP_LINE.to_owned(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: H264_PAYLOAD_TYPE,
        }];
        assert_eq!(
            select_outbound_h264_payload_type(&baseline_only, true),
            Some(H264_PAYLOAD_TYPE)
        );

        // Fallback payload-type MIME lookup covers every registered video PT.
        assert_eq!(
            fallback_video_mime_for_payload_type(AV1_PAYLOAD_TYPE),
            MIME_TYPE_AV1
        );
        for pt in [
            H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE,
            H264_PAYLOAD_TYPE,
            H264_MAIN_PAYLOAD_TYPE,
            H264_HIGH_PAYLOAD_TYPE,
            H264_CONSTRAINED_HIGH_PAYLOAD_TYPE,
        ] {
            assert_eq!(fallback_video_mime_for_payload_type(pt), MIME_TYPE_H264);
        }
    }

    #[test]
    fn classify_rtcp_video_feedback_handles_pli_fir_remb_and_others() {
        use rtc::rtcp::receiver_report::ReceiverReport;

        let pli = PictureLossIndication {
            sender_ssrc: 1,
            media_ssrc: 2,
        };
        assert_eq!(
            classify_rtcp_video_feedback(&pli),
            Some(VideoSenderFeedback::ForceKeyframe)
        );

        let fir = FullIntraRequest {
            sender_ssrc: 1,
            media_ssrc: 2,
            fir: vec![FirEntry {
                ssrc: 2,
                sequence_number: 1,
            }],
        };
        assert_eq!(
            classify_rtcp_video_feedback(&fir),
            Some(VideoSenderFeedback::ForceKeyframe)
        );

        let remb_low = ReceiverEstimatedMaximumBitrate {
            sender_ssrc: 1,
            bitrate: 10_000.0,
            ssrcs: vec![2],
        };
        assert_eq!(
            classify_rtcp_video_feedback(&remb_low),
            Some(VideoSenderFeedback::TargetBitrateBps(100_000))
        );

        let remb_mid = ReceiverEstimatedMaximumBitrate {
            sender_ssrc: 1,
            bitrate: 1_500_000.0,
            ssrcs: vec![2],
        };
        assert_eq!(
            classify_rtcp_video_feedback(&remb_mid),
            Some(VideoSenderFeedback::TargetBitrateBps(1_500_000))
        );

        let remb_high = ReceiverEstimatedMaximumBitrate {
            sender_ssrc: 1,
            bitrate: 50_000_000.0,
            ssrcs: vec![2],
        };
        assert_eq!(
            classify_rtcp_video_feedback(&remb_high),
            Some(VideoSenderFeedback::TargetBitrateBps(10_000_000))
        );

        let remb_nan = ReceiverEstimatedMaximumBitrate {
            sender_ssrc: 1,
            bitrate: f32::NAN,
            ssrcs: vec![2],
        };
        assert_eq!(classify_rtcp_video_feedback(&remb_nan), None);

        let rr = ReceiverReport::default();
        assert_eq!(classify_rtcp_video_feedback(&rr), None);
    }

    #[tokio::test]
    async fn chime_rtc_peer_rejects_zero_udp_turn_uris_and_tracks_metrics_snapshot() {
        let (a_tx, _a_rx) = mpsc::unbounded_channel();
        let (v_tx, _v_rx) = mpsc::unbounded_channel();
        let (s_tx, _s_rx) = mpsc::unbounded_channel();

        // Zero UDP TURN URIs returns WebRtc error cleanly.
        let tcp_only = SdkTurnCredentials {
            uris: vec!["turns:ice.example:443?transport=tcp".into()],
            ..Default::default()
        };
        let err = ChimeRtcPeer::new(&tcp_only, a_tx.clone(), v_tx.clone(), s_tx.clone())
            .await
            .err()
            .expect("zero UDP TURN URIs must fail");
        assert!(matches!(err, HuddleError::WebRtc(ref m) if m.contains("no UDP TURN")));

        // Valid UDP TURN URI constructs peer; take_metrics_snapshot drains deltas & clamps RMS.
        let udp_turn = SdkTurnCredentials {
            username: Some("u".into()),
            password: Some("p".into()),
            uris: vec!["turn:127.0.0.1:3478?transport=udp".into()],
            ..Default::default()
        };
        let peer = ChimeRtcPeer::new(&udp_turn, a_tx, v_tx, s_tx)
            .await
            .expect("peer with UDP TURN builds");
        for _ in 0..50 {
            peer.sent.record(80);
        }
        for _ in 0..40 {
            peer.received.record(75);
        }

        let snap1 = peer.take_metrics_snapshot(0.5);
        assert_eq!(snap1.mic_pps, 50.0);
        assert_eq!(snap1.mic_bitrate_bps, 32_000.0);
        assert_eq!(snap1.spk_pps, 40.0);
        assert_eq!(snap1.spk_bitrate_bps, 24_000.0);
        assert!((snap1.mic_audio_level - 16_383.5).abs() < 1.0);

        // Second call reports only the traffic since the first, with clamped RMS bounds, while
        // the session totals keep counting.
        peer.received.record(100);
        let snap2 = peer.take_metrics_snapshot(2.0);
        assert_eq!(snap2.mic_pps, 0.0);
        assert_eq!((snap2.spk_pps, snap2.spk_bitrate_bps), (1.0, 800.0));
        assert_eq!(snap2.mic_audio_level, 32_767.0);
        assert_eq!(
            (peer.total_packets_sent(), peer.total_bytes_sent()),
            (50, 4_000)
        );
        assert_eq!(
            (peer.total_packets_received(), peer.total_bytes_received()),
            (41, 3_100)
        );

        let snap3 = peer.take_metrics_snapshot(-0.5);
        assert_eq!(snap3.mic_audio_level, 0.0);

        peer.close().await;
    }

    #[tokio::test]
    async fn chime_rtc_peer_gathers_relay_offer_and_renegotiates_receive_transceivers() {
        use rtc::stun::attributes::{ATTR_NONCE, ATTR_REALM};
        use rtc::stun::error_code::CODE_UNAUTHORIZED;
        use rtc::stun::fingerprint::FINGERPRINT;
        use rtc::stun::integrity::MessageIntegrity;
        use rtc::stun::message::{
            CLASS_ERROR_RESPONSE, CLASS_SUCCESS_RESPONSE, Getter as _, METHOD_ALLOCATE,
            METHOD_REFRESH, Message as StunMessage, MessageType,
        };
        use rtc::stun::textattrs::{Nonce, Realm};
        use rtc::turn::proto::lifetime::Lifetime;
        use rtc::turn::proto::relayaddr::RelayedAddress;

        let turn_sock = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind mock TURN socket");
        let turn_addr = turn_sock.local_addr().expect("mock TURN addr");
        let relay_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51234);
        let allocations = Arc::new(AtomicUsize::new(0));
        let alloc_srv = Arc::clone(&allocations);
        let crypto = rtc::crypto::default_provider().expect("built-in crypto provider");

        let server = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let integrity = || {
                MessageIntegrity::new_long_term_integrity_with_provider(
                    "chime-user".to_owned(),
                    "chime.test".to_owned(),
                    "chime-pass".to_owned(),
                    crypto.crypto(),
                )
                .expect("build mock TURN long-term integrity")
            };
            loop {
                let Ok((n, peer_addr)) = turn_sock.recv_from(&mut buf).await else {
                    break;
                };
                let mut msg = StunMessage::new();
                msg.raw = buf[..n].to_vec();
                if msg.decode().is_err() {
                    continue;
                }
                let mut resp = StunMessage::new();
                let built = match msg.typ.method {
                    METHOD_ALLOCATE if msg.get(ATTR_NONCE).is_err() => resp.build(&[
                        Box::new(msg.transaction_id),
                        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                        Box::new(CODE_UNAUTHORIZED),
                        Box::new(Realm::new(ATTR_REALM, "chime.test".to_owned())),
                        Box::new(Nonce::new(ATTR_NONCE, "test-nonce".to_owned())),
                    ]),
                    METHOD_ALLOCATE => {
                        alloc_srv.fetch_add(1, Ordering::SeqCst);
                        resp.build(&[
                            Box::new(msg.transaction_id),
                            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
                            Box::new(RelayedAddress {
                                ip: relay_addr.ip(),
                                port: relay_addr.port(),
                            }),
                            Box::new(Lifetime(Duration::from_secs(600))),
                            Box::new(integrity()),
                            Box::new(FINGERPRINT),
                        ])
                    }
                    METHOD_REFRESH => {
                        let mut lifetime = Lifetime::default();
                        let release = lifetime.get_from(&msg).is_ok() && lifetime.0.is_zero();
                        resp.build(&[
                            Box::new(msg.transaction_id),
                            Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
                            Box::new(Lifetime(if release {
                                Duration::ZERO
                            } else {
                                Duration::from_secs(600)
                            })),
                            Box::new(integrity()),
                            Box::new(FINGERPRINT),
                        ])
                    }
                    _ => continue,
                };
                if built.is_ok() {
                    let _ = turn_sock.send_to(&resp.raw, peer_addr).await;
                }
            }
        });

        let (a_tx, _a_rx) = mpsc::unbounded_channel();
        let (v_tx, _v_rx) = mpsc::unbounded_channel();
        let (s_tx, _s_rx) = mpsc::unbounded_channel();
        let turn = SdkTurnCredentials {
            username: Some("chime-user".into()),
            password: Some("chime-pass".into()),
            uris: vec![
                format!("turn:{turn_addr}?transport=udp"),
                format!("turns:{turn_addr}?transport=tcp"),
            ],
            ..Default::default()
        };

        let peer = ChimeRtcPeer::new(&turn, a_tx, v_tx, s_tx)
            .await
            .expect("ChimeRtcPeer builds against mock TURN");

        let gather_start = std::time::Instant::now();
        let offer_sdp = peer
            .create_gathered_offer()
            .await
            .expect("initial gathered relay offer succeeds");
        assert!(
            gather_start.elapsed() < Duration::from_secs(3),
            "initial relay gather stalled for {:?}",
            gather_start.elapsed()
        );
        assert!(
            allocations.load(Ordering::SeqCst) >= 1,
            "TURN allocation must occur"
        );
        assert!(
            offer_sdp.contains("typ relay"),
            "offer must contain relay candidate:\n{offer_sdp}"
        );
        assert!(
            !offer_sdp.contains("typ host"),
            "Relay policy must exclude host candidates:\n{offer_sdp}"
        );
        assert!(
            offer_sdp.contains("a=rtpmap:111 opus/48000/2"),
            "offer must advertise Opus PT 111:\n{offer_sdp}"
        );
        assert!(
            offer_sdp.contains("minptime=10;useinbandfec=1"),
            "offer must include Opus fmtp:\n{offer_sdp}"
        );
        assert!(
            offer_sdp.contains("a=rtpmap:108 H264/90000"),
            "offer must advertise H.264 PT 108:\n{offer_sdp}"
        );
        assert!(
            offer_sdp.contains("urn:ietf:params:rtp-hdrext:sdes:mid"),
            "offer must include sdes:mid header extension:\n{offer_sdp}"
        );
        assert!(
            offer_sdp.contains("a=mid:0") && offer_sdp.contains("a=mid:1"),
            "offer must have mid 0 (audio) and mid 1 (video):\n{offer_sdp}"
        );

        // Renegotiate with 2 dynamic Recvonly video transceivers (mid 2 and mid 3).
        let reneg_start = std::time::Instant::now();
        let (reneg_sdp, mids) = peer
            .prepare_video_receive_offer(2)
            .await
            .expect("renegotiation offer with 2 recvonly video slots succeeds");
        assert!(
            reneg_start.elapsed() < Duration::from_secs(2),
            "renegotiation stalled for {:?}",
            reneg_start.elapsed()
        );
        assert_eq!(mids, vec!["2".to_owned(), "3".to_owned()]);
        assert!(
            reneg_sdp.contains("typ relay"),
            "renegotiated offer must retain relay candidate:\n{reneg_sdp}"
        );
        assert!(
            reneg_sdp.contains("a=mid:2") && reneg_sdp.contains("a=mid:3"),
            "renegotiated offer must contain mid 2 and mid 3:\n{reneg_sdp}"
        );
        assert!(
            reneg_sdp.contains("a=rtpmap:45 AV1/90000"),
            "recvonly video slots must advertise AV1 PT 45:\n{reneg_sdp}"
        );
        assert!(
            reneg_sdp.contains("a=recvonly"),
            "recvonly video slots must be recvonly:\n{reneg_sdp}"
        );

        peer.close().await;
        server.abort();
    }

    #[test]
    fn turn_uri_filtering_loopback_host_detection_and_remb_non_finite_guards() {
        let uris = vec![
            "turn:edge.chime.aws:3478?transport=udp".to_owned(),
            "turn:edge.chime.aws:3478".to_owned(),
            "turn:edge.chime.aws:443?transport=tcp".to_owned(),
            "turn:edge.chime.aws:443?transport=tls".to_owned(),
            "turns:edge.chime.aws:443?transport=tcp".to_owned(),
        ];
        let udp = filter_udp_turn_uris(&uris);
        assert_eq!(
            udp,
            vec![
                "turn:edge.chime.aws:3478?transport=udp",
                "turn:edge.chime.aws:3478",
            ]
        );

        // Exact loopback hosts bind 127.0.0.1:0, while lookalike prefixes like 127.0.0.10 or
        // localhost.example.com must bind wildcard 0.0.0.0:0.
        assert_eq!(
            udp_bind_addrs_for_turn(&["turn:127.0.0.1:3478?transport=udp".into()]),
            vec!["127.0.0.1:0"]
        );
        assert_eq!(
            udp_bind_addrs_for_turn(&["turn:localhost:3478".into()]),
            vec!["127.0.0.1:0"]
        );
        assert_eq!(
            udp_bind_addrs_for_turn(&["turn:[::1]:3478".into()]),
            vec!["127.0.0.1:0"]
        );
        assert_eq!(
            udp_bind_addrs_for_turn(&["turn:127.0.0.10:3478?transport=udp".into()]),
            vec!["0.0.0.0:0"]
        );
        assert_eq!(
            udp_bind_addrs_for_turn(&["turn:localhost.example.com:3478".into()]),
            vec!["0.0.0.0:0"]
        );

        // REMB rejects NaN and +/-Infinity instead of clamping Infinity to 10 Mbps.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let remb = ReceiverEstimatedMaximumBitrate {
                sender_ssrc: 1,
                bitrate: bad,
                ssrcs: vec![2],
            };
            assert!(classify_rtcp_video_feedback(&remb).is_none());
        }
        let valid = ReceiverEstimatedMaximumBitrate {
            sender_ssrc: 1,
            bitrate: 50_000.0,
            ssrcs: vec![2],
        };
        assert_eq!(
            classify_rtcp_video_feedback(&valid),
            Some(VideoSenderFeedback::TargetBitrateBps(100_000))
        );
    }

    #[test]
    fn normalize_chime_sdp_answer_injects_unique_msids_before_ssrc_and_missing_ssrcs_idempotently()
    {
        let raw = concat!(
            "v=0\r\n",
            "o=- 1 2 IN IP4 127.0.0.1\r\n",
            "s=-\r\n",
            "t=0 0\r\n",
            "a=group:BUNDLE 0 1 2 3\r\n",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
            "a=mid:0\r\n",
            "a=sendrecv\r\n",
            "a=ssrc:1001 cname:chime-audio\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 45 108\r\n",
            "a=mid:1\r\n",
            "a=inactive\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 45 108\r\n",
            "a=mid:2\r\n",
            "a=sendonly\r\n",
            "a=msid:single-token-only\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 45 108\r\n",
            "a=mid:3\r\n",
            "a=sendonly\r\n",
            "a=msid:peer-stream peer-track\r\n",
            "a=ssrc:3003 cname:peer\r\n",
        );
        let mid_to_ssrc = HashMap::from([("2".to_owned(), 2002u32), ("3".to_owned(), 9999u32)]);
        let norm = normalize_chime_sdp_answer(raw, &mid_to_ssrc);

        // mid 0 gets synthetic msid BEFORE its existing `a=ssrc:1001` so rtc-0.21 parses it.
        let m0_msid = norm
            .find("a=msid:chime-stream-0 chime-track-0")
            .expect("mid 0 msid injected");
        let m0_ssrc = norm
            .find("a=ssrc:1001 cname:chime-audio")
            .expect("mid 0 ssrc preserved");
        assert!(
            m0_msid < m0_ssrc,
            "a=msid must precede a=ssrc in SDP:\n{norm}"
        );

        // mid 1 is inactive and must not get a synthetic msid or ssrc.
        assert!(!norm.contains("chime-track-1"));

        // mid 2 had a malformed 1-token msid and no ssrc: gets 2-token msid + injected ssrc 2002.
        assert!(norm.contains("a=msid:chime-stream-2 chime-track-2\r\n"));
        assert!(norm.contains("a=ssrc:2002 cname:chime-2\r\n"));
        assert!(norm.contains("a=ssrc:2002 msid:chime-stream-2 chime-track-2\r\n"));

        // mid 3 already had valid 2-token msid + ssrc 3003: untouched (9999 not injected).
        assert!(norm.contains("a=msid:peer-stream peer-track\r\n"));
        assert!(norm.contains("a=ssrc:3003 cname:peer\r\n"));
        assert!(!norm.contains("chime-track-3"));
        assert!(!norm.contains("a=ssrc:9999"));

        // Normalization is strictly idempotent.
        assert_eq!(normalize_chime_sdp_answer(&norm, &mid_to_ssrc), norm);

        assert_eq!(fallback_video_mime_for_payload_type(45), MIME_TYPE_AV1);
        assert_eq!(fallback_video_mime_for_payload_type(108), MIME_TYPE_H264);
        assert_eq!(fallback_video_mime_for_payload_type(96), "");
    }

    #[tokio::test]
    async fn webrtc_021_renegotiated_chime_answer_delivers_remote_av1_video_packets() {
        // Build receiver peer with Chime's exact MediaEngine + ChimePeerHandler + mid 0 audio +
        // mid 1 local video, then renegotiate mid 2 Recvonly video (simulating a peer's screen
        // share arriving mid-huddle).
        let (a_tx, mut a_rx) = mpsc::unbounded_channel();
        let (v_tx, mut v_rx) = mpsc::unbounded_channel();
        let (s_tx, _s_rx) = mpsc::unbounded_channel();

        let pc_cell: Arc<OnceLock<Weak<dyn PeerConnection>>> = Arc::new(OnceLock::new());
        let (gather_tx, _) = watch::channel(0u64);
        let (relay_tx, _) = watch::channel(0u64);
        let handler = Arc::new(ChimePeerHandler {
            pc: Arc::clone(&pc_cell),
            inbound_opus_tx: a_tx,
            inbound_video_tx: v_tx,
            state_tx: s_tx,
            connection_state: Arc::new(StdMutex::new(RTCPeerConnectionState::New)),
            gather_complete_tx: gather_tx.clone(),
            relay_candidate_tx: relay_tx,
            remote_tracks: Arc::new(StdMutex::new(HashMap::new())),
            received: Arc::new(TrafficCounters::default()),
        });

        let mut rx_media = chime_media_engine().unwrap();
        let rx_reg = register_default_interceptors(Registry::new(), &mut rx_media).unwrap();
        let rx_pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(rx_media)
                .with_interceptor_registry(rx_reg)
                .with_setting_engine(chime_setting_engine())
                .with_handler(handler)
                .with_udp_addrs(vec!["127.0.0.1:0"])
                .build()
                .await
                .unwrap(),
        );
        let _ = pc_cell.set(Arc::downgrade(&rx_pc));

        // mid 0 (audio) and mid 1 (local camera)
        let rx_audio = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "a".into(),
                    "a".into(),
                    "a".into(),
                    RtpCodecKind::Audio,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(11_111),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_OPUS.into(),
                            clock_rate: 48_000,
                            channels: 2,
                            sdp_fmtp_line: OPUS_FMTP_LINE.into(),
                            rtcp_feedback: Vec::new(),
                        },
                        ..Default::default()
                    }],
                ),
            )
            .unwrap(),
        );
        rx_pc.add_track(rx_audio).await.unwrap();
        let rx_cam = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "v".into(),
                    "v".into(),
                    "v".into(),
                    RtpCodecKind::Video,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(22_222),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_H264.into(),
                            clock_rate: 90_000,
                            channels: 0,
                            sdp_fmtp_line: H264_FMTP_LINE.into(),
                            rtcp_feedback: Vec::new(),
                        },
                        ..Default::default()
                    }],
                ),
            )
            .unwrap(),
        );
        let rx_cam_sender = rx_pc
            .add_track(Arc::clone(&rx_cam) as Arc<dyn TrackLocal>)
            .await
            .unwrap();
        let rx_cam_tid: RTCRtpTransceiverId = rx_cam_sender.id().into();
        let full_video_codecs =
            chime_video_codec_parameters(crate::backend::platform_backend().capabilities());
        for t in rx_pc.get_transceivers().await {
            if t.id() == rx_cam_tid {
                t.set_codec_preferences(full_video_codecs.clone())
                    .await
                    .unwrap();
            }
        }

        // Build mock Chime SFU peer (answerer) with outbound Opus (mid 0) and later AV1 (mid 2).
        let (tx_gather_tx, _) = watch::channel(0u64);
        struct GatherHandler(watch::Sender<u64>);
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for GatherHandler {
            async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
                if state == RTCIceGatheringState::Complete {
                    self.0.send_modify(|v| *v = v.wrapping_add(1));
                }
            }
        }
        let mut tx_media = chime_media_engine().unwrap();
        let tx_reg = register_default_interceptors(Registry::new(), &mut tx_media).unwrap();
        let tx_pc = PeerConnectionBuilder::new()
            .with_media_engine(tx_media)
            .with_interceptor_registry(tx_reg)
            .with_setting_engine(chime_setting_engine())
            .with_handler(Arc::new(GatherHandler(tx_gather_tx.clone())))
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await
            .unwrap();

        let sfu_audio_ssrc = 33_333u32;
        let sfu_audio = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "sfu-a".into(),
                    "sfu-a".into(),
                    "sfu-a".into(),
                    RtpCodecKind::Audio,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(sfu_audio_ssrc),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_OPUS.into(),
                            clock_rate: 48_000,
                            channels: 2,
                            sdp_fmtp_line: OPUS_FMTP_LINE.into(),
                            rtcp_feedback: Vec::new(),
                        },
                        ..Default::default()
                    }],
                ),
            )
            .unwrap(),
        );
        tx_pc
            .add_track(Arc::clone(&sfu_audio) as Arc<dyn TrackLocal>)
            .await
            .unwrap();

        // 1. Initial audio+placeholder handshake (strip `a=msid:` from answer to reproduce
        //    Chime's empty-track-id hazard!).
        let mut g_rx = gather_tx.subscribe();
        g_rx.borrow_and_update();
        let offer1 = rx_pc.create_offer(None).await.unwrap();
        rx_pc.set_local_description(offer1).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(3), g_rx.changed()).await;
        let offer1 = rx_pc.local_description().await.unwrap();
        assert!(
            offer1.sdp.contains("a=rtpmap:45 AV1/90000")
                && offer1.sdp.contains("a=rtpmap:108 H264/90000"),
            "initial offer must advertise both AV1 and H.264 on mid 1 so MediaEngine negotiates AV1:\n{}",
            offer1.sdp
        );

        let mut tx_g = tx_gather_tx.subscribe();
        tx_g.borrow_and_update();
        tx_pc.set_remote_description(offer1).await.unwrap();
        let ans1 = tx_pc.create_answer(None).await.unwrap();
        tx_pc.set_local_description(ans1).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(3), tx_g.changed()).await;
        let ans1 = tx_pc.local_description().await.unwrap();

        let stripped_ans1: String = ans1
            .sdp
            .lines()
            .filter(|l| !l.starts_with("a=msid:") && !l.contains(" msid:"))
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        let norm_ans1 = normalize_chime_sdp_answer(&stripped_ans1, &HashMap::new());
        rx_pc
            .set_remote_description(RTCSessionDescription::answer(norm_ans1).unwrap())
            .await
            .unwrap();

        // Wait for initial audio RTP packet to open mid:0 track.
        let send_audio = {
            let sfu_audio = Arc::clone(&sfu_audio);
            tokio::spawn(async move {
                for _ in 0..40 {
                    let _ = sfu_audio
                        .write_sample(
                            sfu_audio_ssrc,
                            OPUS_PAYLOAD_TYPE,
                            &Sample {
                                data: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                                duration: Duration::from_millis(20),
                                ..Sample::new(Instant::now())
                            },
                            &[],
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
        };
        let audio_pkt = tokio::time::timeout(Duration::from_secs(4), a_rx.recv())
            .await
            .expect("audio packet timeout")
            .expect("audio channel closed");
        assert_eq!(audio_pkt.ssrc, sfu_audio_ssrc);
        send_audio.abort();

        // 2. Renegotiate: receiver adds mid 2 Recvonly video (screen share), SFU attaches AV1
        //    track on mid 2, and answer omits BOTH `a=msid:` AND `a=ssrc:` on mid 2!
        rx_pc
            .add_transceiver_from_kind(
                RtpCodecKind::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    streams: Vec::new(),
                    send_encodings: Vec::new(),
                }),
            )
            .await
            .unwrap();
        let offer2 = rx_pc.create_offer(None).await.unwrap();
        rx_pc.set_local_description(offer2).await.unwrap();
        let offer2 = rx_pc.local_description().await.unwrap();
        assert!(
            offer2.sdp.contains("a=rtpmap:45 AV1/90000"),
            "renegotiation offer for mid 2 must still advertise AV1 after initial handshake:\n{}",
            offer2.sdp
        );
        // Verify outbound H.264 camera write on mid 1 still works after restoring full video codecs.
        rx_cam
            .write_sample(
                22_222,
                H264_PAYLOAD_TYPE,
                &Sample {
                    data: Bytes::from_static(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f]),
                    duration: Duration::from_millis(33),
                    ..Sample::new(Instant::now())
                },
                &[],
            )
            .await
            .expect("outbound H.264 write on mid 1 must succeed");

        let sfu_screen_ssrc = 44_444u32;
        let sfu_screen = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "peer#content".into(),
                    "peer-screen".into(),
                    "peer-screen".into(),
                    RtpCodecKind::Video,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(sfu_screen_ssrc),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: MIME_TYPE_AV1.into(),
                            clock_rate: 90_000,
                            channels: 0,
                            sdp_fmtp_line: String::new(),
                            rtcp_feedback: Vec::new(),
                        },
                        ..Default::default()
                    }],
                ),
            )
            .unwrap(),
        );
        tx_pc
            .add_transceiver_from_track(
                Arc::clone(&sfu_screen) as Arc<dyn TrackLocal>,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    streams: Vec::new(),
                    send_encodings: Vec::new(),
                }),
            )
            .await
            .unwrap();
        tx_pc.set_remote_description(offer2).await.unwrap();
        let ans2 = tx_pc.create_answer(None).await.unwrap();
        tx_pc.set_local_description(ans2).await.unwrap();
        let ans2 = tx_pc.local_description().await.unwrap();

        // Strip `a=msid:` everywhere AND strip `a=ssrc:44444` to simulate Chime omitting SSRC
        // in SDP and supplying it via `SUBSCRIBE_ACK.tracks`.
        let stripped_ans2: String = ans2
            .sdp
            .lines()
            .filter(|l| {
                !l.starts_with("a=msid:")
                    && !l.contains(" msid:")
                    && !l.starts_with(&format!("a=ssrc:{sfu_screen_ssrc}"))
            })
            .collect::<Vec<_>>()
            .join("\r\n")
            + "\r\n";
        let norm_ans2 = normalize_chime_sdp_answer(
            &stripped_ans2,
            &HashMap::from([("2".to_owned(), sfu_screen_ssrc)]),
        );
        rx_pc
            .set_remote_description(RTCSessionDescription::answer(norm_ans2.clone()).unwrap())
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "normalized Chime renegotiation answer must apply cleanly: {e:?}\n{norm_ans2}"
                )
            });

        // Send AV1 screen-share frames on mid 2 and assert `on_track` delivers them!
        let send_screen = {
            let sfu_screen = Arc::clone(&sfu_screen);
            tokio::spawn(async move {
                // Real 64x64 AV1 keyframe (OBU_SEQUENCE_HEADER + OBU_FRAME)
                const AV1_TU: &[u8] = &[
                    0x0a, 0x0d, 0x00, 0x00, 0x00, 0x02, 0xaf, 0xff, 0x9f, 0xff, 0x02, 0x04, 0x04,
                    0x0d, 0x08, 0x32, 0x16, 0x10, 0x01, 0x92, 0x00, 0x08, 0x20, 0x82, 0x20, 0xb4,
                    0x55, 0x56, 0xd4, 0x84, 0x1e, 0x85, 0x0a, 0xaf, 0xf4, 0xf8, 0x5e, 0x28, 0x15,
                ];
                for _ in 0..40 {
                    let _ = sfu_screen
                        .write_sample(
                            sfu_screen_ssrc,
                            AV1_PAYLOAD_TYPE,
                            &Sample {
                                data: Bytes::from_static(AV1_TU),
                                duration: Duration::from_millis(33),
                                ..Sample::new(Instant::now())
                            },
                            &[],
                        )
                        .await;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
        };
        let video_pkt = tokio::time::timeout(Duration::from_secs(4), v_rx.recv())
            .await
            .expect("renegotiated remote AV1 screen-share video packet must arrive")
            .expect("video channel closed");
        send_screen.abort();

        assert_eq!(video_pkt.ssrc, sfu_screen_ssrc);
        assert_eq!(&*video_pkt.mid, "2");
        assert!(
            video_pkt.mime_type.eq_ignore_ascii_case(MIME_TYPE_AV1),
            "expected video/AV1, got {}",
            video_pkt.mime_type
        );

        let _ = rx_pc.close().await;
        let _ = tx_pc.close().await;
    }

    /// Pins upstream `rtc-turn 0.21.3+` recovery from TURN `438 Stale Nonce` across `ChannelBind`,
    /// `Refresh`, and `CreatePermission` so future `rtc`/`webrtc` upgrades cannot regress the
    /// 10-minute Chime huddle disconnect bug. Since 0.21.4 the client expires a permission 300 s
    /// after its last grant, so the test drives the refresh timers the way the ICE agent does.
    #[test]
    fn turn_stale_nonce_retries_preserve_channel_binding_refresh_and_permissions() {
        use bytes::BytesMut;
        use rtc::sansio::Protocol as _;
        use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
        use rtc::stun::attributes::{ATTR_NONCE, ATTR_REALM, ATTR_XOR_PEER_ADDRESS};
        use rtc::stun::error_code::{CODE_STALE_NONCE, CODE_UNAUTHORIZED};
        use rtc::stun::fingerprint::FINGERPRINT;
        use rtc::stun::integrity::MessageIntegrity;
        use rtc::stun::message::{
            CLASS_ERROR_RESPONSE, CLASS_SUCCESS_RESPONSE, Getter as _, METHOD_ALLOCATE,
            METHOD_CHANNEL_BIND, METHOD_CREATE_PERMISSION, METHOD_REFRESH, Message as StunMessage,
            MessageType, Setter,
        };
        use rtc::stun::textattrs::{Nonce, Realm};
        use rtc::turn::client::{Client, ClientConfig, Event};
        use rtc::turn::proto::chandata::ChannelData;
        use rtc::turn::proto::channum::ChannelNumber;
        use rtc::turn::proto::lifetime::Lifetime;
        use rtc::turn::proto::peeraddr::PeerAddress;
        use rtc::turn::proto::relayaddr::RelayedAddress;

        let local_addr: SocketAddr = "127.0.0.1:40000".parse().expect("valid local addr");
        let turn_addr: SocketAddr = "127.0.0.1:3478".parse().expect("valid turn addr");
        let relay_addr: SocketAddr = "10.3.32.223:59003".parse().expect("valid relay addr");
        let peer_addr: SocketAddr = "10.3.52.73:16609".parse().expect("valid peer addr");
        let username = "chime-user";
        let password = "chime-pass";
        let realm = "chime.test";

        let crypto = rtc::crypto::default_provider().expect("built-in crypto provider");
        let integrity = || {
            MessageIntegrity::new_long_term_integrity_with_provider(
                username.to_owned(),
                realm.to_owned(),
                password.to_owned(),
                crypto.crypto(),
            )
            .expect("build long-term integrity")
        };

        let mut client = Client::new(
            ClientConfig {
                stun_serv_addr: turn_addr.to_string(),
                turn_serv_addr: turn_addr.to_string(),
                local_addr,
                transport_protocol: TransportProtocol::UDP,
                username: username.to_owned(),
                password: password.to_owned(),
                realm: String::new(),
                software: String::new(),
                rto_in_ms: 0,
                allocation_refresh_interval_cap: None,
            },
            Arc::clone(&crypto),
        )
        .expect("construct TURN client");

        let feed_from_turn = |client: &mut Client, now: Instant, raw: Vec<u8>| {
            client.handle_read(TaggedBytesMut {
                now,
                transport: TransportContext {
                    local_addr,
                    peer_addr: turn_addr,
                    ecn: None,
                    transport_protocol: TransportProtocol::UDP,
                },
                message: BytesMut::from(raw.as_slice()),
            })
        };

        let decode_stun = |raw: &[u8]| -> StunMessage {
            let mut m = StunMessage::new();
            m.raw = raw.to_vec();
            m.decode().expect("decode STUN message");
            m
        };

        let build_signed = |setters: &[Box<dyn Setter>]| -> Vec<u8> {
            let mut m = StunMessage::new();
            m.build(setters).expect("build STUN response");
            m.raw
        };

        // Fire every client deadline before `before` and answer the permission and allocation
        // refreshes it sends with 200 OK.
        let run_refresh_timers = |client: &mut Client, before: Instant| {
            for _ in 0..16 {
                let Some(deadline) = client.poll_timeout().filter(|d| *d < before) else {
                    return;
                };
                client.handle_timeout(deadline).expect("refresh timers");
                while let Some(out) = client.poll_write() {
                    let req = decode_stun(&out.message);
                    assert!(
                        req.typ.method == METHOD_CREATE_PERMISSION
                            || req.typ.method == METHOD_REFRESH,
                        "timers only refresh permissions and the allocation"
                    );
                    let mut answer: Vec<Box<dyn Setter>> = vec![
                        Box::new(req.transaction_id),
                        Box::new(MessageType::new(req.typ.method, CLASS_SUCCESS_RESPONSE)),
                    ];
                    if req.typ.method == METHOD_REFRESH {
                        answer.push(Box::new(Lifetime(Duration::from_secs(600))));
                    }
                    answer.push(Box::new(integrity()));
                    answer.push(Box::new(FINGERPRINT));
                    feed_from_turn(client, deadline, build_signed(&answer)).expect("refresh 200");
                }
                assert!(
                    client.poll_event().is_none(),
                    "answered refreshes raise no events"
                );
            }
            panic!("refresh timers still due before {before:?} after 16 rounds");
        };

        // A permission refresh names exactly the permitted peer, also when retried after a 438.
        let assert_names_only_peer = |msg: &StunMessage| {
            let named = msg
                .attributes
                .0
                .iter()
                .filter(|attr| attr.typ == ATTR_XOR_PEER_ADDRESS)
                .count();
            let mut peer = PeerAddress {
                ip: std::net::Ipv4Addr::UNSPECIFIED.into(),
                port: 0,
            };
            peer.get_from(msg).expect("XOR-PEER-ADDRESS");
            assert_eq!((named, SocketAddr::new(peer.ip, peer.port)), (1, peer_addr));
        };

        // 1. Allocate with 401 -> authenticated 200 OK (600s lifetime, nonce-1).
        let t0 = Instant::now();
        let _alloc_tid = client.allocate(t0).expect("start allocate");
        let req1 = decode_stun(&client.poll_write().expect("initial allocate").message);
        assert_eq!(req1.typ.method, METHOD_ALLOCATE);

        let resp_401 = build_signed(&[
            Box::new(req1.transaction_id),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
            Box::new(CODE_UNAUTHORIZED),
            Box::new(Realm::new(ATTR_REALM, realm.to_owned())),
            Box::new(Nonce::new(ATTR_NONCE, "nonce-1".to_owned())),
        ]);
        feed_from_turn(&mut client, t0, resp_401).expect("handle 401");

        let req2 = decode_stun(&client.poll_write().expect("auth allocate").message);
        assert_eq!(req2.typ.method, METHOD_ALLOCATE);
        let resp_alloc = build_signed(&[
            Box::new(req2.transaction_id),
            Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
            Box::new(RelayedAddress {
                ip: relay_addr.ip(),
                port: relay_addr.port(),
            }),
            Box::new(Lifetime(Duration::from_secs(600))),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t0, resp_alloc).expect("handle allocate 200");
        assert!(matches!(
            client.poll_event(),
            Some(Event::AllocateResponse(_, addr)) if addr == relay_addr
        ));

        // 2. CreatePermission for the Chime media peer.
        client
            .relay(relay_addr)
            .expect("relay exists")
            .create_permission(t0, peer_addr)
            .expect("create permission");
        let perm_req = decode_stun(&client.poll_write().expect("create_permission").message);
        assert_eq!(perm_req.typ.method, METHOD_CREATE_PERMISSION);
        let perm_ok = build_signed(&[
            Box::new(perm_req.transaction_id),
            Box::new(MessageType::new(
                METHOD_CREATE_PERMISSION,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t0, perm_ok).expect("handle permission 200");
        assert!(matches!(
            client.poll_event(),
            Some(Event::CreatePermissionResponse(_, addr)) if addr == peer_addr
        ));

        // 3. Initial send_to triggers ChannelBind(peer, ch0) + SendIndication.
        client
            .relay(relay_addr)
            .expect("relay exists")
            .send_to(t0, b"pkt-0", peer_addr)
            .expect("initial send_to");
        let bind_req0 = decode_stun(&client.poll_write().expect("initial ChannelBind").message);
        assert_eq!(bind_req0.typ.method, METHOD_CHANNEL_BIND);
        let mut ch0 = ChannelNumber::default();
        ch0.get_from(&bind_req0).expect("ChannelNumber attr");
        // Drain accompanying SendIndication.
        let _send_ind = client.poll_write().expect("SendIndication");
        assert!(client.poll_write().is_none());

        let bind_ok0 = build_signed(&[
            Box::new(bind_req0.transaction_id),
            Box::new(MessageType::new(
                METHOD_CHANNEL_BIND,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t0, bind_ok0).expect("handle initial bind 200");

        // 4. First refresh at +5m (past PERM_LIFETIME = 300s) succeeds with nonce-1.
        let t1 = t0 + Duration::from_secs(301);
        run_refresh_timers(&mut client, t1);
        client
            .relay(relay_addr)
            .expect("relay exists")
            .send_to(t1, b"pkt-5m", peer_addr)
            .expect("5m send_to");
        let bind_req1 = decode_stun(&client.poll_write().expect("5m ChannelBind").message);
        assert_eq!(bind_req1.typ.method, METHOD_CHANNEL_BIND);
        let mut ch1 = ChannelNumber::default();
        ch1.get_from(&bind_req1).expect("ChannelNumber attr");
        assert_eq!(ch1, ch0, "5m refresh must keep original channel number");
        let _ch_data1 = client.poll_write().expect("5m ChannelData");
        let bind_ok1 = build_signed(&[
            Box::new(bind_req1.transaction_id),
            Box::new(MessageType::new(
                METHOD_CHANNEL_BIND,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t1, bind_ok1).expect("handle 5m bind 200");

        // 5. Second refresh at +10m hits 438 Stale Nonce (carrying nonce-2) while the server
        //    still holds `ch0` bound to `peer_addr`.
        let t2 = t1 + Duration::from_secs(301);
        // Stop short of the 600 s allocation and permission refreshes: step 6 fires those itself.
        run_refresh_timers(&mut client, t0 + Duration::from_secs(600));
        client
            .relay(relay_addr)
            .expect("relay exists")
            .send_to(t2, b"pkt-10m", peer_addr)
            .expect("10m send_to");
        let bind_req2 = decode_stun(&client.poll_write().expect("10m ChannelBind").message);
        assert_eq!(bind_req2.typ.method, METHOD_CHANNEL_BIND);
        let _ch_data2 = client.poll_write().expect("10m ChannelData");

        let bind_438 = build_signed(&[
            Box::new(bind_req2.transaction_id),
            Box::new(MessageType::new(METHOD_CHANNEL_BIND, CLASS_ERROR_RESPONSE)),
            Box::new(CODE_STALE_NONCE),
            Box::new(Realm::new(ATTR_REALM, realm.to_owned())),
            Box::new(Nonce::new(ATTR_NONCE, "nonce-2".to_owned())),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t2, bind_438).expect("handle 10m bind 438");

        // Inbound ChannelData on `ch0` must keep flowing (must NOT drop with
        // "no binding found for channel").
        let mut inbound = ChannelData {
            number: ch0,
            data: b"rtp-from-chime".to_vec(),
            ..Default::default()
        };
        inbound.encode();
        feed_from_turn(&mut client, t2, inbound.raw.clone())
            .expect("inbound ChannelData on original channel must survive 438 Stale Nonce");
        assert!(matches!(
            client.poll_event(),
            Some(Event::DataIndicationOrChannelData(Some(num), addr, payload))
                if num == ch0 && addr == peer_addr && payload.as_ref() == b"rtp-from-chime"
        ));

        // Client must automatically retry ChannelBind with the SAME channel number `ch0` and the
        // fresh `nonce-2`; RFC 8656 §12.2 requires the TURN server to reject any other channel
        // number for `peer_addr` with 400 Bad Request.
        let retry_msg = client
            .poll_write()
            .expect("438 Stale Nonce must immediately queue a ChannelBind retry");
        assert!(
            client.poll_write().is_none(),
            "438 must queue exactly one ChannelBind retry"
        );
        let retry_req = decode_stun(&retry_msg.message);
        assert_eq!(retry_req.typ.method, METHOD_CHANNEL_BIND);
        let mut retry_ch = ChannelNumber::default();
        retry_ch.get_from(&retry_req).expect("retry ChannelNumber");
        let retry_nonce = Nonce::get_from_as(&retry_req, ATTR_NONCE).expect("retry Nonce attr");
        assert_eq!(
            retry_ch, ch0,
            "ChannelBind retry after 438 must reuse channel {ch0}, not allocate a new number"
        );
        assert_eq!(
            retry_nonce.text, "nonce-2",
            "ChannelBind retry must use the fresh nonce from the 438 response"
        );

        let retry_resp = build_signed(&[
            Box::new(retry_req.transaction_id),
            Box::new(MessageType::new(
                METHOD_CHANNEL_BIND,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t2, retry_resp).expect("handle ChannelBind retry 200");
        assert!(
            client.poll_write().is_none(),
            "successful ChannelBind retry must not queue further binds"
        );

        // 6. Allocation Refresh and CreatePermission refreshes must also retry automatically on
        //    438 Stale Nonce without dropping the allocation or peer permissions.
        let t3 = t2 + Duration::from_secs(1);
        client.handle_timeout(t3).expect("trigger refresh timers");
        let refresh_req = decode_stun(&client.poll_write().expect("allocation Refresh").message);
        assert_eq!(refresh_req.typ.method, METHOD_REFRESH);
        let perm_refresh_req =
            decode_stun(&client.poll_write().expect("permission refresh").message);
        assert_eq!(perm_refresh_req.typ.method, METHOD_CREATE_PERMISSION);
        assert_names_only_peer(&perm_refresh_req);
        assert!(client.poll_write().is_none());

        let refresh_438 = build_signed(&[
            Box::new(refresh_req.transaction_id),
            Box::new(MessageType::new(METHOD_REFRESH, CLASS_ERROR_RESPONSE)),
            Box::new(CODE_STALE_NONCE),
            Box::new(Realm::new(ATTR_REALM, realm.to_owned())),
            Box::new(Nonce::new(ATTR_NONCE, "nonce-3".to_owned())),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t3, refresh_438).expect("handle Refresh 438");
        let refresh_retry = decode_stun(&client.poll_write().expect("Refresh 438 retry").message);
        assert!(client.poll_write().is_none());
        assert_eq!(refresh_retry.typ.method, METHOD_REFRESH);
        assert_eq!(
            Nonce::get_from_as(&refresh_retry, ATTR_NONCE)
                .expect("Refresh retry nonce")
                .text,
            "nonce-3"
        );
        let mut retry_lifetime = Lifetime::default();
        retry_lifetime
            .get_from(&refresh_retry)
            .expect("Refresh retry lifetime");
        assert_eq!(retry_lifetime.0, Duration::from_secs(600));
        let refresh_ok = build_signed(&[
            Box::new(refresh_retry.transaction_id),
            Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
            Box::new(Lifetime(Duration::from_secs(600))),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t3, refresh_ok).expect("handle Refresh retry 200");
        assert!(client.poll_write().is_none());

        let perm_438 = build_signed(&[
            Box::new(perm_refresh_req.transaction_id),
            Box::new(MessageType::new(
                METHOD_CREATE_PERMISSION,
                CLASS_ERROR_RESPONSE,
            )),
            Box::new(CODE_STALE_NONCE),
            Box::new(Realm::new(ATTR_REALM, realm.to_owned())),
            Box::new(Nonce::new(ATTR_NONCE, "nonce-4".to_owned())),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t3, perm_438).expect("handle CreatePermission 438");
        let perm_retry = decode_stun(
            &client
                .poll_write()
                .expect("CreatePermission 438 retry")
                .message,
        );
        assert!(client.poll_write().is_none());
        assert_eq!(perm_retry.typ.method, METHOD_CREATE_PERMISSION);
        assert_names_only_peer(&perm_retry);
        assert_eq!(
            Nonce::get_from_as(&perm_retry, ATTR_NONCE)
                .expect("CreatePermission retry nonce")
                .text,
            "nonce-4"
        );
        let perm_retry_ok = build_signed(&[
            Box::new(perm_retry.transaction_id),
            Box::new(MessageType::new(
                METHOD_CREATE_PERMISSION,
                CLASS_SUCCESS_RESPONSE,
            )),
            Box::new(integrity()),
            Box::new(FINGERPRINT),
        ]);
        feed_from_turn(&mut client, t3, perm_retry_ok).expect("handle CreatePermission retry 200");
        assert!(client.poll_write().is_none());

        // 7. Subsequent outbound and inbound packets continue using `ch0` cleanly.
        client
            .relay(relay_addr)
            .expect("relay exists")
            .send_to(t3, b"pkt-after-retry", peer_addr)
            .expect("send_to after 438 recovery");
        let out = client.poll_write().expect("ChannelData after retry");
        assert!(ChannelData::is_channel_data(&out.message));
        let mut decoded_out = ChannelData {
            raw: out.message.to_vec(),
            ..Default::default()
        };
        decoded_out.decode().expect("decode outbound ChannelData");
        assert_eq!(decoded_out.number, ch0);
        assert_eq!(decoded_out.data, b"pkt-after-retry");
    }

    #[tokio::test]
    async fn chime_rtc_content_sender_answer_negotiation_media_writes_and_codec_selection() {
        use rtc::stun::attributes::{ATTR_NONCE, ATTR_REALM};
        use rtc::stun::error_code::CODE_UNAUTHORIZED;
        use rtc::stun::fingerprint::FINGERPRINT;
        use rtc::stun::integrity::MessageIntegrity;
        use rtc::stun::message::{
            CLASS_ERROR_RESPONSE, CLASS_SUCCESS_RESPONSE, Getter as _, METHOD_ALLOCATE,
            METHOD_REFRESH, Message as StunMessage, MessageType,
        };
        use rtc::stun::textattrs::{Nonce, Realm};
        use rtc::turn::proto::lifetime::Lifetime;
        use rtc::turn::proto::relayaddr::RelayedAddress;

        // 1. H.264 profile & payload type selection across hw vs sw encoder capabilities.
        let (hw_pt, hw_fmtp) = outbound_h264_profile(crate::backend::MediaCapabilities {
            hw_h264_encode: true,
            ..Default::default()
        });
        assert_eq!(hw_pt, H264_HIGH_PAYLOAD_TYPE);
        assert_eq!(hw_fmtp, H264_HIGH_FMTP_LINE);
        let (sw_pt, sw_fmtp) = outbound_h264_profile(crate::backend::MediaCapabilities {
            hw_h264_encode: false,
            ..Default::default()
        });
        assert_eq!(sw_pt, H264_CONSTRAINED_BASELINE_PAYLOAD_TYPE);
        assert_eq!(sw_fmtp, H264_CONSTRAINED_BASELINE_FMTP_LINE);

        let make_codec = |pt: u8, mime: &str, fmtp: &str| RTCRtpCodecParameters {
            rtp_codec: rtc::rtp_transceiver::rtp_sender::RTCRtpCodec {
                mime_type: mime.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: Vec::new(),
            },
            payload_type: pt,
        };
        let codecs = vec![
            make_codec(102, MIME_TYPE_H264, "profile-level-id=42e01f"),
            make_codec(108, MIME_TYPE_H264, "profile-level-id=64001f"),
        ];
        assert_eq!(select_outbound_h264_payload_type(&codecs, true), Some(108));
        assert_eq!(select_outbound_h264_payload_type(&codecs, false), Some(102));
        let fallback_only = vec![make_codec(99, "video/VP8", "")];
        assert_eq!(
            select_outbound_h264_payload_type(&fallback_only, true),
            Some(99)
        );
        assert_eq!(select_outbound_h264_payload_type(&[], true), None);

        // 2. Content sender peer against in-process mock TURN: gather offer, apply normalized
        //    answer, attach RTCP video feedback, send keyframe request, write H.264 + Opus frames.
        let turn_sock = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind mock TURN");
        let turn_addr = turn_sock.local_addr().expect("turn addr");
        let relay_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51235);
        let crypto = rtc::crypto::default_provider().expect("crypto provider");
        let server = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let integrity = || {
                MessageIntegrity::new_long_term_integrity_with_provider(
                    "chime-user".to_owned(),
                    "chime.test".to_owned(),
                    "chime-pass".to_owned(),
                    crypto.crypto(),
                )
                .expect("integrity")
            };
            loop {
                let Ok((n, peer_addr)) = turn_sock.recv_from(&mut buf).await else {
                    break;
                };
                let mut msg = StunMessage::new();
                msg.raw = buf[..n].to_vec();
                if msg.decode().is_err() {
                    continue;
                }
                let mut resp = StunMessage::new();
                let built = match msg.typ.method {
                    METHOD_ALLOCATE if msg.get(ATTR_NONCE).is_err() => resp.build(&[
                        Box::new(msg.transaction_id),
                        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_ERROR_RESPONSE)),
                        Box::new(CODE_UNAUTHORIZED),
                        Box::new(Realm::new(ATTR_REALM, "chime.test".to_owned())),
                        Box::new(Nonce::new(ATTR_NONCE, "nonce-content".to_owned())),
                    ]),
                    METHOD_ALLOCATE => resp.build(&[
                        Box::new(msg.transaction_id),
                        Box::new(MessageType::new(METHOD_ALLOCATE, CLASS_SUCCESS_RESPONSE)),
                        Box::new(RelayedAddress {
                            ip: relay_addr.ip(),
                            port: relay_addr.port(),
                        }),
                        Box::new(Lifetime(Duration::from_secs(600))),
                        Box::new(integrity()),
                        Box::new(FINGERPRINT),
                    ]),
                    METHOD_REFRESH => {
                        let mut lifetime = Lifetime::default();
                        let release = lifetime.get_from(&msg).is_ok() && lifetime.0.is_zero();
                        resp.build(&[
                            Box::new(msg.transaction_id),
                            Box::new(MessageType::new(METHOD_REFRESH, CLASS_SUCCESS_RESPONSE)),
                            Box::new(Lifetime(if release {
                                Duration::ZERO
                            } else {
                                Duration::from_secs(600)
                            })),
                            Box::new(integrity()),
                            Box::new(FINGERPRINT),
                        ])
                    }
                    _ => continue,
                };
                if built.is_ok() {
                    let _ = turn_sock.send_to(&resp.raw, peer_addr).await;
                }
            }
        });

        let (state_tx, _state_rx) = mpsc::unbounded_channel();
        let turn = SdkTurnCredentials {
            username: Some("chime-user".into()),
            password: Some("chime-pass".into()),
            uris: vec![format!("turn:{turn_addr}?transport=udp")],
            ..Default::default()
        };
        let peer = ChimeRtcPeer::new_content_sender(&turn, state_tx)
            .await
            .expect("new_content_sender");
        let offer_sdp = peer.create_gathered_offer().await.expect("content offer");
        assert!(offer_sdp.contains("typ relay"));

        // Invalid answer SDP surfaces a WebRtc error.
        assert!(
            peer.set_remote_answer("not-valid-sdp".to_owned())
                .await
                .is_err()
        );

        // Turn the gathered offer into a matching remote answer SDP (flip setup:actpass -> active).
        let answer_sdp = offer_sdp
            .replace("a=setup:actpass", "a=setup:active")
            .replace("a=sendrecv", "a=recvonly");
        peer.set_remote_answer(answer_sdp)
            .await
            .expect("set_remote_answer succeeds");

        let (fb_tx, _fb_rx) = mpsc::unbounded_channel();
        peer.attach_video_feedback(fb_tx).await;
        peer.request_keyframe(12345).await;

        let opus = peer.opus_sender();
        let video = peer.video_sender();
        let before_pkts = peer.total_packets_sent();
        let before_bytes = peer.total_bytes_sent();
        opus.write_opus_frame(Bytes::from_static(&[0xF8, 0xFF, 0xFE]))
            .await
            .expect("write_opus_frame");
        // Annex-B IDR slice so H.264 packetizer emits packets and advances counters.
        video
            .write_h264_frame(
                vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xA0],
                Duration::from_millis(33),
            )
            .await
            .expect("write_h264_frame");
        assert_eq!(peer.total_packets_sent(), before_pkts + 2);
        assert_eq!(peer.total_bytes_sent(), before_bytes + 3 + 9);
        assert_eq!(peer.total_packets_received(), 0);
        assert_eq!(peer.total_bytes_received(), 0);

        peer.close().await;
        server.abort();
    }

    #[test]
    fn video_feedback_rtcp_interceptor_marks_feedback_and_passes_through_rtp_and_writes() {
        use rtc::interceptor::TaggedPacket;
        use rtc::sansio::Protocol as _;
        use rtc::shared::TransportContext;

        let mut ic = VideoFeedbackRtcpInterceptor::default();
        let now = Instant::now();
        let transport = TransportContext::default();

        // 1. Mixed RTCP bundle: PLI + REMB are forwarded with DeliverToApplication; ReceiverReport is filtered.
        let pli: Box<dyn rtc::rtcp::Packet> = Box::new(PictureLossIndication {
            sender_ssrc: 1,
            media_ssrc: 2,
        });
        let remb: Box<dyn rtc::rtcp::Packet> = Box::new(ReceiverEstimatedMaximumBitrate {
            sender_ssrc: 1,
            bitrate: 1_200_000.0,
            ssrcs: vec![2],
        });
        let rr: Box<dyn rtc::rtcp::Packet> =
            Box::new(rtc::rtcp::receiver_report::ReceiverReport::default());
        ic.handle_read(TaggedPacket {
            now,
            transport,
            message: AttributedPacket {
                attributes: Vec::new(),
                packet: InterceptorPacket::Rtcp(vec![pli, rr, remb]),
            },
        })
        .expect("handle_read rtcp");

        let out1 = ic.poll_read().expect("PLI packet forwarded");
        assert!(
            out1.message
                .attributes
                .iter()
                .any(|a| matches!(a, Attribute::DeliverToApplication))
        );
        let out2 = ic.poll_read().expect("REMB packet forwarded");
        assert!(
            out2.message
                .attributes
                .iter()
                .any(|a| matches!(a, Attribute::DeliverToApplication))
        );
        assert!(
            ic.poll_read().is_none(),
            "non-feedback RR must not be forwarded"
        );

        // 2. Non-RTCP (RTP) packet passes through untouched on read, and writes queue/drain FIFO.
        let make_rtp = || TaggedPacket {
            now,
            transport,
            message: AttributedPacket {
                attributes: Vec::new(),
                packet: InterceptorPacket::Rtp(rtc::rtp::Packet::default()),
            },
        };
        ic.handle_read(make_rtp()).expect("handle_read rtp");
        assert!(ic.poll_read().is_some());
        assert!(ic.poll_read().is_none());

        ic.handle_write(make_rtp()).expect("handle_write");
        assert!(ic.poll_write().is_some());
        assert!(ic.poll_write().is_none());
    }
}
