//! Bounded, sanitized per-huddle JSONL flight recorder for reproducing live Chime / WebRTC /
//! codec issues via TDD tests.
//!
//! Captures only protocol structure and pipeline milestones (sanitized SDP offers/answers with
//! ICE credentials, fingerprints, and IP addresses stripped; `INDEX` sources; `SUBSCRIBE_ACK`
//! track mappings; `on_track` / first-packet / first-frame milestones; tile-routing misses; and
//! ~30-byte codec sequence headers on HW decode rejection). Never logs credentials, IPs, audio
//! PCM, or screen pixels.
//!
//! Persists the active / most recent huddle's trace to `huddle-last.jsonl` next to `slackless.log`
//! and keeps an in-memory copy for one-click copy from the Huddle Diagnostics drawer.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::proto::{
    SdkIndexFrame, SdkSignalFrame, SdkTrackMapping, SdkVideoSubscriptionConfiguration,
};
use crate::signaling::RemoteVideoSource;
use crate::{HuddleError, Result};

/// Maximum number of JSONL events kept in memory / written per huddle session.
pub const MAX_TRACE_EVENTS: usize = 512;
/// Hard cap on total serialized JSONL bytes per huddle session (256 KiB).
pub const MAX_TRACE_BYTES: usize = 256 * 1024;
/// Maximum codec header bytes recorded in hex on a HW decoder rejection (covers AV1 seq header
/// OBUs and H.264 SPS+PPS without ever capturing frame slices).
const MAX_CODEC_HEADER_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedVideoSource {
    pub stream_id: u32,
    pub group_id: u32,
    pub attendee_id: String,
    pub user_id: String,
    pub is_content: bool,
    pub max_bitrate_kbps: u32,
}

impl From<&RemoteVideoSource> for RecordedVideoSource {
    fn from(s: &RemoteVideoSource) -> Self {
        Self {
            stream_id: s.stream_id,
            group_id: s.group_id,
            attendee_id: s.attendee_id.clone(),
            user_id: s.user_id.to_string(),
            is_content: s.is_content,
            max_bitrate_kbps: s.max_bitrate_kbps,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedVideoSub {
    pub mid: Option<String>,
    pub attendee_id: Option<String>,
    pub stream_id: Option<u32>,
    pub group_id: Option<u32>,
    pub target_bitrate_kbps: Option<u32>,
}

impl From<&SdkVideoSubscriptionConfiguration> for RecordedVideoSub {
    fn from(c: &SdkVideoSubscriptionConfiguration) -> Self {
        Self {
            mid: c.mid.clone(),
            attendee_id: c.attendee_id.clone(),
            stream_id: c.stream_id,
            group_id: c.group_id,
            target_bitrate_kbps: c.target_bitrate_kbps,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedTrackMapping {
    pub stream_id: Option<u32>,
    pub ssrc: Option<u32>,
    pub track_label: Option<String>,
}

impl From<&SdkTrackMapping> for RecordedTrackMapping {
    fn from(t: &SdkTrackMapping) -> Self {
        Self {
            stream_id: t.stream_id,
            ssrc: t.ssrc,
            track_label: t.track_label.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FlightEvent {
    SessionStart {
        channel: String,
        attendee_id: String,
        backend: String,
        hw_h264_decode: bool,
        hw_av1_decode: bool,
        prefer_h264_over_av1: bool,
    },
    JoinAck {
        video_subscription_limit: u32,
        wants_compressed_sdp: bool,
        turn_udp_count: usize,
        turn_total_count: usize,
    },
    Index {
        raw_count: usize,
        deduped_count: usize,
        audio_only: bool,
        codec_intersection: Vec<i32>,
        sources: Vec<RecordedVideoSource>,
    },
    Subscribe {
        renegotiation: bool,
        duplex: i32,
        send_video: bool,
        receive_stream_ids: Vec<u32>,
        subscriptions: Vec<RecordedVideoSub>,
        sdp_offer: String,
    },
    SubscribeAck {
        renegotiation: bool,
        tracks: Vec<RecordedTrackMapping>,
        mid_to_ssrc: Vec<(String, u32)>,
        sdp_answer_raw: String,
        sdp_answer_normalized: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        apply_error: Option<String>,
    },
    RemoteVideoUpdate {
        removed_mids: Vec<String>,
    },
    PeerState {
        state: String,
    },
    RemoteTrackAttached {
        ssrc: u32,
        mid: String,
        track_id: String,
        mime: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pt: Option<u8>,
        source: String,
    },
    RemoteFirstPacket {
        ssrc: u32,
        mid: String,
        mime: String,
        pt: u8,
        seq: u16,
        marker: bool,
        bytes: usize,
    },
    RemoteFirstFrame {
        ssrc: u32,
        mid: String,
        mime: String,
        backend: String,
        width: u32,
        height: u32,
        decode_us: u64,
        tile: String,
    },
    RemoteTileMiss {
        ssrc: u32,
        mid: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        mapped_stream_id: Option<u32>,
        remote_sources: Vec<(String, u32, bool)>,
    },
    UnsupportedVideoCodec {
        ssrc: u32,
        mid: String,
        mime: String,
    },
    CodecHeaderRejected {
        codec: String,
        backend: String,
        header_hex: String,
        fell_back_to_sw: bool,
    },
    SessionEnd {
        reason: String,
    },
}

/// One timestamped JSONL entry in a huddle flight-recorder trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightRecord {
    pub t_ms: u64,
    #[serde(flatten)]
    pub event: FlightEvent,
}

/// Default on-disk path for the most recent huddle's sanitized flight-recorder trace, stored
/// alongside `slackless.log`.
pub fn default_trace_path() -> PathBuf {
    if let Some(dir) = slackless_paths::logs_dir() {
        return dir.join("huddle-last.jsonl");
    }
    std::env::temp_dir().join("slackless-huddle-last.jsonl")
}

/// Strip sensitive/noisy transport lines (ICE ufrag/pwd, DTLS fingerprints, ICE candidates,
/// origin/connection IPs, and SSRC `cname` values) from an SDP while preserving every media
/// negotiation attribute needed to replay a Chime offer/answer in tests.
pub fn sanitize_sdp(raw: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        let keep_verbatim = trimmed.starts_with("v=")
            || trimmed.starts_with("s=")
            || trimmed.starts_with("t=")
            || trimmed.starts_with("m=")
            || trimmed.starts_with("a=group:")
            || trimmed.starts_with("a=msid-semantic:")
            || trimmed == "a=extmap-allow-mixed"
            || trimmed.starts_with("a=mid:")
            || trimmed.starts_with("a=setup:")
            || trimmed == "a=sendrecv"
            || trimmed == "a=sendonly"
            || trimmed == "a=recvonly"
            || trimmed == "a=inactive"
            || trimmed == "a=rtcp-mux"
            || trimmed.starts_with("a=rtpmap:")
            || trimmed.starts_with("a=fmtp:")
            || trimmed.starts_with("a=rtcp-fb:")
            || trimmed.starts_with("a=extmap:")
            || trimmed.starts_with("a=msid:")
            || trimmed.starts_with("a=ssrc-group:")
            || trimmed.starts_with("a=rid:")
            || trimmed.starts_with("a=simulcast:");
        if keep_verbatim {
            kept.push(trimmed.to_owned());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("a=ssrc:") {
            let mut parts = rest.splitn(2, ' ');
            if let (Some(ssrc), Some(attr)) = (parts.next(), parts.next()) {
                if attr.starts_with("cname:") {
                    kept.push(format!("a=ssrc:{ssrc} cname:redacted"));
                } else {
                    kept.push(trimmed.to_owned());
                }
            }
        }
    }
    kept.join("\n")
}

/// Extract the `OBU_SEQUENCE_HEADER` (`obu_type == 1`) OBU slice from an AV1 low-overhead
/// temporal unit (typically 12–20 bytes; contains only profile/dimensions/color metadata, never
/// image pixels).
pub fn extract_av1_sequence_header_obu(unit: &[u8]) -> Option<&[u8]> {
    let mut pos = 0usize;
    while pos < unit.len() {
        let hdr = unit[pos];
        let obu_type = (hdr >> 3) & 0x0f;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        let hdr_len = if has_ext { 2 } else { 1 };
        if pos + hdr_len > unit.len() {
            return None;
        }
        let (payload_len, size_len) = if has_size {
            let mut val = 0usize;
            let mut consumed = 0usize;
            let mut done = false;
            for (i, &b) in unit[pos + hdr_len..].iter().take(8).enumerate() {
                val |= ((b & 0x7f) as usize) << (i * 7);
                consumed = i + 1;
                if (b & 0x80) == 0 {
                    done = true;
                    break;
                }
            }
            if !done {
                return None;
            }
            (val, consumed)
        } else {
            (unit.len() - (pos + hdr_len), 0)
        };
        let total = hdr_len
            .checked_add(size_len)
            .and_then(|n| n.checked_add(payload_len))?;
        if pos + total > unit.len() {
            return None;
        }
        if obu_type == 1 {
            return Some(&unit[pos..pos + total.min(MAX_CODEC_HEADER_BYTES)]);
        }
        pos += total;
    }
    None
}

/// Extract SPS (`nal_type == 7`) and PPS (`nal_type == 8`) NALUs from an H.264 Annex-B access
/// unit (contains only codec parameter sets, never image slices).
pub fn extract_h264_sps_pps(annex_b: &[u8]) -> Option<Vec<u8>> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else if i + 4 <= annex_b.len()
            && annex_b[i] == 0
            && annex_b[i + 1] == 0
            && annex_b[i + 2] == 0
            && annex_b[i + 3] == 1
        {
            starts.push((i, i + 4));
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (idx, &(_, body_start)) in starts.iter().enumerate() {
        let end = starts
            .get(idx + 1)
            .map_or(annex_b.len(), |&(next_start, _)| next_start);
        if body_start >= end {
            continue;
        }
        let nal_type = annex_b[body_start] & 0x1f;
        if nal_type == 7 || nal_type == 8 {
            let nal = &annex_b[body_start..end];
            if out.len() + 4 + nal.len() > MAX_CODEC_HEADER_BYTES {
                break;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    (!out.is_empty()).then_some(out)
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    let bytes = hex.as_bytes();
    let (pairs, rem) = bytes.as_chunks::<2>();
    if !rem.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(pairs.len());
    for &[hi_b, lo_b] in pairs {
        let hi = (hi_b as char).to_digit(16)?;
        let lo = (lo_b as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

struct RecorderInner {
    started: Instant,
    lines: Vec<String>,
    total_bytes: usize,
    truncated: bool,
    path: Option<PathBuf>,
}

/// Thread-safe, bounded JSONL flight recorder for a single huddle session.
pub struct HuddleFlightRecorder {
    inner: Mutex<RecorderInner>,
}

impl HuddleFlightRecorder {
    /// Create an in-memory-only flight recorder (never touches the filesystem).
    pub fn new_in_memory() -> Arc<Self> {
        Self::new_with_path(None)
    }

    /// Create a flight recorder that mirrors JSONL lines to `path` (truncating any previous
    /// session trace at `path`).
    pub fn new_with_path(path: Option<PathBuf>) -> Arc<Self> {
        if let Some(p) = path.as_deref() {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(p, b"");
        }
        Arc::new(Self {
            inner: Mutex::new(RecorderInner {
                started: Instant::now(),
                lines: Vec::new(),
                total_bytes: 0,
                truncated: false,
                path,
            }),
        })
    }

    /// Record one structured milestone event. Drops silently once the session hits
    /// [`MAX_TRACE_EVENTS`] or [`MAX_TRACE_BYTES`].
    pub fn record(&self, event: FlightEvent) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.truncated {
            return;
        }
        let rec = FlightRecord {
            t_ms: guard.started.elapsed().as_millis() as u64,
            event,
        };
        let Ok(line) = serde_json::to_string(&rec) else {
            return;
        };
        let next_bytes = guard.total_bytes.saturating_add(line.len() + 1);
        if guard.lines.len() >= MAX_TRACE_EVENTS || next_bytes > MAX_TRACE_BYTES {
            guard.truncated = true;
            return;
        }
        if let Some(path) = guard.path.as_deref() {
            append_line(path, &line);
        }
        guard.total_bytes = next_bytes;
        guard.lines.push(line);
    }

    /// Serialize the recorded session trace as newline-delimited JSON.
    pub fn to_jsonl(&self) -> String {
        let Ok(guard) = self.inner.lock() else {
            return String::new();
        };
        if guard.lines.is_empty() {
            return String::new();
        }
        let mut out = guard.lines.join("\n");
        out.push('\n');
        out
    }

    pub fn event_count(&self) -> usize {
        self.inner.lock().map(|g| g.lines.len()).unwrap_or(0)
    }
}

fn append_line(path: &Path, line: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

static ACTIVE_RECORDER: OnceLock<Mutex<Option<Arc<HuddleFlightRecorder>>>> = OnceLock::new();

fn active_slot() -> &'static Mutex<Option<Arc<HuddleFlightRecorder>>> {
    ACTIVE_RECORDER.get_or_init(|| Mutex::new(None))
}

/// Start a fresh huddle flight recorder, writing to `override_path` when provided (used by tests
/// to keep traces inside temporary directories) or falling back to [`default_trace_path()`].
pub fn begin_session_trace_at(
    channel: &str,
    attendee_id: &str,
    override_path: Option<PathBuf>,
) -> Arc<HuddleFlightRecorder> {
    let path = match override_path {
        Some(p) => Some(p),
        None if cfg!(test) => None,
        None => Some(default_trace_path()),
    };
    let rec = HuddleFlightRecorder::new_with_path(path);
    let backend = crate::backend::platform_backend();
    let caps = backend.capabilities();
    rec.record(FlightEvent::SessionStart {
        channel: channel.to_owned(),
        attendee_id: attendee_id.to_owned(),
        backend: backend.name().to_owned(),
        hw_h264_decode: caps.hw_h264_decode,
        hw_av1_decode: caps.hw_av1_decode,
        prefer_h264_over_av1: caps.prefer_h264_over_av1(),
    });
    if let Ok(mut slot) = active_slot().lock() {
        *slot = Some(Arc::clone(&rec));
    }
    rec
}

/// Install an explicit recorder (used by tests to verify global trace capture without disk I/O).
pub fn set_active_recorder(rec: Option<Arc<HuddleFlightRecorder>>) {
    if let Ok(mut slot) = active_slot().lock() {
        *slot = rec;
    }
}

/// Record an event onto the currently active huddle flight recorder, if any.
pub fn record_global(event: FlightEvent) {
    let rec = active_slot().lock().ok().and_then(|g| g.clone());
    if let Some(rec) = rec {
        rec.record(event);
    }
}

/// Convenience helper for recording an `SdkIndexFrame` + its deduplicated remote sources.
pub fn record_index(index: &SdkIndexFrame, deduped: &[RemoteVideoSource], audio_only: bool) {
    record_global(FlightEvent::Index {
        raw_count: index.sources.len(),
        deduped_count: deduped.len(),
        audio_only,
        codec_intersection: index.supported_receive_codec_intersection.clone(),
        sources: deduped.iter().map(RecordedVideoSource::from).collect(),
    });
}

/// Convenience helper for recording an outbound Chime `SUBSCRIBE` frame + sanitized SDP offer.
pub fn record_subscribe(
    renegotiation: bool,
    send_video: bool,
    frame: &SdkSignalFrame,
    sdp_offer: &str,
) {
    if let Some(sub_body) = frame.sub.as_ref() {
        record_global(FlightEvent::Subscribe {
            renegotiation,
            send_video,
            duplex: sub_body.duplex.unwrap_or(0),
            receive_stream_ids: sub_body.receive_stream_ids.clone(),
            subscriptions: sub_body
                .video_subscription_configuration
                .iter()
                .map(RecordedVideoSub::from)
                .collect(),
            sdp_offer: sanitize_sdp(sdp_offer),
        });
    }
}

/// Convenience helper for recording an outbound Chime `REMOTE_VIDEO_UPDATE` unsubscribe.
pub fn record_remote_video_update(removed_mids: &[String]) {
    if !removed_mids.is_empty() {
        record_global(FlightEvent::RemoteVideoUpdate {
            removed_mids: removed_mids.to_vec(),
        });
    }
}

/// Return the JSONL trace of the active or most recent huddle session (falling back to the last
/// saved `huddle-last.jsonl` on disk outside tests).
pub fn last_huddle_trace_jsonl() -> String {
    if let Some(rec) = active_slot().lock().ok().and_then(|g| g.clone()) {
        let text = rec.to_jsonl();
        if !text.is_empty() {
            return text;
        }
    }
    if !cfg!(test)
        && let Ok(text) = fs::read_to_string(default_trace_path())
    {
        return text;
    }
    String::new()
}

/// Parse a recorded `huddle-last.jsonl` trace back into structured [`FlightRecord`]s for offline
/// TDD replay tests.
pub fn parse_trace_jsonl(jsonl: &str) -> Result<Vec<FlightRecord>> {
    let mut out = Vec::new();
    for (ix, line) in jsonl.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: FlightRecord = serde_json::from_str(trimmed).map_err(|e| {
            HuddleError::Signaling(format!("invalid flight trace line {}: {e}", ix + 1))
        })?;
        out.push(rec);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn sanitize_sdp_strips_secrets_and_ips_while_preserving_media_negotiation() {
        let raw = concat!(
            "v=0\r\n",
            "o=- 123456 2 IN IP4 10.0.1.42\r\n",
            "s=-\r\n",
            "t=0 0\r\n",
            "a=group:BUNDLE 0 1 2\r\n",
            "a=msid-semantic:WMS *\r\n",
            "a=fingerprint:sha-256 AA:BB:CC:DD\r\n",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
            "c=IN IP4 203.0.113.5\r\n",
            "a=ice-ufrag:secretufrag\r\n",
            "a=ice-pwd:supersecretpassword\r\n",
            "a=candidate:1 1 udp 2130706431 203.0.113.5 54321 typ relay\r\n",
            "a=mid:0\r\n",
            "a=sendrecv\r\n",
            "a=rtpmap:111 opus/48000/2\r\n",
            "a=ssrc:1001 cname:user@laptop.local\r\n",
            "a=ssrc:1001 msid:stream0 track0\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 45 108\r\n",
            "a=mid:2\r\n",
            "a=sendonly\r\n",
            "a=rtpmap:45 AV1/90000\r\n",
            "a=rtpmap:108 H264/90000\r\n",
            "a=fmtp:108 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
            "a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
            "a=ssrc-group:FID 2002 2003\r\n",
            "a=ssrc:2002 cname:peer-host\r\n",
        );

        let clean = sanitize_sdp(raw);
        for secret in [
            "10.0.1.42",
            "203.0.113.5",
            "secretufrag",
            "supersecretpassword",
            "AA:BB:CC:DD",
            "typ relay",
            "user@laptop.local",
            "peer-host",
        ] {
            assert!(
                !clean.contains(secret),
                "sanitized SDP leaked {secret:?}:\n{clean}"
            );
        }
        for required in [
            "a=group:BUNDLE 0 1 2",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111",
            "a=mid:0",
            "a=ssrc:1001 cname:redacted",
            "a=ssrc:1001 msid:stream0 track0",
            "m=video 9 UDP/TLS/RTP/SAVPF 45 108",
            "a=mid:2",
            "a=sendonly",
            "a=rtpmap:45 AV1/90000",
            "a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid",
            "a=ssrc-group:FID 2002 2003",
            "a=ssrc:2002 cname:redacted",
        ] {
            assert!(
                clean.contains(required),
                "sanitized SDP missing {required:?}:\n{clean}"
            );
        }
    }

    #[test]
    fn extract_codec_headers_pulls_only_sequence_metadata_and_round_trips_hex() {
        // Real 64x64 AV1 keyframe (TD + OBU_SEQUENCE_HEADER + OBU_FRAME)
        const AV1_TU: &[u8] = &[
            0x12, 0x00, 0x0a, 0x0d, 0x00, 0x00, 0x00, 0x02, 0xaf, 0xff, 0x9f, 0xff, 0x02, 0x04,
            0x04, 0x0d, 0x08, 0x32, 0x16, 0x10, 0x01, 0x92, 0x00, 0x08, 0x20, 0x82, 0x20, 0xb4,
            0x55, 0x56, 0xd4, 0x84, 0x1e, 0x85, 0x0a, 0xaf, 0xf4, 0xf8, 0x5e, 0x28, 0x15,
        ];
        let seq = extract_av1_sequence_header_obu(AV1_TU).expect("must find OBU_SEQUENCE_HEADER");
        assert_eq!(seq, &AV1_TU[2..17]);
        assert_eq!(hex_to_bytes(&bytes_to_hex(seq)).as_deref(), Some(seq));

        // H.264 Annex-B with SPS (0x67), PPS (0x68), and IDR slice (0x65): keeps only SPS+PPS.
        let h264 = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 1, 0x68, 0xce, 0x3c, 0, 0, 0, 1, 0x65, 0xaa,
            0xbb, 0xcc,
        ];
        let sps_pps = extract_h264_sps_pps(&h264).expect("must extract SPS+PPS");
        assert_eq!(
            sps_pps,
            vec![
                0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x3c
            ]
        );
        assert!(hex_to_bytes("abc").is_none());
        assert!(hex_to_bytes("zz").is_none());
    }

    #[test]
    fn flight_recorder_bounds_size_persists_to_disk_and_replays_into_sdp_normalizer() {
        let dir =
            std::env::temp_dir().join(format!("slackless-flight-test-{}", std::process::id()));
        let path = dir.join("huddle-last.jsonl");
        let rec = HuddleFlightRecorder::new_with_path(Some(path.clone()));

        let chime_answer = concat!(
            "v=0\r\n",
            "o=- 1 2 IN IP4 198.51.100.9\r\n",
            "s=-\r\n",
            "t=0 0\r\n",
            "a=group:BUNDLE 0 1 2\r\n",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
            "a=mid:0\r\n",
            "a=sendrecv\r\n",
            "a=ssrc:1001 cname:secret\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 45 108\r\n",
            "a=mid:2\r\n",
            "a=sendonly\r\n",
            "a=rtpmap:45 AV1/90000\r\n",
        );
        let mid_to_ssrc = HashMap::from([("2".to_owned(), 44_444u32)]);
        let normalized = crate::rtc::normalize_chime_sdp_answer(chime_answer, &mid_to_ssrc);

        rec.record(FlightEvent::SubscribeAck {
            renegotiation: true,
            tracks: vec![RecordedTrackMapping {
                stream_id: Some(7),
                ssrc: Some(44_444),
                track_label: Some("peer#content".into()),
            }],
            mid_to_ssrc: vec![("2".into(), 44_444)],
            sdp_answer_raw: sanitize_sdp(chime_answer),
            sdp_answer_normalized: sanitize_sdp(&normalized),
            apply_error: None,
        });

        let disk_jsonl = fs::read_to_string(&path).expect("trace written to disk");
        assert_eq!(disk_jsonl, rec.to_jsonl());

        // Replay: parse JSONL back and re-run normalize_chime_sdp_answer on the recorded raw SDP.
        let records = parse_trace_jsonl(&disk_jsonl).expect("valid JSONL trace");
        assert_eq!(records.len(), 1);
        match &records[0].event {
            FlightEvent::SubscribeAck {
                mid_to_ssrc: recorded_map,
                sdp_answer_raw,
                ..
            } => {
                let map: HashMap<String, u32> = recorded_map.iter().cloned().collect();
                let replayed = crate::rtc::normalize_chime_sdp_answer(sdp_answer_raw, &map);
                assert!(replayed.contains("a=msid:chime-stream-0 chime-track-0"));
                assert!(replayed.contains("a=msid:chime-stream-2 chime-track-2"));
                assert!(replayed.contains("a=ssrc:44444 cname:chime-2"));
            }
            other => panic!("unexpected record: {other:?}"),
        }

        // Enforce MAX_TRACE_EVENTS cap so long calls never grow memory or disk unboundedly.
        for i in 0..(MAX_TRACE_EVENTS + 50) {
            rec.record(FlightEvent::PeerState {
                state: format!("state-{i}"),
            });
        }
        assert_eq!(rec.event_count(), MAX_TRACE_EVENTS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_h264_sps_pps_ignores_trailing_start_codes() {
        let sps_body = [0x67, 0x42, 0x00, 0x1e];
        let mut annex_b_3 = vec![0, 0, 0, 1];
        annex_b_3.extend_from_slice(&sps_body);
        annex_b_3.extend_from_slice(&[0, 0, 1]);
        assert_eq!(
            extract_h264_sps_pps(&annex_b_3),
            Some(vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e])
        );

        let mut annex_b_4 = vec![0, 0, 1];
        annex_b_4.extend_from_slice(&sps_body);
        annex_b_4.extend_from_slice(&[0, 0, 0, 1]);
        assert_eq!(
            extract_h264_sps_pps(&annex_b_4),
            Some(vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e])
        );
    }

    #[test]
    fn begin_session_trace_at_writes_only_to_temp_path_and_never_touches_default_path() {
        let dir =
            std::env::temp_dir().join(format!("slackless-flight-isolate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let temp_path = dir.join("huddle-last.jsonl");
        let real_path = default_trace_path();
        let real_before = fs::metadata(&real_path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));

        let rec = begin_session_trace_at("C0ISO", "att-iso", Some(temp_path.clone()));
        rec.record(FlightEvent::SessionEnd {
            reason: "test_done".into(),
        });
        assert!(rec.event_count() >= 2);

        let on_disk = fs::read_to_string(&temp_path).expect("temp trace written");
        let parsed = parse_trace_jsonl(&on_disk).expect("valid trace jsonl");
        assert!(
            parsed.iter().any(|e| matches!(
                &e.event,
                FlightEvent::SessionStart { channel, attendee_id, .. }
                    if channel == "C0ISO" && attendee_id == "att-iso"
            )),
            "temp trace must contain SessionStart for C0ISO"
        );
        assert!(
            parsed.iter().any(|e| matches!(
                &e.event,
                FlightEvent::SessionEnd { reason } if reason == "test_done"
            )),
            "temp trace must contain SessionEnd for test_done"
        );

        let real_after = fs::metadata(&real_path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        assert_eq!(
            real_after, real_before,
            "begin_session_trace_at must not touch default_trace_path {real_path:?}"
        );
        set_active_recorder(None);
        let _ = fs::remove_dir_all(&dir);
    }
}
