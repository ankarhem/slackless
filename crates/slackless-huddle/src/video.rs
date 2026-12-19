//! Native H.264 video pipeline: webcam capture (`AVFoundation` on macOS, `nokhwa` on
//! Linux/Windows), software portrait background blur, Cisco OpenH264 encode/decode (`openh264`),
//! and RTP H.264 depacketization for Chime SFU.

use std::sync::{Arc, Mutex};

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder as H264Encoder, EncoderConfig, FrameRate, IntraFramePeriod,
    RateControlMode, UsageType,
};
use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSlices};
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packetizer::Depacketizer as _;
use slackless_types::UserId;
use tokio::sync::mpsc;

use crate::backend::{
    CameraConfig, CameraHandle, CameraPreviewConfig, CameraPreviewHandle, VideoDecoderHandle,
    VideoFrameSink, platform_backend,
};
use crate::{HuddleError, Result};

/// Maximum dimensions for webcam capture (720p, even numbers required for YUV420).
pub const CAMERA_MAX_W: u32 = 1280;
pub const CAMERA_MAX_H: u32 = 720;
/// Target webcam frame rate for hardware capture.
pub const CAMERA_MAX_FPS: u32 = 24;
/// Target average H.264 bitrate for webcam streams (1.2 Mbps).
pub const CAMERA_BITRATE_BPS: u32 = 1_200_000;

/// Maximum queued outbound H.264 frames before trimming stale backlog during egress stalls.
pub(crate) const MAX_H264_EGRESS_BACKLOG: usize = 30;

/// The `nal_unit_type` (low five bits of the NAL header) of each NAL unit in an Annex-B access
/// unit.
pub(crate) fn annex_b_nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    annex_b_nals(data).map(|nal| nal[0] & 0x1F)
}

/// Returns `true` when an Annex-B H.264 access unit contains an IDR slice (NAL type 5) or SPS
/// (NAL type 7).
pub(crate) fn annex_b_contains_idr(data: &[u8]) -> bool {
    annex_b_nal_types(data).any(|nal_type| nal_type == 5 || nal_type == 7)
}

/// If `rx` has accumulated more than `max_backlog` encoded H.264 frames behind a slow network
/// write, drain the backlog to the newest frame and report whether a fresh keyframe is needed
/// (i.e., the newest frame is not itself an IDR/SPS) so memory stays bounded and the decoder
/// immediately recovers cleanly on the next keyframe.
pub(crate) fn trim_h264_backlog(
    first: Vec<u8>,
    rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    max_backlog: usize,
) -> (Vec<u8>, usize, bool) {
    if rx.len() <= max_backlog {
        return (first, 0, false);
    }
    let mut latest = first;
    let mut dropped = 0usize;
    while let Ok(next) = rx.try_recv() {
        latest = next;
        dropped += 1;
    }
    let needs_keyframe = !annex_b_contains_idr(&latest);
    (latest, dropped, needs_keyframe)
}

/// Platform-extensible backing storage for a decoded or captured [`VideoFrame`].
#[derive(Debug, Clone)]
pub enum VideoFrameData {
    /// Portable tightly-packed BGRA8888 CPU pixel buffer.
    Bgra(Arc<Vec<u8>>),
    /// Zero-copy macOS `IOSurface`-backed `420f` `CVPixelBuffer` rendered directly by Metal.
    #[cfg(target_os = "macos")]
    MacSurface(Arc<crate::macos::MacVideoSurface>),
}

/// One decoded or captured video frame (zero-copy GPU surface on macOS, or portable BGRA8888).
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub data: VideoFrameData,
}

impl VideoFrame {
    /// Construct a portable BGRA8888 [`VideoFrame`].
    pub fn from_bgra(width: u32, height: u32, bgra: Vec<u8>) -> Self {
        Self {
            width,
            height,
            data: VideoFrameData::Bgra(Arc::new(bgra)),
        }
    }

    /// Wrap a zero-copy macOS `IOSurface`-backed `CVPixelBuffer`.
    #[cfg(target_os = "macos")]
    pub fn from_mac_surface(surface: crate::macos::MacVideoSurface) -> Self {
        Self {
            width: surface.width(),
            height: surface.height(),
            data: VideoFrameData::MacSurface(Arc::new(surface)),
        }
    }

    /// Borrow the underlying zero-copy macOS GPU surface if this frame is GPU-backed.
    #[cfg(target_os = "macos")]
    pub fn mac_surface(&self) -> Option<&Arc<crate::macos::MacVideoSurface>> {
        match &self.data {
            VideoFrameData::MacSurface(s) => Some(s),
            VideoFrameData::Bgra(_) => None,
        }
    }

    /// Extract owned BGRA8888 bytes without cloning when uniquely owned (`Arc::try_unwrap`),
    /// or convert from a GPU surface via hardware-accelerated readback.
    pub fn into_bgra(self) -> Option<(u32, u32, Vec<u8>)> {
        match self.data {
            VideoFrameData::Bgra(arc) => {
                let bytes = Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone());
                Some((self.width, self.height, bytes))
            }
            #[cfg(target_os = "macos")]
            VideoFrameData::MacSurface(surface) => surface.to_bgra_fit(0, 0),
        }
    }

    /// Obtain BGRA8888 bytes fit within `(max_w, max_h)` (pass `0, 0` for native size).
    /// On macOS GPU surfaces, uses NEON `vImage` YCbCr->BGRA + high-quality downscaling.
    pub fn to_bgra_fit(&self, max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>)> {
        let _ = (max_w, max_h);
        match &self.data {
            VideoFrameData::Bgra(arc) => Some((self.width, self.height, (**arc).clone())),
            #[cfg(target_os = "macos")]
            VideoFrameData::MacSurface(surface) => surface.to_bgra_fit(max_w, max_h),
        }
    }
}

impl PartialEq for VideoFrame {
    fn eq(&self, other: &Self) -> bool {
        if self.width != other.width || self.height != other.height {
            return false;
        }
        match (&self.data, &other.data) {
            (VideoFrameData::Bgra(a), VideoFrameData::Bgra(b)) => Arc::ptr_eq(a, b),
            #[cfg(target_os = "macos")]
            (VideoFrameData::MacSurface(a), VideoFrameData::MacSurface(b)) => Arc::ptr_eq(a, b),
            #[cfg(target_os = "macos")]
            _ => false,
        }
    }
}

/// Identifies which tile a [`VideoFrame`] belongs to in the Huddle window.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoTileKey {
    LocalCamera,
    LocalScreen,
    RemoteCamera(UserId),
    RemoteScreen(UserId),
}

/// One enumerated local camera device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDeviceInfo {
    pub index: usize,
    pub name: String,
}

/// Normalize a raw OS camera label, trimming whitespace and synthesizing `"Camera N"` for empty
/// or missing labels.
pub(crate) fn normalize_camera_name(index: usize, raw_name: Option<&str>) -> String {
    match raw_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => name.to_owned(),
        None => format!("Camera {}", index + 1),
    }
}

/// Normalize a raw list of `(index, optional_name)` camera entries into [`CameraDeviceInfo`] values,
/// preserving enumeration order while ensuring unique indices and non-empty labels.
pub(crate) fn normalize_camera_devices<I>(raw: I) -> Vec<CameraDeviceInfo>
where
    I: IntoIterator<Item = (usize, Option<String>)>,
{
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, raw_name) in raw {
        if !seen.insert(index) {
            continue;
        }
        let name = normalize_camera_name(index, raw_name.as_deref());
        out.push(CameraDeviceInfo { index, name });
    }
    out
}

/// Resolve a requested camera index against enumerated devices, falling back to the primary
/// (first) available device when `requested` is `None` or no longer present.
pub fn select_camera_index(
    requested: Option<usize>,
    devices: &[CameraDeviceInfo],
) -> Option<usize> {
    if let Some(req) = requested
        && devices.iter().any(|d| d.index == req)
    {
        return Some(req);
    }
    devices.first().map(|d| d.index)
}

/// Enumerate all host cameras via the active platform [`crate::backend::MediaBackend`].
pub fn list_cameras() -> Vec<CameraDeviceInfo> {
    crate::backend::platform_backend().list_cameras()
}

/// Encode RGB888 or I420 YUV frames into Annex-B H.264 NAL units via Cisco OpenH264.
pub struct H264VideoEncoder {
    encoder: H264Encoder,
    frame_count: u64,
    keyframe_interval: u64,
}

impl H264VideoEncoder {
    /// Camera-tuned H.264 encoder (1.5 Mbps, 24 fps, multi-threaded).
    pub fn new() -> Result<Self> {
        Self::new_camera()
    }

    pub fn new_camera() -> Result<Self> {
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(1_500_000))
            .max_frame_rate(FrameRate::from_hz(24.0))
            .complexity(Complexity::Low)
            .num_threads(2)
            .skip_frames(true)
            .intra_frame_period(IntraFramePeriod::from_num_frames(72));
        let encoder = H264Encoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| HuddleError::Codec(e.to_string()))?;
        Ok(Self {
            encoder,
            frame_count: 0,
            keyframe_interval: 72,
        })
    }

    /// Screen-content-tuned H.264 encoder (`ScreenContentRealTime`, 2.8 Mbps, 20 fps, sharp text).
    pub fn new_screen() -> Result<Self> {
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(2_800_000))
            .max_frame_rate(FrameRate::from_hz(20.0))
            .complexity(Complexity::Low)
            .adaptive_quantization(false)
            .background_detection(false)
            .num_threads(2)
            .skip_frames(true)
            .intra_frame_period(IntraFramePeriod::from_num_frames(100));
        let encoder = H264Encoder::with_api_config(OpenH264API::from_source(), cfg)
            .map_err(|e| HuddleError::Codec(e.to_string()))?;
        Ok(Self {
            encoder,
            frame_count: 0,
            keyframe_interval: 100,
        })
    }

    /// Request an immediate IDR keyframe on the next encoded frame.
    pub fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    /// Encode one RGB888 frame (dimensions MUST be even) into Annex-B H.264 bytes.
    pub fn encode_rgb(&mut self, rgb: &[u8], width: usize, height: usize) -> Result<Vec<u8>> {
        if self.frame_count.is_multiple_of(self.keyframe_interval) {
            self.encoder.force_intra_frame();
        }
        self.frame_count = self.frame_count.wrapping_add(1);
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(rgb, (width, height)));
        let bs = self
            .encoder
            .encode(&yuv)
            .map_err(|e| HuddleError::Codec(e.to_string()))?;
        Ok(bs.to_vec())
    }

    /// Encode one planar I420 YUV420 frame directly (zero intermediate RGB allocation).
    pub fn encode_i420(
        &mut self,
        y: &[u8],
        u: &[u8],
        v: &[u8],
        width: usize,
        height: usize,
    ) -> Result<Vec<u8>> {
        if self.frame_count.is_multiple_of(self.keyframe_interval) {
            self.encoder.force_intra_frame();
        }
        self.frame_count = self.frame_count.wrapping_add(1);
        let slices = YUVSlices::new((y, u, v), (width, height), (width, width / 2, width / 2));
        let bs = self
            .encoder
            .encode(&slices)
            .map_err(|e| HuddleError::Codec(e.to_string()))?;
        Ok(bs.to_vec())
    }
}

/// Result of advancing a 16-bit wrapping RTP sequence tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RtpSeqStep {
    First,
    Contiguous,
    Gap(u64),
    LateOrDuplicate,
}

/// Shared 16-bit wrapping RTP sequence-gap tracker used by both H.264 and AV1 depacketizers.
#[derive(Default)]
pub(crate) struct RtpSeqTracker {
    last_seq: Option<u16>,
    seq_gaps: u64,
}

impl RtpSeqTracker {
    pub(crate) fn advance(&mut self, seq: u16) -> RtpSeqStep {
        match self.last_seq {
            None => {
                self.last_seq = Some(seq);
                RtpSeqStep::First
            }
            Some(prev) => {
                let diff = seq.wrapping_sub(prev) as i16;
                if diff <= 0 {
                    return RtpSeqStep::LateOrDuplicate;
                }
                self.last_seq = Some(seq);
                let missing = (diff - 1) as u64;
                if missing == 0 {
                    RtpSeqStep::Contiguous
                } else {
                    self.seq_gaps = self.seq_gaps.saturating_add(missing);
                    RtpSeqStep::Gap(missing)
                }
            }
        }
    }

    pub(crate) fn seq_gaps(&self) -> u64 {
        self.seq_gaps
    }

    #[cfg(test)]
    pub(crate) fn last_seq(&self) -> Option<u16> {
        self.last_seq
    }
}

/// Split an Annex-B H.264 byte stream (3-byte `00 00 01` or 4-byte `00 00 00 01` start codes)
/// into individual non-empty NAL unit slices.
pub(crate) fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    annex_b_nals(data).collect()
}

/// The non-empty NAL units of an Annex-B stream in order, found lazily so a per-frame keyframe
/// check allocates nothing and stops at its first match.
fn annex_b_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> + '_ {
    let mut start = next_start_code(data, 0);
    std::iter::from_fn(move || {
        loop {
            let (pos, len) = start?;
            start = next_start_code(data, pos + len);
            let end = start.map_or(data.len(), |(next, _)| next);
            let nal = &data[pos + len..end];
            if !nal.is_empty() {
                return Some(nal);
            }
        }
    })
}

/// The first Annex-B start code at or after `from`: its offset and its length (4 for
/// `00 00 00 01`, 3 for `00 00 01`).
fn next_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

/// Depacketize RTP H.264 payloads (Single NAL, STAP-A, FU-A) and decode via the active platform
/// [`crate::backend::MediaBackend`] (hardware VideoToolbox zero-copy on macOS with lazy OpenH264 fallback).
pub struct H264VideoDecoder {
    inner: Box<dyn VideoDecoderHandle>,
    depacketizer: H264Packet,
    annex_b_buf: Vec<u8>,
    seq_tracker: RtpSeqTracker,
    broken: bool,
    needs_keyframe: bool,
}

impl H264VideoDecoder {
    pub fn new() -> Result<Self> {
        let inner = platform_backend().create_h264_decoder()?;
        Ok(Self {
            inner,
            depacketizer: H264Packet::default(),
            annex_b_buf: Vec::with_capacity(64 * 1024),
            seq_tracker: RtpSeqTracker::default(),
            broken: false,
            needs_keyframe: false,
        })
    }

    pub fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    /// Total number of RTP 16-bit sequence gaps observed on this stream.
    pub fn seq_gaps(&self) -> u64 {
        self.seq_tracker.seq_gaps()
    }

    /// Returns `true` (and clears the flag) if a sequence gap was detected and the caller should
    /// request an immediate PLI keyframe from the sender.
    pub fn take_needs_keyframe(&mut self) -> bool {
        std::mem::take(&mut self.needs_keyframe)
    }

    /// Feed one RTP packet (`seq` = 16-bit RTP sequence number, `marker` = RTP marker bit
    /// indicating end of access unit).
    pub fn push_rtp_packet(
        &mut self,
        seq: u16,
        payload: &[u8],
        marker: bool,
    ) -> Option<VideoFrame> {
        /// Hard cap on a single reassembled H.264 access unit (8 MiB) so missing `marker` bits
        /// or malformed RTP streams can never grow memory unboundedly.
        const MAX_ANNEX_B_BYTES: usize = 8 * 1024 * 1024;

        let is_fua = payload.len() >= 2 && (payload[0] & 0x1F) == 28;
        let is_fua_continuation = is_fua && (payload[1] & 0x80) == 0;
        let effective_nal_type = if is_fua {
            payload.get(1).map(|b| b & 0x1F)
        } else {
            payload.first().map(|b| b & 0x1F)
        };
        let starts_clean_keyframe = !is_fua_continuation
            && effective_nal_type.is_some_and(|nal_type| matches!(nal_type, 5 | 7 | 8 | 24));

        match self.seq_tracker.advance(seq) {
            RtpSeqStep::First => {
                if is_fua_continuation {
                    self.broken = !marker;
                    return None;
                }
            }
            RtpSeqStep::Contiguous => {}
            RtpSeqStep::LateOrDuplicate => return None,
            RtpSeqStep::Gap(_) => {
                self.needs_keyframe = true;
                self.depacketizer = H264Packet::default();
                if !self.annex_b_buf.is_empty() {
                    self.annex_b_buf.clear();
                    self.broken = !starts_clean_keyframe;
                } else if is_fua_continuation {
                    self.broken = !marker;
                    return None;
                }
            }
        }

        if self.broken {
            if starts_clean_keyframe {
                // Recover immediately when a fresh SPS/PPS/IDR/STAP-A arrives after a lost marker.
                self.broken = false;
                self.annex_b_buf.clear();
                self.depacketizer = H264Packet::default();
            } else {
                if marker {
                    self.broken = false;
                    self.annex_b_buf.clear();
                    self.depacketizer = H264Packet::default();
                }
                return None;
            }
        }

        let raw = bytes::Bytes::copy_from_slice(payload);
        if let Ok(nal) = self.depacketizer.depacketize(&raw)
            && !nal.is_empty()
        {
            if self.annex_b_buf.len().saturating_add(nal.len()) > MAX_ANNEX_B_BYTES {
                self.annex_b_buf.clear();
                self.depacketizer = H264Packet::default();
                self.needs_keyframe = true;
                self.broken = !marker;
                return None;
            }
            self.annex_b_buf.extend_from_slice(&nal);
        }
        if !marker || self.annex_b_buf.is_empty() {
            return None;
        }
        let bitstream = std::mem::take(&mut self.annex_b_buf);
        let frame = self.decode_annex_b(&bitstream);
        self.annex_b_buf = bitstream;
        self.annex_b_buf.clear();
        frame
    }

    /// Decode a complete Annex-B H.264 access unit into a [`VideoFrame`].
    pub fn decode_annex_b(&mut self, bitstream: &[u8]) -> Option<VideoFrame> {
        self.inner.decode_unit(bitstream)
    }
}

/// Compute aspect-preserving target dimensions fitting `(src_w, src_h)` within `(max_w, max_h)`.
/// When `even` is `true`, clamps output width and height down to even numbers (`>= 2`) for YUV420.
pub(crate) fn compute_fit_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
    even: bool,
) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return (0, 0);
    }
    let scale = (max_w as f64 / src_w as f64)
        .min(max_h as f64 / src_h as f64)
        .min(1.0);
    if even {
        let dw = (((src_w as f64 * scale) as u32) & !1).max(2);
        let dh = (((src_h as f64 * scale) as u32) & !1).max(2);
        (dw, dh)
    } else {
        let dw = ((src_w as f64 * scale).round() as u32).max(2);
        let dh = ((src_h as f64 * scale).round() as u32).max(2);
        (dw, dh)
    }
}

/// Shared integer box/area-averaged downscaler for 3-byte RGB or 4-byte RGBA source buffers.
///
/// When `max_samples_per_axis > 0`, strides within very large source boxes so thumbnails stay fast
/// while small/medium downscales average every pixel cleanly.
pub(crate) fn box_downscale_rgb<const SRC_STRIDE: usize, F>(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    max_samples_per_axis: usize,
    mut emit: F,
) where
    F: FnMut(usize, usize, u8, u8, u8),
{
    if sw == 0
        || sh == 0
        || dw == 0
        || dh == 0
        || checked_buf_len(sw, sh, SRC_STRIDE).is_none_or(|need| src.len() < need)
    {
        return;
    }
    let mut x_bounds = Vec::with_capacity(dw);
    for x in 0..dw {
        let sx0 = (x * sw) / dw;
        let sx1 = (((x + 1) * sw) / dw).max(sx0 + 1).min(sw);
        x_bounds.push((sx0, sx1));
    }

    for y in 0..dh {
        let sy0 = (y * sh) / dh;
        let sy1 = (((y + 1) * sh) / dh).max(sy0 + 1).min(sh);
        let step_y = (sy1 - sy0)
            .checked_div(max_samples_per_axis)
            .unwrap_or(1)
            .max(1);
        for (x, &(sx0, sx1)) in x_bounds.iter().enumerate() {
            let step_x = (sx1 - sx0)
                .checked_div(max_samples_per_axis)
                .unwrap_or(1)
                .max(1);
            let (mut r_sum, mut g_sum, mut b_sum, mut cnt) = (0u32, 0u32, 0u32, 0u32);
            let mut sy = sy0;
            while sy < sy1 {
                let row_off = sy * sw;
                let mut sx = sx0;
                while sx < sx1 {
                    let off = (row_off + sx) * SRC_STRIDE;
                    r_sum += src[off] as u32;
                    g_sum += src[off + 1] as u32;
                    b_sum += src[off + 2] as u32;
                    cnt += 1;
                    sx += step_x;
                }
                sy += step_y;
            }
            let c = cnt.max(1);
            emit(
                x,
                y,
                (r_sum / c) as u8,
                (g_sum / c) as u8,
                (b_sum / c) as u8,
            );
        }
    }
}

/// Area-averaged box downscale of an RGB888 buffer into even `(dst_w, dst_h)` dimensions
/// fitting within `(max_w, max_h)` — preserves crisp text and avoids nearest-neighbor aliasing.
pub fn resize_rgb_even(
    rgb: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> (Vec<u8>, u32, u32) {
    let (dst_w, dst_h) = compute_fit_dimensions(src_w, src_h, max_w, max_h, true);
    let expected = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|px| px.checked_mul(3));
    if dst_w == 0 || dst_h == 0 || expected.is_none_or(|need| rgb.len() < need) {
        return (Vec::new(), 0, 0);
    }
    if dst_w == src_w && dst_h == src_h {
        let need = expected.unwrap_or(rgb.len());
        return (rgb[..need].to_vec(), src_w, src_h);
    }
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut out = vec![0u8; dw * dh * 3];
    box_downscale_rgb::<3, _>(
        rgb,
        src_w as usize,
        src_h as usize,
        dw,
        dh,
        0,
        |x, y, r, g, b| {
            let d_off = (y * dw + x) * 3;
            out[d_off] = r;
            out[d_off + 1] = g;
            out[d_off + 2] = b;
        },
    );
    (out, dst_w, dst_h)
}

pub(crate) fn checked_buf_len(w: usize, h: usize, bpp: usize) -> Option<usize> {
    w.checked_mul(h)?.checked_mul(bpp)
}

/// Single-pass area-averaged downscale from RGBA8888 directly into even-dimension RGB888 + BGRA8888
/// (used by screen clip recording to avoid intermediate full-resolution conversions).
pub(crate) fn downscale_rgba_to_rgb_and_bgra_even(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> (Vec<u8>, Vec<u8>, u32, u32) {
    let (dst_w, dst_h) = compute_fit_dimensions(src_w, src_h, max_w, max_h, true);
    if dst_w == 0
        || dst_h == 0
        || checked_buf_len(src_w as usize, src_h as usize, 4).is_none_or(|need| rgba.len() < need)
    {
        return (Vec::new(), Vec::new(), 0, 0);
    }
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut rgb = vec![0u8; dw * dh * 3];
    let mut bgra = vec![0u8; dw * dh * 4];
    box_downscale_rgb::<4, _>(
        rgba,
        src_w as usize,
        src_h as usize,
        dw,
        dh,
        0,
        |x, y, r, g, b| {
            let px = y * dw + x;
            let roff = px * 3;
            rgb[roff] = r;
            rgb[roff + 1] = g;
            rgb[roff + 2] = b;
            let boff = px * 4;
            bgra[boff] = b;
            bgra[boff + 1] = g;
            bgra[boff + 2] = r;
            bgra[boff + 3] = 255;
        },
    );
    (rgb, bgra, dst_w, dst_h)
}

/// Reusable scratch buffers for single-pass area-averaged RGBA -> BGRA + I420 downscaling
/// (zero per-frame heap churn for software screen sharing).
#[derive(Default)]
pub struct ScreenScaleScratch {
    pub bgra: Vec<u8>,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

/// Single-pass integer area-averaged downscale directly from RGBA8888 into BGRA8888 (for preview)
/// and planar I420 YUV (for OpenH264), returning `(dst_w, dst_h)`.
pub fn downscale_rgba_area_to_bgra_and_i420(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
    scratch: &mut ScreenScaleScratch,
) -> (u32, u32) {
    if src_w == 0
        || src_h == 0
        || checked_buf_len(src_w as usize, src_h as usize, 4).is_none_or(|need| rgba.len() < need)
    {
        return (0, 0);
    }
    let (dst_w, dst_h) = compute_fit_dimensions(src_w, src_h, max_w, max_h, true);
    if dst_w == 0 || dst_h == 0 {
        return (0, 0);
    }
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    scratch.bgra.resize(dw * dh * 4, 0);
    scratch.y.resize(dw * dh, 0);
    let cw = dw / 2;
    let ch = dh / 2;
    scratch.u.resize(cw * ch, 128);
    scratch.v.resize(cw * ch, 128);

    box_downscale_rgb::<4, _>(
        rgba,
        src_w as usize,
        src_h as usize,
        dw,
        dh,
        0,
        |x, y, r, g, b| {
            let px_idx = y * dw + x;
            let boff = px_idx * 4;
            scratch.bgra[boff] = b;
            scratch.bgra[boff + 1] = g;
            scratch.bgra[boff + 2] = r;
            scratch.bgra[boff + 3] = 255;

            // BT.601 studio-swing integer Y.
            let y_val = ((66 * r as i32 + 129 * g as i32 + 25 * b as i32 + 128) >> 8) + 16;
            scratch.y[px_idx] = y_val.clamp(0, 255) as u8;
        },
    );

    // 2x2 chroma planes from the already anti-aliased BGRA buffer.
    for cy in 0..ch {
        let y0 = cy * 2;
        let y1 = y0 + 1;
        let c_row = cy * cw;
        for cx in 0..cw {
            let x0 = cx * 2;
            let p00 = (y0 * dw + x0) * 4;
            let p01 = p00 + 4;
            let p10 = (y1 * dw + x0) * 4;
            let p11 = p10 + 4;
            let b = (scratch.bgra[p00] as i32
                + scratch.bgra[p01] as i32
                + scratch.bgra[p10] as i32
                + scratch.bgra[p11] as i32
                + 2)
                >> 2;
            let g = (scratch.bgra[p00 + 1] as i32
                + scratch.bgra[p01 + 1] as i32
                + scratch.bgra[p10 + 1] as i32
                + scratch.bgra[p11 + 1] as i32
                + 2)
                >> 2;
            let r = (scratch.bgra[p00 + 2] as i32
                + scratch.bgra[p01 + 2] as i32
                + scratch.bgra[p10 + 2] as i32
                + scratch.bgra[p11 + 2] as i32
                + 2)
                >> 2;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            scratch.u[c_row + cx] = u.clamp(0, 255) as u8;
            scratch.v[c_row + cx] = v.clamp(0, 255) as u8;
        }
    }

    (dst_w, dst_h)
}

/// Convert RGB888 into BGRA8888 for GPUI `RenderImage`.
pub fn rgb_to_bgra(rgb: &[u8]) -> Vec<u8> {
    let mut bgra = Vec::with_capacity((rgb.len() / 3) * 4);
    for px in rgb.as_chunks::<3>().0 {
        bgra.push(px[2]);
        bgra.push(px[1]);
        bgra.push(px[0]);
        bgra.push(255);
    }
    bgra
}

/// Convert BGRA8888 into RGB888 (e.g. for OpenH264 software encoding from `MacVideoSurface` readback).
pub fn bgra_to_rgb(bgra: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((bgra.len() / 4) * 3);
    for px in bgra.as_chunks::<4>().0 {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }
    rgb
}

/// Fast software portrait background blur (`F-COLLAB-038`): computes a downsampled box-blurred copy
/// and blends it radially outside a centered head-and-shoulders ellipse.
pub fn apply_portrait_blur(rgb: &mut [u8], w: usize, h: usize) {
    if w < 16 || h < 16 || checked_buf_len(w, h, 3).is_none_or(|need| rgb.len() < need) {
        return;
    }
    let bw = (w / 8).max(4);
    let bh = (h / 8).max(4);
    let mut small = vec![0u8; bw * bh * 3];
    box_downscale_rgb::<3, _>(rgb, w, h, bw, bh, 0, |x, y, r, g, b| {
        let d = (y * bw + x) * 3;
        small[d] = r;
        small[d + 1] = g;
        small[d + 2] = b;
    });
    // Two quick 3x3 box-blur passes on the downsampled image.
    let mut tmp = small.clone();
    for _ in 0..2 {
        for y in 0..bh {
            for x in 0..bw {
                let mut acc = [0u32; 3];
                let mut count = 0u32;
                for dy in -1i32..=1 {
                    let ny = (y as i32 + dy).clamp(0, bh as i32 - 1) as usize;
                    for dx in -1i32..=1 {
                        let nx = (x as i32 + dx).clamp(0, bw as i32 - 1) as usize;
                        let off = (ny * bw + nx) * 3;
                        acc[0] += small[off] as u32;
                        acc[1] += small[off + 1] as u32;
                        acc[2] += small[off + 2] as u32;
                        count += 1;
                    }
                }
                let dst = (y * bw + x) * 3;
                tmp[dst] = (acc[0] / count) as u8;
                tmp[dst + 1] = (acc[1] / count) as u8;
                tmp[dst + 2] = (acc[2] / count) as u8;
            }
        }
        small.copy_from_slice(&tmp);
    }

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.52;
    let rx = w as f32 * 0.30;
    let ry = h as f32 * 0.44;

    for y in 0..h {
        let dy = (y as f32 - cy) / ry;
        let by = ((y * bh) / h).min(bh - 1);
        for x in 0..w {
            let dx = (x as f32 - cx) / rx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 0.85 {
                continue;
            }
            let alpha = ((dist - 0.85) / 0.45).clamp(0.0, 1.0);
            let inv = 1.0 - alpha;
            let bx = ((x * bw) / w).min(bw - 1);
            let boff = (by * bw + bx) * 3;
            let off = (y * w + x) * 3;
            rgb[off] = (rgb[off] as f32 * inv + small[boff] as f32 * alpha) as u8;
            rgb[off + 1] = (rgb[off + 1] as f32 * inv + small[boff + 1] as f32 * alpha) as u8;
            rgb[off + 2] = (rgb[off + 2] as f32 * inv + small[boff + 2] as f32 * alpha) as u8;
        }
    }
}

/// Start webcam capture & H.264 encoding on the active platform [`crate::backend::MediaBackend`]:
///
/// - macOS: hardware `AVCaptureSession` (`420f`) + `VideoToolbox` H.264 High + Vision/Metal blur
/// - Linux/Windows/fallback: `nokhwa` + `OpenH264`
///
/// `compact` caps it at 640x480 / 500 kbps while a screen share runs. The handle stops the
/// capture when dropped.
pub(crate) fn start_camera_capture(
    device_index: Option<usize>,
    blur_background: bool,
    compact: bool,
    outbound_h264_tx: mpsc::UnboundedSender<Vec<u8>>,
    on_preview: VideoFrameSink,
    perf: Arc<crate::metrics::HuddlePerfCounters>,
) -> Result<Box<dyn CameraHandle>> {
    let (max_w, max_h, bitrate_bps) = if compact {
        (640, 480, 500_000)
    } else {
        (CAMERA_MAX_W, CAMERA_MAX_H, CAMERA_BITRATE_BPS)
    };
    platform_backend().start_camera(
        CameraConfig {
            device_index,
            max_w,
            max_h,
            max_fps: CAMERA_MAX_FPS,
            bitrate_bps,
            blur_background,
        },
        outbound_h264_tx,
        on_preview,
        perf,
    )
}

const PREVIEW_MAX_W: u32 = 320;
const PREVIEW_MAX_H: u32 = 180;

/// Downscale and optionally portrait-blur an RGB888 buffer into a compact BGRA [`VideoFrame`].
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn prepare_preview_frame_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    max_w: u32,
    max_h: u32,
    blur: bool,
) -> Option<VideoFrame> {
    if width == 0
        || height == 0
        || checked_buf_len(width as usize, height as usize, 3).is_none_or(|need| rgb.len() < need)
    {
        return None;
    }
    let (mut resized, w, h) = resize_rgb_even(rgb, width, height, max_w, max_h);
    if w < 2 || h < 2 {
        return None;
    }
    if blur {
        apply_portrait_blur(&mut resized, w as usize, h as usize);
    }
    Some(VideoFrame::from_bgra(w, h, rgb_to_bgra(&resized)))
}

/// Convert a captured [`VideoFrame`] (zero-copy `MacVideoSurface` or portable BGRA) into a
/// compact BGRA preview frame fit within `(max_w, max_h)`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn fit_preview_frame(frame: &VideoFrame, max_w: u32, max_h: u32) -> Option<VideoFrame> {
    let (w, h, bgra) = frame.to_bgra_fit(max_w, max_h)?;
    if w < 2
        || h < 2
        || checked_buf_len(w as usize, h as usize, 4).is_none_or(|need| bgra.len() < need)
    {
        return None;
    }
    if max_w > 0 && max_h > 0 && (w > max_w || h > max_h) {
        let rgb = bgra_to_rgb(&bgra);
        let (resized, rw, rh) = resize_rgb_even(&rgb, w, h, max_w, max_h);
        if rw < 2 || rh < 2 {
            return None;
        }
        return Some(VideoFrame::from_bgra(rw, rh, rgb_to_bgra(&resized)));
    }
    Some(VideoFrame::from_bgra(w, h, bgra))
}

/// Lightweight local camera preview probe for Preferences -> Audio & video (`F-COLLAB-046`),
/// routed through the active platform [`crate::backend::MediaBackend`].
pub struct CameraPreviewProbe {
    capture: Box<dyn CameraPreviewHandle>,
    latest: Arc<Mutex<Option<VideoFrame>>>,
}

impl CameraPreviewProbe {
    pub fn start(device_index: Option<usize>, blur_background: bool) -> Result<Self> {
        let latest: Arc<Mutex<Option<VideoFrame>>> = Arc::new(Mutex::new(None));
        let latest_cb = Arc::clone(&latest);
        let capture = platform_backend().start_camera_preview(
            CameraPreviewConfig {
                device_index,
                max_w: 640,
                max_h: 480,
                max_fps: 15,
                blur_background,
            },
            Arc::new(move |frame| {
                if let Ok(mut guard) = latest_cb.lock() {
                    *guard = Some(frame);
                }
            }),
        )?;
        Ok(Self { capture, latest })
    }

    pub fn set_blur(&self, enabled: bool) {
        self.capture.set_blur(enabled);
    }

    pub fn latest_frame(&self) -> Option<VideoFrame> {
        let frame = self.latest.lock().ok().and_then(|g| g.clone())?;
        fit_preview_frame(&frame, PREVIEW_MAX_W, PREVIEW_MAX_H)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_encode_decode_round_trip_produces_bgra_frame() {
        let mut enc = H264VideoEncoder::new().unwrap();
        let mut dec = H264VideoDecoder::new().unwrap();
        let (w, h) = (160usize, 120usize);
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 3;
                rgb[off] = ((x * 255) / w) as u8;
                rgb[off + 1] = ((y * 255) / h) as u8;
                rgb[off + 2] = 140;
            }
        }
        let bitstream = enc.encode_rgb(&rgb, w, h).unwrap();
        assert!(!bitstream.is_empty());
        let decoded = dec
            .decode_annex_b(&bitstream)
            .expect("keyframe should decode immediately");
        assert_eq!(decoded.width, w as u32);
        assert_eq!(decoded.height, h as u32);
        let (bw, bh, bgra) = decoded.into_bgra().expect("frame should convert to BGRA");
        assert_eq!((bw, bh), (w as u32, h as u32));
        assert_eq!(bgra.len(), w * h * 4);
    }

    #[test]
    fn portrait_blur_preserves_center_and_smooths_outer_edges() {
        let (w, h) = (64usize, 64usize);
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 3;
                let checker = if (x + y) % 2 == 0 { 240 } else { 20 };
                rgb[off] = checker;
                rgb[off + 1] = checker;
                rgb[off + 2] = checker;
            }
        }
        let center_before = rgb[(32 * w + 32) * 3];
        apply_portrait_blur(&mut rgb, w, h);
        // Center pixel inside subject oval stays crisp.
        assert_eq!(rgb[(32 * w + 32) * 3], center_before);
        // Corner pixel outside subject oval is blurred toward mid-gray.
        let corner = rgb[0];
        assert!(corner > 40 && corner < 220, "corner was {corner}");
    }

    fn downscaled(
        src: &[u8],
        (sw, sh): (usize, usize),
        (dw, dh): (usize, usize),
        max_samples: usize,
    ) -> Vec<(usize, usize, u8, u8, u8)> {
        let mut out = Vec::new();
        box_downscale_rgb::<3, _>(src, sw, sh, dw, dh, max_samples, |x, y, r, g, b| {
            out.push((x, y, r, g, b));
        });
        out
    }

    #[test]
    fn box_downscale_averages_the_source_area_of_each_destination_pixel() {
        let pixels =
            |reds: &[u8]| -> Vec<u8> { reds.iter().flat_map(|&r| [r, r / 2, 7]).collect() };
        let ramp8 = pixels(&[0, 10, 20, 30, 40, 50, 60, 70]);
        assert_eq!(
            downscaled(&ramp8, (4, 2), (2, 1), 0),
            vec![(0, 0, 25, 12, 7), (1, 0, 45, 22, 7)]
        );
        assert_eq!(
            downscaled(&pixels(&[0, 10, 20, 30, 40]), (5, 1), (2, 1), 0),
            vec![(0, 0, 5, 2, 7), (1, 0, 30, 15, 7)]
        );
        assert_eq!(
            downscaled(&pixels(&[0, 10]), (2, 1), (3, 1), 0),
            vec![(0, 0, 0, 0, 7), (1, 0, 0, 0, 7), (2, 0, 10, 5, 7)]
        );
        assert_eq!(
            downscaled(&pixels(&[0, 30, 60]), (1, 3), (1, 2), 0),
            vec![(0, 0, 0, 0, 7), (0, 1, 45, 22, 7)]
        );
        // A sample cap reads every n-th source pixel along each axis.
        assert_eq!(
            downscaled(&ramp8, (8, 1), (1, 1), 2),
            vec![(0, 0, 20, 10, 7)]
        );
        assert_eq!(
            downscaled(&ramp8, (8, 1), (1, 1), 3),
            vec![(0, 0, 30, 15, 7)]
        );
        assert_eq!(
            downscaled(&ramp8, (1, 8), (1, 1), 2),
            vec![(0, 0, 20, 10, 7)]
        );
        assert_eq!(downscaled(&ramp8[..5], (2, 1), (1, 1), 0), vec![]);
        assert_eq!(downscaled(&ramp8, (8, 1), (0, 1), 0), vec![]);
        assert_eq!(downscaled(&ramp8, (0, 1), (1, 1), 0), vec![]);
        assert_eq!(downscaled(&ramp8, (1, 0), (1, 1), 0), vec![]);
        assert_eq!(downscaled(&ramp8[..9], (2, 2), (1, 1), 0), vec![]);
        assert_eq!(
            downscaled(&pixels(&[0, 10]), (1, 2), (1, 3), 0),
            vec![(0, 0, 0, 0, 7), (0, 1, 0, 0, 7), (0, 2, 10, 5, 7)]
        );
        assert_eq!(
            downscaled(&ramp8, (8, 1), (2, 1), 2),
            vec![(0, 0, 10, 5, 7), (1, 0, 50, 25, 7)]
        );
        assert_eq!(
            downscaled(&ramp8, (1, 8), (1, 2), 2),
            vec![(0, 0, 10, 5, 7), (0, 1, 50, 25, 7)]
        );

        let mut rgba = Vec::new();
        box_downscale_rgb::<4, _>(
            &[1, 2, 3, 255, 3, 4, 5, 255],
            2,
            1,
            1,
            1,
            0,
            |x, y, r, g, b| {
                rgba.push((x, y, r, g, b));
            },
        );
        assert_eq!(rgba, vec![(0, 0, 2, 3, 4)]);
    }

    #[test]
    fn box_downscale_rgb_rejects_overflowing_dimensions_without_panic() {
        let mut emitted = 0usize;
        box_downscale_rgb::<4, _>(&[], usize::MAX, 2, 1, 1, 0, |_, _, _, _, _| {
            emitted += 1;
        });
        box_downscale_rgb::<3, _>(&[], usize::MAX / 2, 2, 1, 1, 0, |_, _, _, _, _| {
            emitted += 1;
        });
        assert_eq!(emitted, 0);
    }

    fn varied_rgb(w: usize, h: usize) -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [
                    ((x * 37 + y * 11) % 256) as u8,
                    ((x * 5 + y * 23) % 256) as u8,
                    (((x ^ y) * 9) % 256) as u8,
                ]
            })
            .collect()
    }

    #[test]
    fn portrait_blur_keeps_the_subject_oval_and_blends_the_rest() {
        for (w, h, blurred) in [(15, 32, false), (32, 15, false), (16, 16, true)] {
            let mut rgb = varied_rgb(w, h);
            apply_portrait_blur(&mut rgb, w, h);
            assert_eq!(rgb != varied_rgb(w, h), blurred, "{w}x{h}");
        }

        let (w, h) = (48usize, 40usize);
        let original = varied_rgb(w, h);
        let mut rgb = original.clone();
        apply_portrait_blur(&mut rgb, w, h);
        for y in h * 2 / 5..h * 3 / 5 {
            for x in w * 2 / 5..w * 3 / 5 {
                let off = (y * w + x) * 3;
                assert_eq!(rgb[off..off + 3], original[off..off + 3], "({x}, {y})");
            }
        }
        // Golden digest of the whole blended frame; update it only for an intended change.
        let digest = rgb.iter().fold(0xcbf2_9ce4_8422_2325_u64, |acc, &byte| {
            (acc ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
        assert_eq!(digest, 2_282_919_662_534_367_590, "blurred frame digest");
    }

    #[test]
    fn annex_b_scanners_find_start_codes_and_keyframe_nals() {
        assert!(annex_b_contains_idr(&[0, 0, 1, 0x65]));
        assert!(annex_b_contains_idr(&[0, 0, 0, 1, 0x67]));
        assert!(annex_b_contains_idr(&[0, 0, 0, 1, 0x27]));
        assert!(annex_b_contains_idr(&[0xff, 0, 0, 1, 0x45]));
        assert!(annex_b_contains_idr(&[0, 0, 1, 0x41, 0xaa, 0, 0, 1, 0x65]));
        // Back-to-back start codes (an empty NAL unit) still reach the IDR behind them.
        assert!(annex_b_contains_idr(&[0, 0, 1, 0, 0, 1, 0x65]));
        assert!(annex_b_contains_idr(&[0x99, 0x99, 0, 0, 0, 0, 1, 0x65]));
        assert!(!annex_b_contains_idr(&[0, 0, 1, 0x41, 0xaa]));
        assert!(!annex_b_contains_idr(&[0, 0, 1, 0x68, 0, 0, 1, 0x06]));
        assert!(!annex_b_contains_idr(&[0xaa, 0, 0, 1]));
        assert!(!annex_b_contains_idr(&[0, 0, 0, 1]));
        assert!(!annex_b_contains_idr(&[0, 0, 1]));
        assert!(!annex_b_contains_idr(&[]));
        assert!(!annex_b_contains_idr(&[0, 5, 1, 0x65]));
        for near_miss in [
            [0x11, 0x22, 0x33, 0x44, 0x65],
            [0, 0x22, 0x33, 0x44, 0x65],
            [0, 9, 0, 1, 0x65],
            [0, 0, 2, 1, 0x65],
            [0, 0, 2, 3, 0x65],
            [0, 0, 0, 0, 0x65],
            [5, 6, 7, 1, 0x65],
        ] {
            assert!(!annex_b_contains_idr(&near_miss), "{near_miss:02x?}");
        }

        let stream: &[u8] = &[0, 0, 1, 0xa1, 0, 0, 0, 1, 0xb1, 0xb2, 0, 0, 1];
        assert_eq!(
            split_annex_b_nals(stream),
            vec![&[0xa1][..], &[0xb1, 0xb2][..]]
        );
        assert_eq!(
            split_annex_b_nals(&[0x09, 0, 0, 1, 0xa1]),
            vec![&[0xa1][..]]
        );
        assert!(split_annex_b_nals(&[0, 0, 1]).is_empty());
        assert!(split_annex_b_nals(&[0, 0, 0]).is_empty());
        assert!(split_annex_b_nals(&[0, 7, 1, 0xa1]).is_empty());
    }

    fn encode_test_keyframe(w: usize, h: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut enc = H264VideoEncoder::new_camera().unwrap();
        let mut rgb = vec![0u8; w * h * 3];
        for px in rgb.as_chunks_mut::<3>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
        enc.encode_rgb(&rgb, w, h).unwrap()
    }

    #[test]
    fn h264_decoder_push_rtp_single_nal_stap_a_fua_reset_and_malformed() {
        let (w, h) = (96usize, 64usize);
        let annex_b = encode_test_keyframe(w, h, 40, 180, 220);
        let nals = split_annex_b_nals(&annex_b);
        assert!(nals.len() >= 3, "expected SPS, PPS, IDR NALs");

        // 1. Single NAL RTP payloads (one NAL per packet, marker=true on final NAL).
        let mut dec = H264VideoDecoder::new().unwrap();
        let mut decoded = None;
        for (seq, nal) in (0u16..).zip(&nals) {
            let marker = usize::from(seq) + 1 == nals.len();
            let out = dec.push_rtp_packet(seq, nal, marker);
            if !marker {
                assert!(out.is_none());
            } else {
                decoded = out;
            }
        }
        let frame = decoded.expect("Single NAL sequence must decode");
        assert_eq!((frame.width, frame.height), (w as u32, h as u32));
        // Buffer resets after decode: malformed or empty marker must return None.
        assert!(dec.push_rtp_packet(nals.len() as u16, &[], true).is_none());

        // 2. STAP-A (NAL type 24) aggregating all NALs into a single RTP packet.
        let mut stap_a = vec![24u8];
        for nal in &nals {
            stap_a.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            stap_a.extend_from_slice(nal);
        }
        let mut dec_stap = H264VideoDecoder::new().unwrap();
        let frame_stap = dec_stap
            .push_rtp_packet(0, &stap_a, true)
            .expect("STAP-A packet must decode");
        assert_eq!((frame_stap.width, frame_stap.height), (w as u32, h as u32));

        // 3. Multi-packet FU-A fragmentation (NAL type 28) on the final IDR NAL.
        let mut dec_fua = H264VideoDecoder::new().unwrap();
        let mut seq = 0u16;
        for nal in &nals[..nals.len() - 1] {
            assert!(dec_fua.push_rtp_packet(seq, nal, false).is_none());
            seq += 1;
        }
        let idr = nals[nals.len() - 1];
        assert!(idr.len() > 6, "IDR should be large enough to fragment");
        let nri = idr[0] & 0x60;
        let nal_type = idr[0] & 0x1F;
        let body = &idr[1..];
        let c1 = body.len() / 3;
        let c2 = (body.len() * 2) / 3;
        let chunks = [&body[..c1], &body[c1..c2], &body[c2..]];
        let mut fua_decoded = None;
        for (i, chunk) in chunks.iter().enumerate() {
            let mut pkt = Vec::with_capacity(2 + chunk.len());
            pkt.push(nri | 28); // FU indicator
            let mut fu_hdr = nal_type;
            if i == 0 {
                fu_hdr |= 0x80; // Start bit
            }
            if i + 1 == chunks.len() {
                fu_hdr |= 0x40; // End bit
            }
            pkt.push(fu_hdr);
            pkt.extend_from_slice(chunk);
            let marker = i + 1 == chunks.len();
            let res = dec_fua.push_rtp_packet(seq, &pkt, marker);
            seq += 1;
            if !marker {
                assert!(res.is_none());
            } else {
                fua_decoded = res;
            }
        }
        let frame_fua = fua_decoded.expect("FU-A fragmented IDR must decode on marker");
        assert_eq!((frame_fua.width, frame_fua.height), (w as u32, h as u32));

        // 4. Malformed payloads (truncated STAP-A, truncated FU-A) never panic.
        assert!(
            dec_fua
                .push_rtp_packet(seq, &[24, 0x00, 0x20, 0x01], true)
                .is_none()
        );
        assert!(dec_fua.push_rtp_packet(seq + 1, &[28], true).is_none());
        assert!(dec_fua.push_rtp_packet(seq + 2, &[0xFF], false).is_none());
    }

    #[test]
    fn downscale_rgba_area_bt601_bgra_odd_dims_scratch_reuse_and_screen_round_trip() {
        let mut scratch = ScreenScaleScratch::default();

        // Short-buffer & zero-dim guards.
        assert_eq!(
            downscale_rgba_area_to_bgra_and_i420(&[], 0, 10, 64, 64, &mut scratch),
            (0, 0)
        );
        assert_eq!(
            downscale_rgba_area_to_bgra_and_i420(&[0u8; 12], 2, 2, 64, 64, &mut scratch),
            (0, 0)
        );

        // Pure white (255,255,255,255) -> BT.601 Y=235, U=128, V=128, BGRA=[255,255,255,255].
        let white = vec![255u8; 8 * 8 * 4];
        let (dw, dh) = downscale_rgba_area_to_bgra_and_i420(&white, 8, 8, 8, 8, &mut scratch);
        assert_eq!((dw, dh), (8, 8));
        assert!(scratch.y.iter().all(|&y| y == 235));
        assert!(scratch.u.iter().all(|&u| u == 128));
        assert!(scratch.v.iter().all(|&v| v == 128));
        assert!(
            scratch
                .bgra
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| *px == [255, 255, 255, 255])
        );

        // Pure red (255,0,0,123) -> BGRA=[0,0,255,255], Y=81, U=90, V=240 (within +-1).
        let mut red = Vec::with_capacity(13 * 9 * 4);
        for _ in 0..(13 * 9) {
            red.extend_from_slice(&[255, 0, 0, 123]);
        }
        // Odd source dims (13x9) downscaled to even target dims inside (10x8).
        let (dw2, dh2) = downscale_rgba_area_to_bgra_and_i420(&red, 13, 9, 10, 8, &mut scratch);
        assert!((2..=10).contains(&dw2) && dw2 % 2 == 0);
        assert!((2..=8).contains(&dh2) && dh2 % 2 == 0);
        assert_eq!(scratch.bgra.len(), (dw2 * dh2 * 4) as usize);
        assert_eq!(scratch.y.len(), (dw2 * dh2) as usize);
        assert_eq!(scratch.u.len(), ((dw2 / 2) * (dh2 / 2)) as usize);
        assert_eq!(scratch.v.len(), ((dw2 / 2) * (dh2 / 2)) as usize);
        assert_eq!(&scratch.bgra[0..4], &[0, 0, 255, 255]);
        assert!((scratch.y[0] as i32 - 81).abs() <= 1);
        assert!((scratch.u[0] as i32 - 90).abs() <= 1);
        assert!((scratch.v[0] as i32 - 240).abs() <= 1);

        // Reuse scratch for larger 128x96 -> 64x48 gradient and round-trip via H264 screen encoder.
        let mut grad = vec![0u8; 128 * 96 * 4];
        for y in 0..96usize {
            for x in 0..128usize {
                let off = (y * 128 + x) * 4;
                grad[off] = (x * 2) as u8;
                grad[off + 1] = (y * 2) as u8;
                grad[off + 2] = 160;
                grad[off + 3] = 255;
            }
        }
        let (sw, sh) = downscale_rgba_area_to_bgra_and_i420(&grad, 128, 96, 64, 48, &mut scratch);
        assert_eq!((sw, sh), (64, 48));
        let mut enc = H264VideoEncoder::new_screen().unwrap();
        let h264 = enc
            .encode_i420(&scratch.y, &scratch.u, &scratch.v, sw as usize, sh as usize)
            .expect("screen encode_i420");
        assert!(!h264.is_empty());
        let mut dec = H264VideoDecoder::new().unwrap();
        let decoded = dec.decode_annex_b(&h264).expect("decode screen frame");
        assert_eq!((decoded.width, decoded.height), (64, 48));
    }

    #[test]
    fn pixel_helpers_video_frame_into_bgra_and_blur_guards() {
        // resize_rgb_even: zero dims, passthrough, and odd downscale.
        assert_eq!(resize_rgb_even(&[], 0, 10, 64, 64), (Vec::new(), 0, 0));
        let passthrough = vec![10u8, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120];
        let (same, w, h) = resize_rgb_even(&passthrough, 2, 2, 10, 10);
        assert_eq!((w, h), (2, 2));
        assert_eq!(same, passthrough);
        let solid = vec![100u8; 15 * 11 * 3];
        let (resized, rw, rh) = resize_rgb_even(&solid, 15, 11, 8, 8);
        assert!((2..=8).contains(&rw) && rw % 2 == 0);
        assert!((2..=8).contains(&rh) && rh % 2 == 0);
        assert_eq!(resized.len(), (rw * rh * 3) as usize);
        assert!(resized.iter().all(|&b| b == 100));

        // rgb_to_bgra.
        assert_eq!(
            rgb_to_bgra(&[10, 20, 30, 40, 50, 60, 99]),
            vec![30, 20, 10, 255, 60, 50, 40, 255]
        );

        // VideoFrame::into_bgra: unique Arc moves without cloning; shared Arc clones cleanly.
        let unique_bytes = vec![1u8, 2, 3, 255];
        let orig_ptr = unique_bytes.as_ptr();
        let vf_unique = VideoFrame::from_bgra(1, 1, unique_bytes);
        let (uw, uh, moved) = vf_unique.into_bgra().unwrap();
        assert_eq!((uw, uh), (1, 1));
        assert_eq!(
            moved.as_ptr(),
            orig_ptr,
            "unique Arc should unwrap without reallocation"
        );

        let vf_shared_a = VideoFrame::from_bgra(1, 1, vec![9, 8, 7, 255]);
        let vf_shared_b = vf_shared_a.clone();
        assert_eq!(vf_shared_a, vf_shared_b);
        let (_, _, cloned) = vf_shared_a.into_bgra().unwrap();
        assert_eq!(cloned, vec![9, 8, 7, 255]);
        assert_eq!(vf_shared_b.to_bgra_fit(0, 0).unwrap().2, vec![9, 8, 7, 255]);

        // apply_portrait_blur guards: small dims and short buffers are untouched.
        let mut small = vec![42u8; 8 * 8 * 3];
        apply_portrait_blur(&mut small, 8, 8);
        assert!(small.iter().all(|&b| b == 42));
        let mut short = vec![77u8; 16 * 16 * 3 - 1];
        apply_portrait_blur(&mut short, 16, 16);
        assert!(short.iter().all(|&b| b == 77));
    }

    #[test]
    fn camera_enumeration_normalization_and_selection_seams() {
        assert_eq!(
            normalize_camera_name(0, Some("  FaceTime HD Camera \n")),
            "FaceTime HD Camera"
        );
        assert_eq!(normalize_camera_name(0, Some("   ")), "Camera 1");
        assert_eq!(normalize_camera_name(2, None), "Camera 3");

        let normalized = normalize_camera_devices([
            (0, Some("  Built-in Camera  ".to_owned())),
            (0, Some("Duplicate index ignored".to_owned())),
            (1, Some("   ".to_owned())),
            (3, None),
        ]);
        assert_eq!(
            normalized,
            vec![
                CameraDeviceInfo {
                    index: 0,
                    name: "Built-in Camera".to_owned(),
                },
                CameraDeviceInfo {
                    index: 1,
                    name: "Camera 2".to_owned(),
                },
                CameraDeviceInfo {
                    index: 3,
                    name: "Camera 4".to_owned(),
                },
            ]
        );

        assert_eq!(select_camera_index(None, &[]), None);
        assert_eq!(select_camera_index(Some(0), &[]), None);
        assert_eq!(select_camera_index(None, &normalized), Some(0));
        assert_eq!(select_camera_index(Some(3), &normalized), Some(3));
        // Unplugged / out-of-range camera falls back to the first enumerated device.
        assert_eq!(select_camera_index(Some(99), &normalized), Some(0));
    }

    #[test]
    fn bgra_to_rgb_and_preview_frame_helpers_convert_downscale_and_guard_inputs() {
        // BGRA -> RGB round-trips with rgb_to_bgra and ignores trailing partial bytes.
        let rgb = vec![10, 20, 30, 40, 50, 60];
        let mut bgra = rgb_to_bgra(&rgb);
        bgra.push(0x99); // trailing partial pixel ignored safely
        assert_eq!(bgra_to_rgb(&bgra), rgb);

        // fit_preview_frame rejects tiny/truncated buffers and downscales oversized BGRA frames.
        assert!(fit_preview_frame(&VideoFrame::from_bgra(1, 1, vec![0; 4]), 320, 180).is_none());
        assert!(fit_preview_frame(&VideoFrame::from_bgra(8, 8, vec![0; 10]), 320, 180).is_none());

        let big_bgra = vec![200u8; 640 * 360 * 4];
        let fitted = fit_preview_frame(&VideoFrame::from_bgra(640, 360, big_bgra), 320, 180)
            .expect("oversized BGRA frame should fit within preview bounds");
        assert_eq!((fitted.width, fitted.height), (320, 180));
        assert_eq!(fitted.into_bgra().unwrap().2.len(), 320 * 180 * 4);

        // prepare_preview_frame_rgb guards short/zero buffers and supports optional blur.
        assert!(prepare_preview_frame_rgb(&[], 0, 10, 320, 180, false).is_none());
        assert!(prepare_preview_frame_rgb(&[0; 12], 8, 8, 320, 180, false).is_none());
        let src_rgb = vec![128u8; 64 * 48 * 3];
        let preview = prepare_preview_frame_rgb(&src_rgb, 64, 48, 32, 24, true)
            .expect("valid RGB should prepare preview");
        assert_eq!((preview.width, preview.height), (32, 24));

        // On macOS, verify fit_preview_frame works directly on a real VideoToolbox MacVideoSurface
        // synthesized from software OpenH264 (zero camera hardware touched).
        #[cfg(target_os = "macos")]
        {
            let bitstream = encode_test_keyframe(160, 96, 40, 180, 220);
            let mut vt = crate::macos::VtH264Decoder::new().unwrap();
            let surface_frame = vt
                .decode_annex_b(&bitstream)
                .expect("VT should decode synthetic keyframe");
            assert!(surface_frame.mac_surface().is_some());
            let preview_bgra = fit_preview_frame(&surface_frame, 80, 48)
                .expect("MacVideoSurface should downscale into BGRA preview");
            assert_eq!((preview_bgra.width, preview_bgra.height), (80, 48));
            assert!(preview_bgra.mac_surface().is_none());
            assert_eq!(preview_bgra.into_bgra().unwrap().2.len(), 80 * 48 * 4);
        }
    }

    fn build_stap_a(nals: &[&[u8]]) -> Vec<u8> {
        let mut stap_a = vec![24u8];
        for nal in nals {
            stap_a.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            stap_a.extend_from_slice(nal);
        }
        stap_a
    }

    fn build_fua_packets(nal: &[u8], parts: usize) -> Vec<Vec<u8>> {
        let nri = nal[0] & 0x60;
        let nal_type = nal[0] & 0x1F;
        let body = &nal[1..];
        let mut out = Vec::with_capacity(parts);
        for i in 0..parts {
            let start = (body.len() * i) / parts;
            let end = (body.len() * (i + 1)) / parts;
            let chunk = &body[start..end];
            let mut pkt = Vec::with_capacity(2 + chunk.len());
            pkt.push(nri | 28);
            let mut fu_hdr = nal_type;
            if i == 0 {
                fu_hdr |= 0x80; // Start bit
            }
            if i + 1 == parts {
                fu_hdr |= 0x40; // End bit
            }
            pkt.push(fu_hdr);
            pkt.extend_from_slice(chunk);
            out.push(pkt);
        }
        out
    }

    #[test]
    fn h264_decoder_push_rtp_packet_single_nal_stap_a_fua_and_seq_wraparound() {
        let (w, h) = (96usize, 64usize);
        let annex_b = encode_test_keyframe(w, h, 30, 150, 210);
        let nals = split_annex_b_nals(&annex_b);
        assert!(nals.len() >= 3, "expected SPS, PPS, IDR NALs");

        // 1. Single NAL sequence via push_rtp_packet.
        let mut dec = H264VideoDecoder::new().unwrap();
        let mut decoded = None;
        for (i, nal) in nals.iter().enumerate() {
            let marker = i + 1 == nals.len();
            let out = dec.push_rtp_packet(100 + i as u16, nal, marker);
            if marker {
                decoded = out;
            } else {
                assert!(out.is_none());
            }
        }
        let f1 = decoded.expect("Single NAL packets should decode cleanly");
        assert_eq!((f1.width, f1.height), (w as u32, h as u32));
        assert_eq!(dec.seq_gaps(), 0);
        assert!(!dec.take_needs_keyframe());

        // 2. STAP-A packet at next contiguous seq.
        let stap_a = build_stap_a(&nals);
        let next_seq = 100 + nals.len() as u16;
        let f2 = dec
            .push_rtp_packet(next_seq, &stap_a, true)
            .expect("STAP-A packet should decode cleanly");
        assert_eq!((f2.width, f2.height), (w as u32, h as u32));
        assert_eq!(dec.seq_gaps(), 0);
        assert!(!dec.take_needs_keyframe());

        // 3. Multi-packet FU-A spanning 16-bit sequence wraparound (65534 -> 65535 -> 0 -> 1).
        let mut dec_wrap = H264VideoDecoder::new().unwrap();
        let prefix = &nals[..nals.len() - 1];
        let idr = nals[nals.len() - 1];
        let fua_pkts = build_fua_packets(idr, 3);
        let mut seq: u16 = 65535u16.wrapping_sub(prefix.len() as u16);
        for nal in prefix {
            assert!(dec_wrap.push_rtp_packet(seq, nal, false).is_none());
            seq = seq.wrapping_add(1);
        }
        // seq is now 65535; FU-A chunks traverse 65535 -> 0 -> 1 with zero gaps!
        assert_eq!(seq, 65535);
        assert!(dec_wrap.push_rtp_packet(seq, &fua_pkts[0], false).is_none());
        seq = seq.wrapping_add(1);
        assert_eq!(seq, 0);
        assert!(dec_wrap.push_rtp_packet(seq, &fua_pkts[1], false).is_none());
        seq = seq.wrapping_add(1);
        assert_eq!(seq, 1);
        let wrapped_frame = dec_wrap
            .push_rtp_packet(seq, &fua_pkts[2], true)
            .expect("FU-A crossing 65535 -> 0 wraparound must decode without gap");
        assert_eq!(
            (wrapped_frame.width, wrapped_frame.height),
            (w as u32, h as u32)
        );
        assert_eq!(dec_wrap.seq_gaps(), 0);
        assert!(!dec_wrap.take_needs_keyframe());
    }

    #[test]
    fn h264_decoder_mid_frame_seq_gap_discards_partial_fua_and_recovers_cleanly() {
        let (w, h) = (96usize, 64usize);
        let annex_b = encode_test_keyframe(w, h, 200, 80, 50);
        let nals = split_annex_b_nals(&annex_b);
        let prefix = &nals[..nals.len() - 1];
        let idr = nals[nals.len() - 1];
        let fua4 = build_fua_packets(idr, 4);
        let stap_a = build_stap_a(&nals);

        // Prime decoder with one clean frame at seq 10.
        let mut dec = H264VideoDecoder::new().unwrap();
        assert!(dec.push_rtp_packet(10, &stap_a, true).is_some());
        assert_eq!(dec.seq_gaps(), 0);
        assert!(!dec.take_needs_keyframe());

        // Start a fragmented frame: prefix NALs + FU-A chunk 0, then DROP chunk 1!
        let mut seq = 11u16;
        for nal in prefix {
            assert!(dec.push_rtp_packet(seq, nal, false).is_none());
            seq = seq.wrapping_add(1);
        }
        assert!(dec.push_rtp_packet(seq, &fua4[0], false).is_none());
        // Skip chunk 1 (`seq + 1`), deliver chunk 2 (`seq + 2`, marker=false) and chunk 3 (`seq + 3`, marker=true).
        let seq_after_drop = seq.wrapping_add(2);
        assert!(
            dec.push_rtp_packet(seq_after_drop, &fua4[2], false)
                .is_none()
        );
        assert_eq!(dec.seq_gaps(), 1);
        assert!(dec.take_needs_keyframe(), "gap must flag needs_keyframe");
        assert!(
            !dec.take_needs_keyframe(),
            "take_needs_keyframe must clear flag after reading"
        );
        // Trailing end fragment of damaged AU must also be discarded, clearing `broken` on marker=true.
        assert!(
            dec.push_rtp_packet(seq_after_drop.wrapping_add(1), &fua4[3], true)
                .is_none()
        );
        assert_eq!(dec.seq_gaps(), 1);

        // Next clean frame recovers immediately!
        let recovered = dec
            .push_rtp_packet(seq_after_drop.wrapping_add(2), &stap_a, true)
            .expect("decoder must recover cleanly after damaged AU ends");
        assert_eq!((recovered.width, recovered.height), (w as u32, h as u32));
        assert!(!dec.take_needs_keyframe());
    }

    #[test]
    fn h264_decoder_gap_on_empty_buf_fua_continuation_drops_damaged_au_and_recovers() {
        let (w, h) = (96usize, 64usize);
        let annex_b = encode_test_keyframe(w, h, 60, 220, 90);
        let nals = split_annex_b_nals(&annex_b);
        let idr = nals[nals.len() - 1];
        let fua3 = build_fua_packets(idr, 3);
        let stap_a = build_stap_a(&nals);

        let mut dec = H264VideoDecoder::new().unwrap();
        // Clean frame at seq 50 leaves `annex_b_buf` empty.
        assert!(dec.push_rtp_packet(50, &stap_a, true).is_some());
        assert_eq!(dec.seq_gaps(), 0);

        // Case A: Gap lands on mid-FU-A continuation (S=0, marker=false) -> drops it and sets broken=true.
        // Packet 51 (FU-A S=1) was lost; packet 52 (FU-A S=0, marker=false) arrives.
        assert!(dec.push_rtp_packet(52, &fua3[1], false).is_none());
        assert_eq!(dec.seq_gaps(), 1);
        assert!(dec.take_needs_keyframe());
        // Packet 53 (FU-A S=0, E=1, marker=true) closes the damaged AU and clears broken.
        assert!(dec.push_rtp_packet(53, &fua3[2], true).is_none());
        assert_eq!(dec.seq_gaps(), 1);
        assert!(!dec.take_needs_keyframe());
        // Packet 54 clean STAP-A decodes cleanly.
        assert!(dec.push_rtp_packet(54, &stap_a, true).is_some());

        // Case B: Gap lands on final FU-A continuation (S=0, E=1, marker=true) -> drops it, broken=false immediately.
        assert!(dec.push_rtp_packet(56, &fua3[2], true).is_none());
        assert_eq!(dec.seq_gaps(), 2);
        assert!(dec.take_needs_keyframe());
        // Immediately next packet 57 decodes cleanly.
        let f = dec
            .push_rtp_packet(57, &stap_a, true)
            .expect("broken must already be cleared when S=0 continuation had marker=true");
        assert_eq!((f.width, f.height), (w as u32, h as u32));

        // Case C: Inter-frame burst gap (57 -> 62 skips 4 packets: 58..=61) landing on a clean
        // STAP-A keyframe: accumulates all 4 missing packets + needs_keyframe, yet decodes cleanly.
        let f_clean = dec
            .push_rtp_packet(62, &stap_a, true)
            .expect("clean new keyframe after inter-frame gap should decode");
        assert_eq!((f_clean.width, f_clean.height), (w as u32, h as u32));
        assert_eq!(dec.seq_gaps(), 6);
        assert!(dec.take_needs_keyframe());

        // Case D: Late/reordered packet (seq 60 < 62) is dropped without inflating loss or
        // regressing `last_seq`, so contiguous packet 63 still decodes with zero extra gaps.
        assert!(dec.push_rtp_packet(60, &stap_a, true).is_none());
        assert_eq!(dec.seq_gaps(), 6);
        assert!(!dec.take_needs_keyframe());
        assert!(dec.push_rtp_packet(63, &stap_a, true).is_some());
        assert_eq!(dec.seq_gaps(), 6);
        assert!(!dec.take_needs_keyframe());
    }

    #[test]
    #[ignore = "benchmark; run with --release -- --ignored --nocapture"]
    fn bench_video_scale_and_h264_encode() {
        use std::time::Instant;

        const FRAMES: usize = 30;
        let (src_w, src_h) = (1280u32, 720u32);
        let (max_w, max_h) = (640u32, 360u32);

        let mut rgba = vec![0u8; (src_w * src_h * 4) as usize];
        for y in 0..src_h as usize {
            for x in 0..src_w as usize {
                let off = (y * src_w as usize + x) * 4;
                rgba[off] = ((x * 255) / src_w as usize) as u8;
                rgba[off + 1] = ((y * 255) / src_h as usize) as u8;
                rgba[off + 2] = ((x ^ y) & 0xff) as u8;
                rgba[off + 3] = 255;
            }
        }

        let mut scratch = ScreenScaleScratch::default();
        let mut enc = H264VideoEncoder::new_camera().unwrap();

        // Warm up scratch allocation & OpenH264 internal buffers.
        let (dst_w, dst_h) =
            downscale_rgba_area_to_bgra_and_i420(&rgba, src_w, src_h, max_w, max_h, &mut scratch);
        let _ = enc
            .encode_i420(
                &scratch.y,
                &scratch.u,
                &scratch.v,
                dst_w as usize,
                dst_h as usize,
            )
            .unwrap();

        let mut scale_ns = 0u128;
        let mut enc_ns = 0u128;
        let mut total_bytes = 0usize;
        let t_all = Instant::now();

        for i in 0..FRAMES {
            // Mutate a small stripe per frame so temporal compression behaves realistically.
            let stripe_row = (i * 17) % src_h as usize;
            let row_start = stripe_row * src_w as usize * 4;
            for b in &mut rgba[row_start..row_start + 256] {
                *b = b.wrapping_add(29);
            }

            let t0 = Instant::now();
            let (dw, dh) = downscale_rgba_area_to_bgra_and_i420(
                &rgba,
                src_w,
                src_h,
                max_w,
                max_h,
                &mut scratch,
            );
            scale_ns += t0.elapsed().as_nanos();

            let t1 = Instant::now();
            let bs = enc
                .encode_i420(&scratch.y, &scratch.u, &scratch.v, dw as usize, dh as usize)
                .unwrap();
            enc_ns += t1.elapsed().as_nanos();
            total_bytes += bs.len();
        }

        let total_secs = t_all.elapsed().as_secs_f64().max(1e-9);
        let total_ms = total_secs * 1000.0;
        let fps = FRAMES as f64 / total_secs;
        let ms_per_frame = total_ms / FRAMES as f64;
        let scale_ms = (scale_ns as f64 / 1_000_000.0) / FRAMES as f64;
        let encode_ms = (enc_ns as f64 / 1_000_000.0) / FRAMES as f64;
        let avg_bytes = total_bytes / FRAMES;
        println!(
            "bench_video_scale_and_h264_encode: {FRAMES} frames ({src_w}x{src_h} -> {dst_w}x{dst_h}) in {total_ms:.2} ms | {fps:.1} frames/sec | {ms_per_frame:.2} ms/frame (scale {scale_ms:.2} ms, encode {encode_ms:.2} ms, avg {avg_bytes} B/frame)"
        );
        assert_eq!((dst_w, dst_h), (640, 360));
        assert!(total_bytes > 0);
    }

    #[test]
    fn trim_h264_backlog_preserves_small_queues_and_drains_oversized_queues() {
        let p_frame = vec![0, 0, 0, 1, 0x41, 0x9A];
        let idr_frame = vec![0, 0, 0, 1, 0x65, 0x88];
        let sps_frame = vec![0, 0, 1, 0x67, 0x42];
        assert!(!annex_b_contains_idr(&p_frame));
        assert!(annex_b_contains_idr(&idr_frame));
        assert!(annex_b_contains_idr(&sps_frame));

        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(p_frame.clone()).unwrap();
        let (frame, dropped, needs_kf) = trim_h264_backlog(p_frame.clone(), &mut rx, 2);
        assert_eq!(frame, p_frame);
        assert_eq!(dropped, 0);
        assert!(!needs_kf);
        assert_eq!(rx.len(), 1);
        let _ = rx.try_recv();

        // Exceed backlog ending on a P-frame -> drains all and requests a keyframe.
        for _ in 0..4 {
            tx.send(p_frame.clone()).unwrap();
        }
        let (frame, dropped, needs_kf) = trim_h264_backlog(idr_frame.clone(), &mut rx, 2);
        assert_eq!(frame, p_frame);
        assert_eq!(dropped, 4);
        assert!(needs_kf);
        assert_eq!(rx.len(), 0);

        // Exceed backlog ending on an IDR -> drains all and does NOT need an extra keyframe.
        for _ in 0..3 {
            tx.send(p_frame.clone()).unwrap();
        }
        tx.send(idr_frame.clone()).unwrap();
        let (frame, dropped, needs_kf) = trim_h264_backlog(p_frame.clone(), &mut rx, 2);
        assert_eq!(frame, idr_frame);
        assert_eq!(dropped, 4);
        assert!(!needs_kf);
        assert_eq!(rx.len(), 0);
    }

    #[test]
    fn h264_decoder_recovers_after_lost_marker_and_caps_buffer_and_resize_guards_short_input() {
        let (w, h) = (96usize, 64usize);
        let annex_b = encode_test_keyframe(w, h, 30, 140, 200);
        let nals = split_annex_b_nals(&annex_b);
        assert!(nals.len() >= 3);

        // 1. Simulate a lost RTP marker causing a sequence gap (`broken = true`), followed
        //    immediately by clean SPS/PPS/IDR packets: must recover without discarding the IDR.
        let mut dec = H264VideoDecoder::new().unwrap();
        // Start an incomplete FU-A fragment (marker=false), then skip seq numbers so broken=true.
        assert!(
            dec.push_rtp_packet(1, &[0x60 | 28, 0x80 | 1, 0xAA, 0xBB], false)
                .is_none()
        );
        // Clean SPS arrives after a sequence gap (seq 10) -> clears `broken` immediately.
        let mut decoded = None;
        for (i, nal) in nals.iter().enumerate() {
            let seq = 10u16 + i as u16;
            let marker = i + 1 == nals.len();
            let out = dec.push_rtp_packet(seq, nal, marker);
            if marker {
                decoded = out;
            }
        }
        let frame = decoded.expect("clean SPS/PPS/IDR after lost marker must recover immediately");
        assert_eq!((frame.width, frame.height), (w as u32, h as u32));

        // 2. Oversized Annex-B accumulation exceeding MAX_ANNEX_B_BYTES resets cleanly without OOM.
        let mut dec_cap = H264VideoDecoder::new().unwrap();
        let big_chunk = vec![0x41u8; 1024 * 1024];
        for seq in 0u16..10 {
            assert!(dec_cap.push_rtp_packet(seq, &big_chunk, false).is_none());
        }
        assert!(dec_cap.annex_b_buf.len() <= 8 * 1024 * 1024);

        // 3. `resize_rgb_even` rejects short buffers even on the passthrough branch (w <= max_w).
        let (out, rw, rh) = resize_rgb_even(&[0u8; 4], 16, 16, 64, 64);
        assert!(out.is_empty());
        assert_eq!((rw, rh), (0, 0));

        // 4. Fragmented FU-A IDR keyframe recovers immediately when a sequence gap occurs
        //    mid-frame (SPS/PPS already primed on decoder from an earlier frame).
        let mut dec_fua = H264VideoDecoder::new().expect("decoder");
        let mut seq = 1u16;
        let mut idr_nal: Option<&[u8]> = None;
        let mut primed = None;
        for (i, nal) in nals.iter().enumerate() {
            if (nal[0] & 0x1F) == 5 {
                idr_nal = Some(nal);
            }
            let marker = i + 1 == nals.len();
            let out = dec_fua.push_rtp_packet(seq, nal, marker);
            if marker {
                primed = out;
            }
            seq = seq.wrapping_add(1);
        }
        assert!(primed.is_some(), "initial keyframe must prime SPS/PPS");
        let idr = idr_nal.expect("test keyframe contains IDR NAL");
        assert!(idr.len() > 4);
        // Start a non-IDR frame (`annex_b_buf` non-empty, `marker = false`), then drop packets
        // so the next arrival hits `RtpSeqStep::Gap` with non-empty `annex_b_buf`.
        assert!(
            dec_fua
                .push_rtp_packet(seq, &[0x41, 0x9A, 0x00, 0x00], false)
                .is_none()
        );
        // Jump sequence number and deliver IDR fragmented into two RFC 6184 FU-A packets.
        let gap_seq = seq.wrapping_add(10);
        let fua_indicator = (idr[0] & 0xE0) | 28;
        let idr_type = idr[0] & 0x1F;
        let body = &idr[1..];
        let split = body.len() / 2;
        let mut pkt1 = Vec::with_capacity(2 + split);
        pkt1.push(fua_indicator);
        pkt1.push(0x80 | idr_type); // Start bit set, inner NAL = 5 (IDR)
        pkt1.extend_from_slice(&body[..split]);
        let mut pkt2 = Vec::with_capacity(2 + (body.len() - split));
        pkt2.push(fua_indicator);
        pkt2.push(0x40 | idr_type); // End bit set, inner NAL = 5 (IDR)
        pkt2.extend_from_slice(&body[split..]);

        assert!(dec_fua.push_rtp_packet(gap_seq, &pkt1, false).is_none());
        let recovered = dec_fua
            .push_rtp_packet(gap_seq.wrapping_add(1), &pkt2, true)
            .expect("FU-A fragmented IDR must recover immediately from mid-frame loss");
        assert_eq!((recovered.width, recovered.height), (w as u32, h as u32));
    }

    #[test]
    fn downscale_rgba_to_rgb_and_bgra_even_swaps_channels_and_rejects_short_buffers() {
        // 8x6 solid RGBA(20, 120, 220, 255) downscaled to max 4x4 yields even 4x2 (or 4x4) with exact RGB/BGRA.
        let (sw, sh) = (8usize, 6usize);
        let mut rgba = Vec::with_capacity(sw * sh * 4);
        for _ in 0..(sw * sh) {
            rgba.extend_from_slice(&[20, 120, 220, 255]);
        }
        let (rgb, bgra, dw, dh) =
            downscale_rgba_to_rgb_and_bgra_even(&rgba, sw as u32, sh as u32, 4, 4);
        assert!(dw > 0 && dh > 0 && dw % 2 == 0 && dh % 2 == 0);
        assert_eq!(rgb.len(), (dw * dh * 3) as usize);
        assert_eq!(bgra.len(), (dw * dh * 4) as usize);
        assert_eq!(&rgb[..3], &[20, 120, 220]);
        assert_eq!(&bgra[..4], &[220, 120, 20, 255]);

        // Undersized source buffer or zero max dimensions returns empty outputs cleanly.
        assert_eq!(
            downscale_rgba_to_rgb_and_bgra_even(&[0u8; 8], 8, 6, 4, 4),
            (Vec::new(), Vec::new(), 0, 0)
        );
        assert_eq!(
            downscale_rgba_to_rgb_and_bgra_even(&rgba, 8, 6, 0, 4),
            (Vec::new(), Vec::new(), 0, 0)
        );
    }
}
