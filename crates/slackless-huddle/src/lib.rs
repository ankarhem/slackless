//! Native Amazon Chime SDK (`free_willy`) signaling, WebRTC DTLS-SRTP media, pure-Rust audio
//! processing (`cpal` + `opus` + `sonora` AEC3/NS/AGC), H.264 camera video (`AVFoundation` on
//! macOS; `nokhwa` + `openh264` on Linux/Windows), screen sharing (`ScreenCaptureKit` / `xcap` +
//! `openh264`), and Chime `DATA_MESSAGE` extras for Slack Huddles.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod audio;
pub mod av1;
pub mod backend;
pub mod clips;
pub mod content_share;
pub mod flight_recorder;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod metrics;
pub mod onnx_runtime;
pub mod pdf;
pub mod peer_message;
pub mod rtc;
pub mod screen;
pub mod session;
pub mod signaling;
pub mod transcribe;
pub mod video;
pub mod video_player;

/// Generated prost types for Amazon Chime SDK signaling frames (`proto/SignalingProtocol.proto`).
pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/chime.signal.rs"));
}

/// Generated prost types for official Slack Huddle `PeerMessage` frames (`proto/PeerMessage.proto`).
pub mod peer_proto {
    include!(concat!(env!("OUT_DIR"), "/slack.huddle.peer.rs"));
}

use slackless_types::{ChannelId, Ts, UserId};
use thiserror::Error;
use tokio::sync::mpsc;

use backend::platform_backend;
use metrics::HuddlePerfSnapshot;

pub use audio::{
    AudioDeviceInfo, AudioDevices, HuddleChime, MicLevelProbe, list_audio_devices,
    play_huddle_chime, play_speaker_test_tone,
};
pub use backend::{ensure_microphone_answered, ensure_microphone_granted};
pub use clips::{
    AudioClipRecorder, ClipVideoSource, MAX_CLIP_DURATION_MS, VideoClipRecorder, finish_audio_clip,
};
pub use content_share::system_audio_source_label;
pub use flight_recorder::{default_trace_path, last_huddle_trace_jsonl};
#[cfg(target_os = "macos")]
pub use macos::MacVideoSurface;
pub use pdf::{
    PdfDoc, PdfPageText, PdfTextChar, RenderedPdfBgra, RenderedPdfPage, pdf_page_count,
    render_pdf_page_bgra, render_pdf_page_png,
};
pub use screen::{ScreenSource, capture_screen_thumbnails, list_screen_sources};
pub use session::spawn_huddle_session;
pub use signaling::install_default_crypto_provider;
pub use transcribe::{
    ProviderSetupStatus, TranscriptionProvider, delete_provider_model, detect_provider_setup,
    download_provider_model, resolve_local_file_provider, transcribe_media_file,
    transcribe_media_file_timed,
};
pub use video::{
    CameraDeviceInfo, CameraPreviewProbe, VideoFrame, VideoFrameData, VideoTileKey, list_cameras,
};
pub use video_player::NativeVideoPlayer;

/// Returns `true` if OS screen recording permission is granted (always `true` on non-macOS).
pub fn has_screen_capture_permission() -> bool {
    platform_backend().has_screen_capture_permission()
}

/// Prompts for OS screen recording permission on macOS (registers the app in System Settings).
pub fn request_screen_capture_permission() -> bool {
    platform_backend().request_screen_capture_permission()
}

/// Opens OS Screen Recording privacy settings on macOS (no-op on other platforms).
pub fn open_screen_capture_settings() {
    platform_backend().open_screen_capture_settings();
}

/// Errors returned by the native huddle engine.
#[derive(Debug, Error)]
pub enum HuddleError {
    #[error("signaling connection failed: {0}")]
    Signaling(String),
    #[error("chime protocol error ({status}): {description}")]
    Protocol { status: u32, description: String },
    #[error("webrtc error: {0}")]
    WebRtc(String),
    #[error("UDP media appears blocked on this network (ICE failed) — try Open in browser")]
    UdpBlocked,
    #[error("audio device error: {0}")]
    Audio(String),
    #[error("video/capture error: {0}")]
    Video(String),
    #[error("codec error: {0}")]
    Codec(String),
    #[error("unsupported on this platform: {0}")]
    Unsupported(String),
}

pub type Result<T, E = HuddleError> = std::result::Result<T, E>;

/// Credentials handed out by Slack's `rooms.join` (`call.free_willy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HuddleCredentials {
    pub channel: ChannelId,
    pub call_id: String,
    pub meeting_id: String,
    pub attendee_id: String,
    pub external_user_id: String,
    pub join_token: String,
    pub signaling_url: String,
    pub audio_host_url: String,
    pub turn_control_url: String,
    pub thread_root_ts: Option<Ts>,
    pub canvas_file_id: Option<String>,
    pub huddle_link: Option<String>,
}

/// User-selected audio & video settings for joining or running a huddle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HuddleAudioConfig {
    pub muted: bool,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub camera_device: Option<usize>,
    pub blur_background: bool,
    pub aec: bool,
    pub ns: bool,
    pub agc: bool,
    /// Opt-in huddle transcription provider (`SlackBuiltIn` default, `ParakeetV3`, or `WhisperTurbo`).
    pub transcription_provider: TranscriptionProvider,
    /// Optional explicit path for the huddle flight-recorder trace (`huddle-last.jsonl`).
    /// When `None`, live runs use [`default_trace_path()`]. Tests that spawn sessions must set
    /// this to a temporary path so they never overwrite the user's real log directory.
    pub trace_path: Option<std::path::PathBuf>,
}

impl Default for HuddleAudioConfig {
    fn default() -> Self {
        Self {
            muted: false,
            input_device: None,
            output_device: None,
            camera_device: None,
            blur_background: false,
            aec: true,
            ns: true,
            agc: true,
            transcription_provider: TranscriptionProvider::SlackBuiltIn,
            trace_path: None,
        }
    }
}

/// Lifecycle phase of the active native huddle session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HuddlePhase {
    #[default]
    Idle,
    Joining,
    Connecting,
    Connected,
    Reconnecting,
    Leaving,
    Failed,
}

/// Immutable snapshot of the active huddle session forwarded to UI / CLI subscribers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HuddleSessionSnapshot {
    pub phase: HuddlePhase,
    pub channel: ChannelId,
    pub call_id: String,
    pub attendee_id: String,
    pub muted: bool,
    pub video: bool,
    pub blur_background: bool,
    pub audio_only: bool,
    pub sharing: bool,
    pub share_source_id: Option<String>,
    pub screen_audio_device: Option<String>,
    pub hand_raised: bool,
    pub sticky_emoji: Option<String>,
    pub captions_enabled: bool,
    pub topic: Option<String>,
    pub background_id: Option<String>,
    pub jukebox_song: Option<String>,
    pub started_at_secs: u64,
    pub thread_root_ts: Option<Ts>,
    pub canvas_file_id: Option<String>,
    pub huddle_link: Option<String>,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub aec: bool,
    pub ns: bool,
    pub agc: bool,
    pub active_video_codec: Option<String>,
    pub error: Option<String>,
    pub udp_blocked: bool,
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub pongs_sent: u32,
    pub perf: HuddlePerfSnapshot,
}

/// Live speaking / audio-level update pushed at ~10 Hz while connected.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HuddleAudioLevels {
    /// Local microphone RMS level in `0.0..=1.0` (`0.0` while muted).
    pub local_rms: f32,
    /// Remote active speakers sorted loudest first (`(user_id, normalized_level)`).
    pub active_speakers: Vec<(UserId, f32)>,
    /// Remote peers reported muted by the Chime SFU.
    pub muted_peers: Vec<UserId>,
}

/// Reaction kind matching Slack's `PeerMessage.Reacji.Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HuddleReactionKind {
    #[default]
    Standard,
    Effect,
    Gif,
}

/// Normalized cubic Bezier segment (`0.0..=1.0` screen-share coordinates) matching Slack's
/// `PeerMessage.Segment` for drawing on shared screens (`F-COLLAB-025`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct HuddleDrawSegment {
    pub a: [f64; 2],
    pub b: [f64; 2],
    pub c: [f64; 2],
    pub d: [f64; 2],
}

/// Screen-share drawing / live cursor message matching Slack's `PeerMessage.Draw`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HuddleDrawMessage {
    New {
        item_id: String,
        segment: HuddleDrawSegment,
    },
    Edit {
        item_id: String,
        segment: HuddleDrawSegment,
    },
    End {
        item_id: String,
    },
    ChangeHue {
        item_id: String,
        hue: i32,
    },
    Position {
        item_id: String,
        x: f64,
        y: f64,
    },
}

/// Interactive Chime `DATA_MESSAGE` event (`PeerMessage` on `"data-channel"` and AWS Transcribe
/// `SdkTranscriptFrame` on `"aws:chime:transcription"`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HuddleDataEvent {
    Reaction {
        user: UserId,
        emoji: String,
        kind: HuddleReactionKind,
        emoji_url: Option<String>,
        at_ms: u64,
    },
    HandRaise {
        user: UserId,
        raised: bool,
    },
    StickyEmoji {
        user: UserId,
        emoji: Option<String>,
    },
    Topic {
        user: UserId,
        topic: String,
    },
    Caption {
        user: UserId,
        text: String,
        is_partial: bool,
        at_ms: u64,
        /// Optional normalized language tag (`"en"`, `"sv"`, etc.) from AWS Transcribe or local STT.
        lang: Option<String>,
    },
    Draw {
        user: UserId,
        message: HuddleDrawMessage,
        at_ms: u64,
    },
    Jukebox {
        user: UserId,
        song_key: Option<String>,
    },
    MutedByPeer {
        actor: UserId,
    },
}

/// Events emitted by a running huddle session back to `slackless-core`.
#[derive(Debug, Clone, PartialEq)]
pub enum HuddleUpdate {
    State(Box<HuddleSessionSnapshot>),
    AudioLevels(HuddleAudioLevels),
    VideoFrame {
        tile: VideoTileKey,
        frame: VideoFrame,
    },
    VideoTileClosed(VideoTileKey),
    DataEvent(HuddleDataEvent),
}

/// Live control commands accepted by an active huddle session.
#[derive(Debug, Clone)]
pub enum HuddleControl {
    SetMuted(bool),
    SetAudioDevices {
        input: Option<String>,
        output: Option<String>,
    },
    SetAudioProcessing {
        aec: bool,
        ns: bool,
        agc: bool,
    },
    SetCamera {
        enabled: bool,
        device_index: Option<usize>,
        blur: bool,
    },
    SetBlurBackground(bool),
    SetScreenShare {
        source_id: Option<String>,
        share_audio: bool,
    },
    SendReaction {
        emoji: String,
        kind: HuddleReactionKind,
        emoji_url: Option<String>,
    },
    SetHandRaised(bool),
    SetStickyEmoji(Option<String>),
    SendDraw(HuddleDrawMessage),
    SetJukebox(Option<String>),
    MutePeer(String),
    SetTopic(String),
    SetBackground(Option<String>),
    SetCaptionsEnabled(bool),
    /// Pause all remote video subscriptions & local camera for low-bandwidth audio-only mode (`F-COLLAB-075`).
    SetAudioOnly(bool),
    Leave,
}

/// Handle to a running huddle session inside the tokio runtime. Dropping it initiates a clean
/// Chime `LEAVE` teardown.
pub struct HuddleHandle {
    tx: mpsc::UnboundedSender<HuddleControl>,
    finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    done: std::sync::Arc<tokio::sync::Notify>,
}

impl HuddleHandle {
    pub(crate) fn new(
        tx: mpsc::UnboundedSender<HuddleControl>,
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
        done: std::sync::Arc<tokio::sync::Notify>,
    ) -> Self {
        Self { tx, finished, done }
    }

    pub fn send(&self, control: HuddleControl) {
        let _ = self.tx.send(control);
    }

    pub fn leave(&self) {
        let _ = self.tx.send(HuddleControl::Leave);
    }

    /// Initiate a clean Chime `LEAVE` teardown and wait up to `timeout` for the session task
    /// (including any active `#content` screen-share session) to finish flushing and disconnect.
    pub async fn leave_and_wait(&self, timeout: std::time::Duration) {
        let _ = self.tx.send(HuddleControl::Leave);
        if self.finished.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let notified = self.done.notified();
        tokio::pin!(notified);
        // Register the waiter BEFORE re-checking `finished` so a concurrent `notify_waiters()`
        // from `SessionDoneGuard::drop` can never be missed.
        notified.as_mut().enable();
        if self.finished.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
    }
}

impl Drop for HuddleHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(HuddleControl::Leave);
    }
}

#[cfg(test)]
mod handle_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn huddle_handle_leave_and_wait_wakes_immediately_and_drop_sends_leave() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::new(tokio::sync::Notify::new());
        let handle = HuddleHandle::new(tx, Arc::clone(&finished), Arc::clone(&done));

        let fin_bg = Arc::clone(&finished);
        let done_bg = Arc::clone(&done);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            fin_bg.store(true, Ordering::Release);
            done_bg.notify_waiters();
        });

        let started = std::time::Instant::now();
        handle.leave_and_wait(Duration::from_secs(5)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "leave_and_wait must wake promptly on notify_waiters"
        );
        assert!(matches!(rx.try_recv(), Ok(HuddleControl::Leave)));

        // Already-finished handle returns immediately without waiting for timeout.
        let started2 = std::time::Instant::now();
        handle.leave_and_wait(Duration::from_secs(5)).await;
        assert!(started2.elapsed() < Duration::from_millis(200));
        assert!(matches!(rx.try_recv(), Ok(HuddleControl::Leave)));

        // Dropping the handle also dispatches `HuddleControl::Leave`.
        drop(handle);
        assert!(matches!(rx.try_recv(), Ok(HuddleControl::Leave)));
    }
}
