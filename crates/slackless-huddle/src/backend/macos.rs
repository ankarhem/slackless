//! macOS hardware-accelerated [`MediaBackend`] implementation (all M1/M2/M3/M4 & Intel Macs).
//!
//! Runtime-probes hardware AV1 decode (`VTIsHardwareDecodeSupported`) so M3/M4 Macs use HW AV1
//! decode while M1/M2 Macs gracefully prefer HW H.264 decode and fall back to `rav1d` for AV1.

#![cfg(target_os = "macos")]

use std::path::Path;
use std::sync::Arc;

use tokio::sync::mpsc;

use super::portable::{LazyOpenH264Decoder, SoftwareAv1Decoder, SoftwareScreenShare};
use super::{
    AudioDeviceChangeKind, AudioDeviceMonitorHandle, AudioLoopHandle, CameraConfig, CameraHandle,
    CameraPreviewConfig, CameraPreviewHandle, HwAudioDuplexConfig, HwAudioDuplexHandle,
    MediaBackend, MediaCapabilities, MicrophoneAccess, ScreenShareConfig, ScreenShareHandle,
    SystemAudioTapHandle, VideoDecoderHandle, VideoFrameSink,
};
use crate::audio::ring::SpscRing;
use crate::macos::{
    AvVtCameraCapture, CoreAudioDeviceMonitor, MacRoutedAudioLoop, MacSystemAudioTap,
    MacVoiceProcessingIo, ScVtScreenCapture, VtAv1Decoder, VtH264Decoder, capture_macos_thumbnails,
    has_screen_capture_permission, list_macos_cameras, measure_audio_file_rms,
    open_screen_capture_settings, play_routed_audio_oneshot, request_screen_capture_permission,
    supports_hw_av1_decode, supports_hw_h264_decode, supports_native_system_audio_tap,
};
use crate::metrics::HuddlePerfCounters;
use crate::video::{CameraDeviceInfo, VideoFrame, select_camera_index};
use crate::{HuddleError, Result};

pub struct MacOsMediaBackend;

pub static MACOS_BACKEND: MacOsMediaBackend = MacOsMediaBackend;

impl ScreenShareHandle for ScVtScreenCapture {
    fn force_keyframe(&self) {
        ScVtScreenCapture::force_keyframe(self);
    }

    fn set_target_bitrate(&self, bitrate_bps: u32) {
        ScVtScreenCapture::set_target_bitrate(self, bitrate_bps);
    }
}

impl CameraHandle for AvVtCameraCapture {
    fn set_blur(&self, enabled: bool) {
        AvVtCameraCapture::set_blur(self, enabled);
    }

    fn force_keyframe(&self) {
        AvVtCameraCapture::force_keyframe(self);
    }

    fn set_target_bitrate(&self, bitrate_bps: u32) {
        AvVtCameraCapture::set_target_bitrate(self, bitrate_bps);
    }

    fn set_compact(&self, compact: bool) {
        AvVtCameraCapture::set_compact(self, compact);
    }
}

impl CameraPreviewHandle for AvVtCameraCapture {
    fn set_blur(&self, enabled: bool) {
        AvVtCameraCapture::set_blur(self, enabled);
    }
}

struct MacAudioDeviceMonitor {
    _inner: CoreAudioDeviceMonitor,
}

impl AudioDeviceMonitorHandle for MacAudioDeviceMonitor {}

impl SystemAudioTapHandle for MacSystemAudioTap {
    fn sample_rate(&self) -> u32 {
        MacSystemAudioTap::sample_rate(self)
    }
}

impl AudioLoopHandle for MacRoutedAudioLoop {
    fn stop(&mut self) {
        MacRoutedAudioLoop::stop(self);
    }
}

impl HwAudioDuplexHandle for MacVoiceProcessingIo {
    fn set_processing(&self, enable_aec_ns: bool, enable_agc: bool) {
        MacVoiceProcessingIo::set_processing(self, enable_aec_ns, enable_agc);
    }
}

const HW_H264_FAILURE_FALLBACK_THRESHOLD: u32 = 8;

/// Returns `true` if `annex_b` contains both an H.264 SPS (`nal_type == 7`) and an IDR slice
/// (`nal_type == 5`), meaning a decoder can decode it cleanly without prior reference frames.
fn h264_annex_b_has_sps_and_idr(annex_b: &[u8]) -> bool {
    let (mut has_sps, mut has_idr) = (false, false);
    for nal_type in crate::video::annex_b_nal_types(annex_b) {
        has_sps |= nal_type == 7;
        has_idr |= nal_type == 5;
        if has_sps && has_idr {
            return true;
        }
    }
    false
}

/// Hardware VideoToolbox H.264 decoder with **lazy** OpenH264 fallback (allocates 0 MB of SW
/// decoder memory unless HW fails repeatedly or rejects a keyframe).
struct MacH264Decoder {
    vt: Option<VtH264Decoder>,
    sw: LazyOpenH264Decoder,
    hw_consecutive_failures: u32,
    /// `true` once VideoToolbox has decoded at least one frame. Delta P-frames arriving mid-GOP
    /// before the initial SPS+PPS+IDR keyframe cannot be decoded by *any* decoder and must not
    /// trigger permanent software fallback while we wait for our PLI/FIR keyframe.
    seen_keyframe: bool,
}

impl MacH264Decoder {
    fn new() -> Self {
        Self {
            vt: VtH264Decoder::new().ok(),
            sw: LazyOpenH264Decoder::new(),
            hw_consecutive_failures: 0,
            seen_keyframe: false,
        }
    }
}

impl VideoDecoderHandle for MacH264Decoder {
    fn backend_name(&self) -> &'static str {
        if self.vt.is_some() {
            "H.264 (VideoToolbox HW)"
        } else {
            "H.264 (OpenH264 SW)"
        }
    }

    fn decode_unit(&mut self, unit: &[u8]) -> Option<VideoFrame> {
        if let Some(vt) = self.vt.as_mut() {
            if let Some(frame) = vt.decode_annex_b(unit) {
                self.seen_keyframe = true;
                self.hw_consecutive_failures = 0;
                return Some(frame);
            }
            let is_keyframe = h264_annex_b_has_sps_and_idr(unit);
            if is_keyframe && let Some(frame) = self.sw.decode_annex_b(unit) {
                if let Some(hdr) = crate::flight_recorder::extract_h264_sps_pps(unit) {
                    crate::flight_recorder::record_global(
                        crate::flight_recorder::FlightEvent::CodecHeaderRejected {
                            codec: "video/H264".to_owned(),
                            backend: "H.264 (VideoToolbox HW)".to_owned(),
                            header_hex: crate::flight_recorder::bytes_to_hex(&hdr),
                            fell_back_to_sw: true,
                        },
                    );
                }
                tracing::warn!(
                    "VideoToolbox H.264 rejected keyframe; switching immediately to OpenH264 SW"
                );
                self.vt = None;
                return Some(frame);
            }
            if !self.seen_keyframe && !is_keyframe {
                return None;
            }
            self.hw_consecutive_failures = self.hw_consecutive_failures.saturating_add(1);
            if self.hw_consecutive_failures < HW_H264_FAILURE_FALLBACK_THRESHOLD {
                return None;
            }
            tracing::warn!(
                failures = self.hw_consecutive_failures,
                "VideoToolbox H.264 decode failed repeatedly; falling back to OpenH264 SW"
            );
            self.vt = None;
        }
        self.sw.decode_annex_b(unit)
    }
}

const HW_AV1_FAILURE_FALLBACK_THRESHOLD: u32 = 8;

/// Returns `true` if `unit` (a low-overhead AV1 temporal unit of sized OBUs) contains an
/// `OBU_SEQUENCE_HEADER` (`obu_type == 1`), identifying a self-contained keyframe / new CVS.
fn av1_unit_has_sequence_header(unit: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < unit.len() {
        let hdr = unit[pos];
        let obu_type = (hdr >> 3) & 0x0f;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        let hdr_len = if has_ext { 2 } else { 1 };
        if pos + hdr_len > unit.len() {
            return false;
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
                return false;
            }
            (val, consumed)
        } else {
            (unit.len() - (pos + hdr_len), 0)
        };
        let total = match hdr_len
            .checked_add(size_len)
            .and_then(|n| n.checked_add(payload_len))
        {
            Some(t) if pos + t <= unit.len() => t,
            _ => return false,
        };
        if obu_type == 1 {
            return true;
        }
        pos += total;
    }
    false
}

/// Generic HW->SW fallback state machine for AV1 decoding: falls back immediately when HW
/// rejects a self-contained keyframe (`OBU_SEQUENCE_HEADER`) that `Sw` decodes (e.g. Profile 1
/// 4:4:4 screen shares), ignores pre-keyframe delta frames before the first sequence header so
/// mid-GOP joins never downgrade M3/M4+ hardware decode, and falls back after
/// [`HW_AV1_FAILURE_FALLBACK_THRESHOLD`] consecutive HW failures once a sequence header has been
/// seen, resetting the failure counter on any successful HW frame.
struct Av1FallbackState<Hw, Sw> {
    hw: Option<Hw>,
    sw: Option<Sw>,
    hw_consecutive_failures: u32,
    seen_sequence_header: bool,
}

impl<Hw, Sw> Av1FallbackState<Hw, Sw> {
    fn new(hw: Option<Hw>, sw: Option<Sw>) -> Self {
        Self {
            hw,
            sw,
            hw_consecutive_failures: 0,
            seen_sequence_header: false,
        }
    }

    fn is_hw_active(&self) -> bool {
        self.hw.is_some()
    }

    fn decode_with<F, G, H>(
        &mut self,
        unit: &[u8],
        mut decode_hw: F,
        mut make_sw: G,
        mut decode_sw: H,
    ) -> Option<VideoFrame>
    where
        F: FnMut(&mut Hw, &[u8]) -> Option<VideoFrame>,
        G: FnMut() -> Option<Sw>,
        H: FnMut(&mut Sw, &[u8]) -> Option<VideoFrame>,
    {
        if let Some(hw) = self.hw.as_mut() {
            let has_seq_hdr = av1_unit_has_sequence_header(unit);
            if has_seq_hdr {
                self.seen_sequence_header = true;
            }
            if let Some(frame) = decode_hw(hw, unit) {
                self.seen_sequence_header = true;
                self.hw_consecutive_failures = 0;
                return Some(frame);
            }
            // If HW rejects a self-contained keyframe (contains `OBU_SEQUENCE_HEADER`, e.g.
            // Profile 1 4:4:4 screen-content AV1), immediately try `rav1d` on this exact unit
            // so we never discard the keyframe and stall a static screen share.
            if has_seq_hdr {
                if self.sw.is_none() {
                    self.sw = make_sw();
                }
                if let Some(sw) = self.sw.as_mut()
                    && let Some(frame) = decode_sw(sw, unit)
                {
                    if let Some(seq_hdr) =
                        crate::flight_recorder::extract_av1_sequence_header_obu(unit)
                    {
                        crate::flight_recorder::record_global(
                            crate::flight_recorder::FlightEvent::CodecHeaderRejected {
                                codec: "video/AV1".to_owned(),
                                backend: "AV1 (VideoToolbox HW)".to_owned(),
                                header_hex: crate::flight_recorder::bytes_to_hex(seq_hdr),
                                fell_back_to_sw: true,
                            },
                        );
                    }
                    tracing::info!(
                        "VideoToolbox HW AV1 rejected keyframe; switching immediately to rav1d"
                    );
                    self.hw = None;
                    return Some(frame);
                }
            }
            // Joining an AV1 stream mid-GOP delivers delta frames before the first
            // `OBU_SEQUENCE_HEADER` keyframe; VideoToolbox returns `None` until it sees a
            // sequence header, so never count pre-keyframe delta frames as HW failures.
            if !self.seen_sequence_header {
                return None;
            }
            // Wait for initial sequence header / keyframe; only fall back to `rav1d` if HW
            // fails repeatedly on decodable units (e.g. unsupported profile/12-bit).
            self.hw_consecutive_failures = self.hw_consecutive_failures.saturating_add(1);
            if self.hw_consecutive_failures < HW_AV1_FAILURE_FALLBACK_THRESHOLD {
                return None;
            }
            tracing::info!("VideoToolbox HW AV1 decode unavailable for stream; switching to rav1d");
            self.hw = None;
        }
        if self.sw.is_none() {
            self.sw = make_sw();
        }
        decode_sw(self.sw.as_mut()?, unit)
    }
}

/// Runtime-gated VideoToolbox HW AV1 decoder (M3/M4+) with seamless lazy `rav1d` fallback
/// (always uses `rav1d` on M1/M2 without assuming M3+).
struct MacAv1Decoder {
    state: Av1FallbackState<VtAv1Decoder, SoftwareAv1Decoder>,
}

impl MacAv1Decoder {
    fn new() -> Result<Self> {
        let vt = VtAv1Decoder::new().ok();
        // On M1/M2 where `vt` is None, initialize `rav1d` immediately; on M3+ keep it lazy.
        let sw = if vt.is_none() {
            Some(SoftwareAv1Decoder::new()?)
        } else {
            None
        };
        Ok(Self {
            state: Av1FallbackState::new(vt, sw),
        })
    }
}

impl VideoDecoderHandle for MacAv1Decoder {
    fn backend_name(&self) -> &'static str {
        if self.state.is_hw_active() {
            "AV1 (VideoToolbox HW)"
        } else {
            "AV1 (rav1d SW)"
        }
    }

    fn decode_unit(&mut self, unit: &[u8]) -> Option<VideoFrame> {
        self.state.decode_with(
            unit,
            |vt, u| vt.decode_temporal_unit(u),
            || SoftwareAv1Decoder::new().ok(),
            |sw, u| sw.decode_unit(u),
        )
    }
}

/// Resolve a [`CameraConfig`]'s requested device index against the current native `AVFoundation`
/// camera list, falling back to the primary device when `None` or unplugged.
fn resolve_camera_start_config(
    mut config: CameraConfig,
    available: &[CameraDeviceInfo],
) -> Result<CameraConfig> {
    let picked = select_camera_index(config.device_index, available)
        .ok_or_else(|| HuddleError::Video("no camera device found".into()))?;
    config.device_index = Some(picked);
    Ok(config)
}

fn start_camera_with<L, S>(
    config: CameraConfig,
    outbound_h264_tx: mpsc::UnboundedSender<Vec<u8>>,
    on_preview: VideoFrameSink,
    list_devices: L,
    start_native: S,
) -> Result<Box<dyn CameraHandle>>
where
    L: FnOnce() -> Vec<CameraDeviceInfo>,
    S: FnOnce(
        CameraConfig,
        mpsc::UnboundedSender<Vec<u8>>,
        VideoFrameSink,
    ) -> Result<Box<dyn CameraHandle>>,
{
    let available = list_devices();
    let resolved = resolve_camera_start_config(config, &available)?;
    start_native(resolved, outbound_h264_tx, on_preview)
}

impl MediaBackend for MacOsMediaBackend {
    fn name(&self) -> &'static str {
        "macOS Native (ScreenCaptureKit / AVFoundation / VideoToolbox)"
    }

    fn capabilities(&self) -> MediaCapabilities {
        MediaCapabilities {
            hw_h264_encode: true,
            hw_h264_decode: supports_hw_h264_decode(),
            hw_av1_decode: supports_hw_av1_decode(),
            hw_camera_capture: true,
            zero_copy_gpu_surface: true,
            native_system_audio_tap: supports_native_system_audio_tap(),
            native_device_hotplug: true,
            hw_audio_dsp: true,
        }
    }

    fn has_screen_capture_permission(&self) -> bool {
        has_screen_capture_permission()
    }

    fn request_screen_capture_permission(&self) -> bool {
        request_screen_capture_permission()
    }

    fn open_screen_capture_settings(&self) {
        open_screen_capture_settings();
    }

    fn list_cameras(&self) -> Vec<CameraDeviceInfo> {
        list_macos_cameras()
    }

    fn capture_screen_thumbnails(
        &self,
        monitors_only: bool,
        max_w: u32,
        max_h: u32,
    ) -> Vec<(String, VideoFrame)> {
        if !self.has_screen_capture_permission() {
            return Vec::new();
        }
        if let Some(thumbs) = capture_macos_thumbnails(monitors_only, max_w, max_h) {
            return thumbs;
        }
        crate::screen::capture_screen_thumbnails_xcap(monitors_only, max_w, max_h)
    }

    fn start_screen_share(
        &self,
        config: ScreenShareConfig,
        outbound_h264_tx: mpsc::UnboundedSender<Vec<u8>>,
        on_preview: VideoFrameSink,
        perf: Arc<HuddlePerfCounters>,
    ) -> Result<Box<dyn ScreenShareHandle>> {
        if !self.has_screen_capture_permission() {
            return Err(HuddleError::Video(
                "Screen Recording permission not granted. Grant access in System Settings > Privacy & Security > Screen Recording."
                    .into(),
            ));
        }
        match ScVtScreenCapture::start(
            &config,
            outbound_h264_tx.clone(),
            Arc::clone(&on_preview),
            Arc::clone(&perf),
        ) {
            Ok(hw) => Ok(Box::new(hw)),
            Err(err) => {
                if !self.has_screen_capture_permission() {
                    return Err(err);
                }
                tracing::warn!(
                    source_id = %config.source_id,
                    %err,
                    "ScreenCaptureKit + VideoToolbox unavailable; falling back to tuned OpenH264"
                );
                Ok(Box::new(SoftwareScreenShare::start(
                    config,
                    outbound_h264_tx,
                    on_preview,
                    perf,
                )?))
            }
        }
    }

    fn start_camera(
        &self,
        config: CameraConfig,
        outbound_h264_tx: mpsc::UnboundedSender<Vec<u8>>,
        on_preview: VideoFrameSink,
        perf: Arc<HuddlePerfCounters>,
    ) -> Result<Box<dyn CameraHandle>> {
        start_camera_with(
            config,
            outbound_h264_tx,
            on_preview,
            list_macos_cameras,
            |cfg, h264_tx, on_preview| {
                AvVtCameraCapture::start(&cfg, h264_tx, on_preview, perf)
                    .map(|hw| Box::new(hw) as Box<dyn CameraHandle>)
            },
        )
    }

    fn start_camera_preview(
        &self,
        config: CameraPreviewConfig,
        on_frame: VideoFrameSink,
    ) -> Result<Box<dyn CameraPreviewHandle>> {
        let available = list_macos_cameras();
        let resolved = select_camera_index(config.device_index, &available)
            .ok_or_else(|| HuddleError::Video("no camera device found".into()))?;
        let cap = AvVtCameraCapture::start_preview_only(
            Some(resolved),
            config.max_w,
            config.max_h,
            config.max_fps,
            config.blur_background,
            move |frame| on_frame(frame),
        )?;
        Ok(Box::new(cap))
    }

    fn create_h264_decoder(&self) -> Result<Box<dyn VideoDecoderHandle>> {
        Ok(Box::new(MacH264Decoder::new()))
    }

    fn create_av1_decoder(&self) -> Result<Box<dyn VideoDecoderHandle>> {
        Ok(Box::new(MacAv1Decoder::new()?))
    }

    fn start_audio_device_monitor(
        &self,
        on_change: Arc<dyn Fn(AudioDeviceChangeKind) + Send + Sync>,
    ) -> Option<Box<dyn AudioDeviceMonitorHandle>> {
        let inner = CoreAudioDeviceMonitor::start(move |is_input| {
            on_change(if is_input {
                AudioDeviceChangeKind::Input
            } else {
                AudioDeviceChangeKind::Output
            });
        })?;
        Some(Box::new(MacAudioDeviceMonitor { _inner: inner }))
    }

    fn native_system_audio_label(&self) -> Option<&'static str> {
        supports_native_system_audio_tap().then_some("macOS Native System Audio")
    }

    fn start_system_audio_tap(
        &self,
        ring: Arc<SpscRing<i16>>,
    ) -> Option<Result<Box<dyn SystemAudioTapHandle>>> {
        if !supports_native_system_audio_tap() {
            return None;
        }
        Some(MacSystemAudioTap::start(ring).map(|t| Box::new(t) as Box<dyn SystemAudioTapHandle>))
    }

    fn measure_audio_file_rms(&self, path: &Path) -> Option<f32> {
        measure_audio_file_rms(path)
    }

    fn play_routed_audio_oneshot(
        &self,
        path: &Path,
        device_name: Option<&str>,
        volume: f32,
    ) -> bool {
        if play_routed_audio_oneshot(path, device_name, volume) {
            return true;
        }
        let vol_arg = format!("{volume:.3}");
        std::process::Command::new("/usr/bin/afplay")
            .args(["-v", &vol_arg])
            .arg(path)
            .status()
            .is_ok_and(|s| s.success())
    }

    fn start_routed_audio_loop(
        &self,
        path: &Path,
        device_name: Option<&str>,
        volume: f32,
    ) -> Option<Box<dyn AudioLoopHandle>> {
        if let Some(routed) = MacRoutedAudioLoop::start(path, device_name, volume) {
            return Some(Box::new(routed) as Box<dyn AudioLoopHandle>);
        }
        AfplayLoopHandle::start(path, volume).map(|h| Box::new(h) as Box<dyn AudioLoopHandle>)
    }

    fn supports_routed_audio_files(&self) -> bool {
        true
    }

    fn transcode_wav_to_aac(&self, wav: &[u8], format: super::AacOutputFormat) -> Option<Vec<u8>> {
        let (file_format, out_ext) = match format {
            super::AacOutputFormat::M4a => ("m4af", "m4a"),
            super::AacOutputFormat::Adts => ("adts", "aac"),
        };
        transcode_wav_with_afconvert(wav, file_format, out_ext)
    }

    fn start_hw_audio_duplex(
        &self,
        config: HwAudioDuplexConfig<'_>,
        on_capture: super::AudioCaptureCallback,
        on_render: super::AudioRenderCallback,
    ) -> Option<Result<Box<dyn HwAudioDuplexHandle>>> {
        if config.input_device.is_some() || config.output_device.is_some() {
            return None;
        }
        Some(
            MacVoiceProcessingIo::start(
                config.sample_rate,
                config.enable_aec_ns,
                config.enable_agc,
                move |samples| on_capture(samples),
                move |samples| on_render(samples),
            )
            .map(|v| Box::new(v) as Box<dyn HwAudioDuplexHandle>),
        )
    }

    fn microphone_access(&self, timeout: std::time::Duration) -> MicrophoneAccess {
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: takes and returns plain integers, and blocks for at most `timeout_ms`.
        match unsafe { crate::macos::ffi::slackless_microphone_access(timeout_ms) } {
            1 => MicrophoneAccess::Granted,
            0 => MicrophoneAccess::Denied,
            _ => MicrophoneAccess::Unanswered,
        }
    }

    fn extract_audio_16k_mono(
        &self,
        path: &Path,
        max_samples: usize,
    ) -> Option<std::result::Result<Vec<f32>, String>> {
        use std::ffi::CString;

        let path_str = path.to_str()?;
        let c_path = CString::new(path_str).ok()?;
        let mut ptr: *mut f32 = std::ptr::null_mut();
        let mut len: usize = 0;

        // SAFETY: `c_path` is a valid NUL-terminated UTF-8 string; `ptr` and `len` are stack locals.
        let ok = unsafe {
            crate::macos::ffi::slackless_extract_audio_16k_mono(c_path.as_ptr(), &mut ptr, &mut len)
        };
        if !ok {
            return None;
        }
        if ptr.is_null() || len == 0 {
            if !ptr.is_null() {
                // SAFETY: `ptr` was allocated by `slackless_extract_audio_16k_mono`.
                unsafe { crate::macos::ffi::slackless_free_f32_buf(ptr) };
            }
            return Some(Ok(Vec::new()));
        }
        let clamped_len = len.min(max_samples);
        // SAFETY: `ptr` is valid for `len >= clamped_len` initialized `f32` samples until freed below.
        let samples = unsafe { std::slice::from_raw_parts(ptr, clamped_len) }.to_vec();
        // SAFETY: `ptr` was allocated with `malloc`/`realloc` inside `slackless_extract_audio_16k_mono`.
        unsafe { crate::macos::ffi::slackless_free_f32_buf(ptr) };
        Some(Ok(samples))
    }
}

static AFCONVERT_TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn transcode_wav_with_afconvert(wav: &[u8], file_format: &str, out_ext: &str) -> Option<Vec<u8>> {
    use std::sync::atomic::Ordering;
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let seq = AFCONVERT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let wav_path = dir.join(format!("slackless-clip-{pid}-{seq}.wav"));
    let out_path = dir.join(format!("slackless-clip-{pid}-{seq}.{out_ext}"));
    std::fs::write(&wav_path, wav).ok()?;
    let status = match std::process::Command::new("/usr/bin/afconvert")
        .args(["-f", file_format, "-d", "aac", "-b", "96000"])
        .arg(&wav_path)
        .arg(&out_path)
        .status()
    {
        Ok(status) => status,
        Err(_) => {
            let _ = std::fs::remove_file(&wav_path);
            let _ = std::fs::remove_file(&out_path);
            return None;
        }
    };
    let _ = std::fs::remove_file(&wav_path);
    if !status.success() {
        let _ = std::fs::remove_file(&out_path);
        return None;
    }
    let bytes = std::fs::read(&out_path).ok();
    let _ = std::fs::remove_file(&out_path);
    bytes.filter(|b| !b.is_empty())
}

/// Fallback looping player backed by `/usr/bin/afplay` when `AVAudioEngine` cannot start.
struct AfplayLoopHandle {
    running: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<crate::audio::ring::WorkerWake>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AfplayLoopHandle {
    fn start(path: &Path, volume: f32) -> Option<Self> {
        if !path.is_file() {
            return None;
        }
        let vol_arg = format!("{volume:.3}");
        // Spawn the first `afplay` process synchronously so launch failures return `None` and
        // callers fall back to the synthesized lounge loop instead of waiting in silence.
        let first_child = std::process::Command::new("/usr/bin/afplay")
            .args(["-v", &vol_arg])
            .arg(path)
            .spawn()
            .ok()?;
        let path = path.to_path_buf();
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let run_flag = Arc::clone(&running);
        let wake = Arc::new(crate::audio::ring::WorkerWake::default());
        let wake_worker = Arc::clone(&wake);
        let worker = match std::thread::Builder::new()
            .name("slackless-afplay-loop".to_owned())
            .spawn(move || {
                use std::sync::atomic::Ordering;
                wake_worker.register();
                let mut next_child = Some(first_child);
                while run_flag.load(Ordering::Relaxed) {
                    let mut child = match next_child.take() {
                        Some(child) => child,
                        None => match std::process::Command::new("/usr/bin/afplay")
                            .args(["-v", &vol_arg])
                            .arg(&path)
                            .spawn()
                        {
                            Ok(child) => child,
                            Err(_) => break,
                        },
                    };
                    while run_flag.load(Ordering::Relaxed) {
                        match child.try_wait() {
                            Ok(Some(_)) => break,
                            Ok(None) => wake_worker
                                .park_while(std::time::Duration::from_millis(80), || {
                                    run_flag.load(Ordering::Relaxed)
                                }),
                            Err(_) => break,
                        }
                    }
                    if !run_flag.load(Ordering::Relaxed) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
                if let Some(mut child) = next_child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }) {
            Ok(worker) => worker,
            Err(_) => {
                // Worker failed to spawn; note `first_child` was moved into the closure and
                // dropped without wait — thread spawn errors are exceptional.
                return None;
            }
        };
        Some(Self {
            running,
            wake,
            worker: Some(worker),
        })
    }
}

impl AudioLoopHandle for AfplayLoopHandle {
    fn stop(&mut self) {
        self.running
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.wake.wake_now();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for AfplayLoopHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_frame(tag: u8) -> VideoFrame {
        VideoFrame::from_bgra(2, 2, vec![tag; 16])
    }

    #[test]
    fn av1_hw_fallback_switches_to_sw_after_eight_consecutive_failures() {
        let mut state: Av1FallbackState<&str, &str> = Av1FallbackState::new(Some("hw"), None);
        let mut sw_created = 0u32;

        // 7 consecutive HW failures keep HW active without initializing SW.
        for _ in 0..7 {
            let out = state.decode_with(
                b"bad",
                |_, _| None,
                || {
                    sw_created += 1;
                    Some("sw")
                },
                |_, _| Some(dummy_frame(2)),
            );
            assert!(out.is_none());
            assert!(state.is_hw_active());
            assert_eq!(sw_created, 0);
        }

        // A single HW success resets the consecutive failure counter.
        let ok = state.decode_with(
            b"good",
            |_, _| Some(dummy_frame(1)),
            || {
                sw_created += 1;
                Some("sw")
            },
            |_, _| Some(dummy_frame(2)),
        );
        assert!(ok.is_some());
        assert_eq!(state.hw_consecutive_failures, 0);
        assert!(state.is_hw_active());

        // Now 7 more failures still stay on HW; 8th failure permanently falls back to SW and decodes!
        for _ in 0..7 {
            assert!(
                state
                    .decode_with(
                        b"bad",
                        |_, _| None,
                        || Some("sw"),
                        |_, _| Some(dummy_frame(2))
                    )
                    .is_none()
            );
            assert!(state.is_hw_active());
        }
        let fallback_frame = state
            .decode_with(
                b"fallback",
                |_, _| None,
                || {
                    sw_created += 1;
                    Some("sw")
                },
                |_, _| Some(dummy_frame(9)),
            )
            .expect("8th failure must switch to SW and decode unit");
        assert!(!state.is_hw_active());
        assert_eq!(sw_created, 1);
        assert_eq!(fallback_frame.into_bgra().unwrap().2[0], 9);

        // Subsequent calls go straight to SW without re-invoking SW factory.
        let next = state
            .decode_with(
                b"next",
                |_, _| unreachable!("HW must no longer be invoked after fallback"),
                || {
                    sw_created += 1;
                    Some("sw")
                },
                |_, _| Some(dummy_frame(7)),
            )
            .expect("SW continues decoding");
        assert_eq!(sw_created, 1);
        assert_eq!(next.into_bgra().unwrap().2[0], 7);
    }

    #[test]
    fn av1_hw_fallback_switches_immediately_on_rejected_sequence_header_keyframe() {
        let mut state: Av1FallbackState<&str, &str> = Av1FallbackState::new(Some("hw"), None);
        let mut sw_created = 0u32;

        // OBU_TEMPORAL_DELIMITER (0x12, 0x00) + OBU_SEQUENCE_HEADER (0x0a, len=2, payload) + OBU_FRAME (0x32, len=1, 0x00)
        let keyframe_unit = [0x12u8, 0x00, 0x0a, 0x02, 0x20, 0x00, 0x32, 0x01, 0x00];
        assert!(av1_unit_has_sequence_header(&keyframe_unit));
        assert!(av1_unit_has_sequence_header(&keyframe_unit[2..]));
        assert!(!av1_unit_has_sequence_header(&[0x32, 0x01, 0x00]));

        // Frame #1: HW rejects keyframe -> immediately falls back to SW on the SAME keyframe!
        let frame = state
            .decode_with(
                &keyframe_unit,
                |_, _| None,
                || {
                    sw_created += 1;
                    Some("sw")
                },
                |_, u| {
                    assert_eq!(u, &keyframe_unit);
                    Some(dummy_frame(42))
                },
            )
            .expect("must decode rejected keyframe on SW without waiting 8 frames");
        assert!(!state.is_hw_active());
        assert_eq!(sw_created, 1);
        assert_eq!(frame.into_bgra().unwrap().2[0], 42);

        // H.264 Annex-B keyframe detector.
        assert!(h264_annex_b_has_sps_and_idr(&[
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88
        ]));
        assert!(!h264_annex_b_has_sps_and_idr(&[0, 0, 0, 1, 0x41, 0x9a]));
        assert!(h264_annex_b_has_sps_and_idr(&[
            0, 0, 1, 0x67, 0, 0, 1, 0, 0, 1, 0x65
        ]));
        assert!(!h264_annex_b_has_sps_and_idr(&[0, 0, 1, 0x67, 0x42]));
        assert!(
            !h264_annex_b_has_sps_and_idr(&[0, 0, 1, 0x65]),
            "an IDR without its SPS is no clean start"
        );
    }

    struct StubCameraHandle {
        stopped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl CameraHandle for StubCameraHandle {
        fn set_blur(&self, _enabled: bool) {}
        fn force_keyframe(&self) {}
        fn set_target_bitrate(&self, _bitrate_bps: u32) {}
    }

    impl Drop for StubCameraHandle {
        fn drop(&mut self) {
            self.stopped
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn sample_camera_config(device_index: Option<usize>) -> CameraConfig {
        CameraConfig {
            device_index,
            max_w: 1280,
            max_h: 720,
            max_fps: 24,
            bitrate_bps: 1_200_000,
            blur_background: true,
        }
    }

    #[test]
    fn resolve_camera_start_config_handles_preferred_fallback_and_empty_devices() {
        let devices = vec![
            CameraDeviceInfo {
                index: 0,
                name: "FaceTime HD Camera".into(),
            },
            CameraDeviceInfo {
                index: 2,
                name: "Studio Display Camera".into(),
            },
        ];

        // Empty list returns an explicit Video error without panicking.
        assert!(matches!(
            resolve_camera_start_config(sample_camera_config(None), &[]),
            Err(HuddleError::Video(_))
        ));

        // Default None picks the first available camera.
        let picked_default =
            resolve_camera_start_config(sample_camera_config(None), &devices).unwrap();
        assert_eq!(picked_default.device_index, Some(0));

        // Preferred camera present in list is preserved.
        let picked_preferred =
            resolve_camera_start_config(sample_camera_config(Some(2)), &devices).unwrap();
        assert_eq!(picked_preferred.device_index, Some(2));

        // Stale/unplugged index falls back to the primary camera.
        let picked_fallback =
            resolve_camera_start_config(sample_camera_config(Some(9)), &devices).unwrap();
        assert_eq!(picked_fallback.device_index, Some(0));
    }

    #[test]
    fn start_camera_with_resolves_device_and_propagates_native_errors_without_fallback() {
        let devices = vec![
            CameraDeviceInfo {
                index: 0,
                name: "Built-in".into(),
            },
            CameraDeviceInfo {
                index: 1,
                name: "Continuity iPhone".into(),
            },
        ];

        // When preferred device is unplugged (index 5), native starter receives fallback index 0.
        let (h264_tx, _h264_rx) = mpsc::unbounded_channel();
        let no_preview: VideoFrameSink = Arc::new(|_| {});
        let seen_idx = Arc::new(std::sync::Mutex::new(None));
        let seen_idx_cb = Arc::clone(&seen_idx);
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped_cb = Arc::clone(&stopped);

        let handle = start_camera_with(
            sample_camera_config(Some(5)),
            h264_tx,
            Arc::clone(&no_preview),
            || devices.clone(),
            move |cfg, _, _| {
                *seen_idx_cb.lock().unwrap() = cfg.device_index;
                Ok(Box::new(StubCameraHandle {
                    stopped: stopped_cb,
                }))
            },
        )
        .expect("start_camera_with should succeed with fallback index");
        assert_eq!(*seen_idx.lock().unwrap(), Some(0));
        drop(handle);
        assert!(stopped.load(std::sync::atomic::Ordering::Relaxed));

        // Empty device list fails before invoking native starter.
        let (h264_tx2, _) = mpsc::unbounded_channel();
        let err = start_camera_with(
            sample_camera_config(None),
            h264_tx2,
            Arc::clone(&no_preview),
            Vec::new,
            |_, _, _| unreachable!("native starter must not run when no cameras exist"),
        )
        .err()
        .expect("empty devices must fail");
        assert!(matches!(err, HuddleError::Video(_)));

        // Native startup error propagates directly (no nokhwa fallback on macOS).
        let (h264_tx3, _) = mpsc::unbounded_channel();
        let native_err = start_camera_with(
            sample_camera_config(Some(1)),
            h264_tx3,
            no_preview,
            || devices,
            |cfg, _, _| {
                assert_eq!(cfg.device_index, Some(1));
                Err(HuddleError::Video("camera permission denied".into()))
            },
        )
        .err()
        .expect("native error must propagate");
        assert!(native_err.to_string().contains("camera permission denied"));
    }

    #[test]
    fn mac_h264_decoder_ignores_pre_keyframe_delta_frames_and_keeps_hw_active() {
        let mut dec = MacH264Decoder::new();
        if dec.vt.is_none() {
            return;
        }
        // Feed 20 non-IDR P-frame Annex-B units before any SPS+PPS+IDR arrives.
        let p_frame = [0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x00, 0x01];
        for _ in 0..20 {
            assert!(dec.decode_unit(&p_frame).is_none());
        }
        assert_eq!(
            dec.backend_name(),
            "H.264 (VideoToolbox HW)",
            "pre-keyframe delta frames must not permanently disable VideoToolbox HW decode"
        );
    }

    #[test]
    fn av1_hw_fallback_ignores_mid_gop_pre_sequence_header_deltas_and_keeps_hw_active() {
        let mut state: Av1FallbackState<&str, &str> = Av1FallbackState::new(Some("hw"), None);
        let mut sw_created = 0u32;

        // 12 delta units with no `OBU_SEQUENCE_HEADER` (exceeding HW_AV1_FAILURE_FALLBACK_THRESHOLD=8).
        let delta_unit = [0x32u8, 0x01, 0x00];
        assert!(!av1_unit_has_sequence_header(&delta_unit));
        for _ in 0..12 {
            let out = state.decode_with(
                &delta_unit,
                |_, _| None,
                || {
                    sw_created += 1;
                    Some("sw")
                },
                |_, _| Some(dummy_frame(99)),
            );
            assert!(out.is_none());
            assert!(
                state.is_hw_active(),
                "mid-GOP delta units before sequence header must not downgrade HW AV1"
            );
            assert_eq!(state.hw_consecutive_failures, 0);
            assert_eq!(sw_created, 0);
        }

        // First keyframe carrying `OBU_SEQUENCE_HEADER` succeeds on HW without ever initializing SW.
        let keyframe_unit = [0x12u8, 0x00, 0x0a, 0x02, 0x20, 0x00, 0x32, 0x01, 0x00];
        assert!(av1_unit_has_sequence_header(&keyframe_unit));
        let frame = state
            .decode_with(
                &keyframe_unit,
                |_, _| Some(dummy_frame(77)),
                || {
                    sw_created += 1;
                    Some("sw")
                },
                |_, _| unreachable!("SW decoder must never be called when HW decodes keyframe"),
            )
            .expect("HW decoder must decode arriving keyframe");
        assert!(state.is_hw_active());
        assert!(state.seen_sequence_header);
        assert_eq!(sw_created, 0);
        assert!(state.sw.is_none());
        assert_eq!(frame.into_bgra().expect("bgra frame").2[0], 77);
    }
}
