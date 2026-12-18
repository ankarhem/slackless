//! Opt-in local multilingual (English + Swedish code-switching) huddle transcription engines:
//!
//! - [`TranscriptionProvider::SlackBuiltIn`]: default (0 MB disk, 0 extra RAM); archives Slack's
//!   AWS Transcribe `SdkTranscriptFrame` captions when captions are enabled.
//! - [`TranscriptionProvider::ParakeetV3`]: in-process ONNX Runtime (`transcribe-rs`, runtime
//!   library loaded on demand by [`crate::onnx_runtime`]) running NVIDIA Parakeet TDT 0.6B v3 INT8
//!   (~640 MB opt-in download; 25 European languages including English & Swedish; loaded only
//!   during active huddles -> 0 MB RAM idle).
//! - [`TranscriptionProvider::WhisperTurbo`]: on-demand local `whisper-server` (or `whisper-cli`
//!   fallback) running OpenAI Whisper Large v3 Turbo `q5_0` (~574 MB opt-in download; EN + SV
//!   code-switching with `-l auto`; server stays hot during active huddles and exits on hangup).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use slackless_types::{TranscriptCue, UserId};
use tokio::sync::mpsc as tokio_mpsc;
use transcribe_rs::onnx::Quantization;
use transcribe_rs::onnx::parakeet::{ParakeetModel, ParakeetParams, TimestampGranularity};

use crate::audio::{FRAME_20MS, RateConverter, SAMPLE_RATE, compute_rms_mono};
use crate::{HuddleDataEvent, HuddleUpdate, onnx_runtime};

/// Multilingual Whisper prompt priming both English and Swedish (plus common tech/code-switching).
const BILINGUAL_WHISPER_PROMPT: &str =
    "Bilingual English and Svenska (Swedish) workplace conversation.";

const PARAKEET_V3_BASE_URL: &str =
    "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main";
const PARAKEET_V3_FILES: &[&str] = &[
    "config.json",
    "vocab.txt",
    "nemo128.onnx",
    "decoder_joint-model.int8.onnx",
    "encoder-model.int8.onnx",
];

const WHISPER_TURBO_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin";
const WHISPER_TURBO_FILENAME: &str = "ggml-large-v3-turbo-q5_0.bin";
/// Largest model file accepted; the biggest (Parakeet's encoder, Whisper Turbo) are ~600 MB.
const MAX_MODEL_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Selectable transcription provider for huddles (opt-in local models; default is Slack built-in).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TranscriptionProvider {
    /// Slack's built-in AWS Transcribe captions (0 MB on disk).
    #[default]
    SlackBuiltIn,
    /// Local in-process NVIDIA Parakeet TDT 0.6B v3 INT8 (~640 MB; EN + SV + 23 EU languages).
    ParakeetV3,
    /// Local Whisper Large v3 Turbo q5_0 (~574 MB; EN + SV code-switching via `whisper-server`).
    WhisperTurbo,
}

impl TranscriptionProvider {
    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::ParakeetV3,
            2 => Self::WhisperTurbo,
            _ => Self::SlackBuiltIn,
        }
    }

    #[cfg(test)]
    pub const fn to_index(self) -> usize {
        match self {
            Self::SlackBuiltIn => 0,
            Self::ParakeetV3 => 1,
            Self::WhisperTurbo => 2,
        }
    }

    pub const fn is_local(self) -> bool {
        !matches!(self, Self::SlackBuiltIn)
    }

    pub const fn source_tag(self) -> &'static str {
        match self {
            Self::SlackBuiltIn => "chime",
            Self::ParakeetV3 => "parakeet-v3",
            Self::WhisperTurbo => "whisper-turbo",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::SlackBuiltIn => "Slack built-in (AWS Transcribe)",
            Self::ParakeetV3 => "Parakeet TDT 0.6B v3",
            Self::WhisperTurbo => "Whisper Large v3 Turbo",
        }
    }
}

/// Setup & disk status for one [`TranscriptionProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSetupStatus {
    pub provider: TranscriptionProvider,
    pub model_ready: bool,
    pub binary_ready: bool,
    pub model_path: PathBuf,
    pub disk_bytes: u64,
    pub download_size_hint: &'static str,
    pub binary_path: Option<PathBuf>,
}

impl ProviderSetupStatus {
    pub fn is_ready(&self) -> bool {
        self.model_ready && self.binary_ready
    }
}

/// Incremental download progress emitted by [`download_provider_model`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDownloadProgress {
    pub file_name: String,
    pub file_index: usize,
    pub file_count: usize,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

pub(crate) fn data_root_dir() -> PathBuf {
    slackless_paths::huddle_data_dir()
}

/// Directory storing the opt-in Parakeet TDT 0.6B v3 INT8 ONNX files (~640 MB when downloaded).
pub fn default_parakeet_model_dir() -> PathBuf {
    data_root_dir()
        .join("models")
        .join("parakeet-tdt-0.6b-v3-int8")
}

/// Directory storing optional GGML multilingual Whisper models (~574 MB when downloaded).
pub fn default_whisper_model_dir() -> PathBuf {
    data_root_dir().join("whisper")
}

fn dir_disk_bytes(path: &Path) -> u64 {
    if path.is_file() {
        return path.metadata().map_or(0, |m| m.len());
    }
    std::fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn parakeet_files_present(dir: &Path) -> bool {
    const REQUIRED: &[&str] = &[
        "encoder-model.int8.onnx",
        "decoder_joint-model.int8.onnx",
        "nemo128.onnx",
        "vocab.txt",
    ];
    REQUIRED.iter().all(|f| dir.join(f).is_file())
}

/// Inspect whether `provider` is ready to run locally (model files + optional external binary).
pub fn detect_provider_setup(provider: TranscriptionProvider) -> ProviderSetupStatus {
    match provider {
        TranscriptionProvider::SlackBuiltIn => ProviderSetupStatus {
            provider,
            model_ready: true,
            binary_ready: true,
            model_path: PathBuf::new(),
            disk_bytes: 0,
            download_size_hint: "0 MB",
            binary_path: None,
        },
        TranscriptionProvider::ParakeetV3 => {
            let dir = std::env::var("SLACKLESS_PARAKEET_DIR")
                .ok()
                .map(|s| PathBuf::from(s.trim()))
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(default_parakeet_model_dir);
            let ready = parakeet_files_present(&dir);
            // Runs in-process; its only binary is the ONNX Runtime library loaded on demand.
            let binary_path = onnx_runtime::locate().ok();
            ProviderSetupStatus {
                provider,
                model_ready: ready,
                binary_ready: binary_path.is_some(),
                disk_bytes: dir_disk_bytes(&dir),
                model_path: dir,
                download_size_hint: "~640 MB",
                binary_path,
            }
        }
        TranscriptionProvider::WhisperTurbo => {
            let dir = default_whisper_model_dir();
            let model = find_whisper_model(None, &dir);
            let server = find_whisper_binary(&["whisper-server"]);
            let cli = find_whisper_binary(&["whisper-cli", "whisper-cpp"]);
            let binary_path = server.or(cli);
            let disk_bytes = model
                .as_deref()
                .map_or_else(|| dir_disk_bytes(&dir), dir_disk_bytes);
            ProviderSetupStatus {
                provider,
                model_ready: model.is_some(),
                binary_ready: binary_path.is_some(),
                model_path: model.unwrap_or_else(|| dir.join(WHISPER_TURBO_FILENAME)),
                disk_bytes,
                download_size_hint: "~574 MB",
                binary_path,
            }
        }
    }
}

fn match_whisper_bin_override(path: &Path, names: &[&str]) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    let file_name = path.file_name()?.to_str()?;
    let stem = match file_name.rfind('.') {
        Some(dot) if file_name[dot..].eq_ignore_ascii_case(".exe") => &file_name[..dot],
        _ => file_name,
    };
    names
        .iter()
        .any(|expected| stem.eq_ignore_ascii_case(expected))
        .then(|| path.to_path_buf())
}

fn find_whisper_binary(names: &[&str]) -> Option<PathBuf> {
    if let Ok(env_bin) = std::env::var("SLACKLESS_WHISPER_BIN") {
        let pb = PathBuf::from(env_bin.trim());
        if let Some(matched) = match_whisper_bin_override(&pb, names) {
            return Some(matched);
        }
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        for name in names {
            let pb = PathBuf::from(dir).join(name);
            if pb.is_file() {
                return Some(pb);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let cand = dir.join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn find_whisper_model(custom_model: Option<&str>, default_dir: &Path) -> Option<PathBuf> {
    if let Some(p) = custom_model.map(str::trim).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(env_model) = std::env::var("SLACKLESS_WHISPER_MODEL") {
        let pb = PathBuf::from(env_model.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    const PREFERRED: &[&str] = &[
        "ggml-large-v3-turbo-q5_0.bin",
        "ggml-large-v3-turbo.bin",
        "ggml-medium-q5_0.bin",
        "ggml-medium.bin",
        "ggml-small-q5_1.bin",
        "ggml-small.bin",
        "ggml-base-q5_1.bin",
        "ggml-base.bin",
        "ggml-tiny.bin",
    ];
    for name in PREFERRED {
        let cand = default_dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    if let Ok(entries) = std::fs::read_dir(default_dir) {
        let mut bins: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("bin")
                    && !p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains(".en."))
            })
            .collect();
        bins.sort();
        if let Some(first) = bins.into_iter().next() {
            return Some(first);
        }
    }
    None
}

/// Return a shared Tokio handle for blocking HTTP helpers without spawning nested runtimes per
/// call. Reuses the ambient multi-thread Tokio runtime when present; otherwise lazily initializes
/// one shared lightweight background runtime for the lifetime of the process.
fn shared_http_runtime_handle() -> tokio::runtime::Handle {
    static SHARED_HTTP_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = SHARED_HTTP_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("slackless-huddle-http")
            .enable_all()
            .build()
            .expect("failed to initialize shared huddle HTTP runtime")
    });
    rt.handle().clone()
}

/// Execute an async HTTP future from a synchronous context without creating a fresh Tokio runtime.
pub(crate) fn block_on_http<F>(fut: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current()
        && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
    {
        return tokio::task::block_in_place(|| handle.block_on(fut));
    }
    // Outside Tokio (e.g. dedicated OS worker thread) or on a `current_thread` runtime where
    // `block_in_place` is forbidden: drive on the single shared background HTTP runtime.
    let handle = shared_http_runtime_handle();
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| s.spawn(|| handle.block_on(fut)).join())
            .expect("http helper thread panicked")
    } else {
        handle.block_on(fut)
    }
}

/// Download the opt-in local model weights for `provider` atomically (`.part` -> rename) with
/// incremental progress updates. Blocking helper — call on a background executor/thread.
pub fn download_provider_model(
    provider: TranscriptionProvider,
    on_progress: impl Fn(ModelDownloadProgress) + Send + Sync + 'static,
) -> std::result::Result<PathBuf, String> {
    if !provider.is_local() {
        return Err("Slack built-in captions do not require a model download.".to_owned());
    }
    block_on_http(download_provider_model_async(provider, on_progress))
}

async fn download_provider_model_async(
    provider: TranscriptionProvider,
    on_progress: impl Fn(ModelDownloadProgress) + Send + Sync + 'static,
) -> std::result::Result<PathBuf, String> {
    crate::signaling::install_default_crypto_provider();
    let client = reqwest::Client::builder()
        .user_agent("slackless/1.0")
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let assets = slackless_api::AssetClient::with_http_client(client);

    let (dest_dir, files): (PathBuf, Vec<(String, String)>) = match provider {
        TranscriptionProvider::SlackBuiltIn => return Ok(PathBuf::new()),
        TranscriptionProvider::ParakeetV3 => {
            let dir = default_parakeet_model_dir();
            let list = PARAKEET_V3_FILES
                .iter()
                .map(|name| (format!("{PARAKEET_V3_BASE_URL}/{name}"), (*name).to_owned()))
                .collect();
            (dir, list)
        }
        TranscriptionProvider::WhisperTurbo => {
            let dir = default_whisper_model_dir();
            (
                dir,
                vec![(
                    WHISPER_TURBO_URL.to_owned(),
                    WHISPER_TURBO_FILENAME.to_owned(),
                )],
            )
        }
    };

    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("failed to create {}: {e}", dest_dir.display()))?;

    let file_count = files.len();
    for (idx, (url, name)) in files.into_iter().enumerate() {
        let progress = |downloaded_bytes, total_bytes| {
            on_progress(ModelDownloadProgress {
                file_name: name.clone(),
                file_index: idx + 1,
                file_count,
                downloaded_bytes,
                total_bytes,
            });
        };
        let final_path = dest_dir.join(&name);
        if final_path.is_file() && final_path.metadata().is_ok_and(|m| m.len() > 0) {
            let len = final_path.metadata().map_or(0, |m| m.len());
            progress(len, Some(len));
            continue;
        }
        let downloaded = assets
            .download_to_path(&url, &final_path, MAX_MODEL_FILE_BYTES, &progress)
            .await
            .map_err(|e| format!("download failed for {name}: {e}"))?;
        progress(downloaded, Some(downloaded));
    }

    Ok(dest_dir)
}

/// Remove locally downloaded model weights for `provider` and return reclaimed bytes.
pub fn delete_provider_model(provider: TranscriptionProvider) -> std::result::Result<u64, String> {
    let status = detect_provider_setup(provider);
    let reclaimed = status.disk_bytes;
    match provider {
        TranscriptionProvider::SlackBuiltIn => Ok(0),
        TranscriptionProvider::ParakeetV3 => {
            if status.model_path.exists() {
                std::fs::remove_dir_all(&status.model_path).map_err(|e| {
                    format!("failed to remove {}: {e}", status.model_path.display())
                })?;
            }
            Ok(reclaimed)
        }
        TranscriptionProvider::WhisperTurbo => {
            let dir = default_whisper_model_dir();
            if status.model_path.is_file() {
                std::fs::remove_file(&status.model_path).map_err(|e| {
                    format!("failed to remove {}: {e}", status.model_path.display())
                })?;
            } else if dir.exists() {
                std::fs::remove_dir_all(&dir)
                    .map_err(|e| format!("failed to remove {}: {e}", dir.display()))?;
            }
            Ok(reclaimed)
        }
    }
}

/// Fast zero-dependency spoken language classifier distinguishing Swedish (`"sv"`) vs English
/// (`"en"`) for captions that do not carry an explicit BCP-47 language tag. Handles Swedish
/// diacritics (`å`, `ä`, `ö`) and high-frequency stop words cleanly.
pub fn detect_spoken_lang(text: &str) -> Option<&'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    const SV_WORDS: &[&str] = &[
        "och", "att", "det", "som", "för", "med", "inte", "jag", "har", "kan", "ska", "vi", "är",
        "på", "av", "ett", "den", "till", "om", "men", "från", "eller", "också", "bara", "hur",
        "var", "när", "hej", "tack", "bra", "precis", "kanske", "tycker", "behöver", "möte",
        "kolla", "tänker", "skulle", "blir", "göra", "tror", "alltså", "liksom",
    ];
    const EN_WORDS: &[&str] = &[
        "the", "and", "that", "this", "with", "have", "from", "they", "what", "when", "where",
        "which", "their", "would", "could", "should", "about", "there", "because", "think",
        "going", "really", "actually", "please", "thanks", "hello", "looks", "sounds", "need",
        "just", "like", "know", "make", "good", "right", "here", "yeah", "sure",
    ];

    let mut sv_score: i32 = 0;
    let mut en_score: i32 = 0;

    let has_sv_diacritics = trimmed
        .chars()
        .any(|c| matches!(c, 'å' | 'ä' | 'ö' | 'Å' | 'Ä' | 'Ö'));
    if has_sv_diacritics {
        sv_score += 3;
    }

    for raw in trimmed.split(|c: char| !c.is_alphabetic()) {
        if raw.is_empty() {
            continue;
        }
        let w = raw.to_lowercase();
        if SV_WORDS.contains(&w.as_str()) {
            sv_score += 2;
        }
        if EN_WORDS.contains(&w.as_str()) {
            en_score += 2;
        }
    }

    if sv_score == 0 && en_score == 0 {
        None
    } else if sv_score > en_score {
        Some("sv")
    } else if en_score > sv_score {
        Some("en")
    } else if has_sv_diacritics {
        Some("sv")
    } else {
        Some("en")
    }
}

/// Normalize a BCP-47 language string (`"sv-SE"`, `"en-US"`, `"SV"`) to a lowercase 2-letter
/// prefix (`"sv"`, `"en"`) when present.
pub fn normalize_lang_tag(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("auto") {
        return None;
    }
    let primary = s.split(['-', '_']).next().unwrap_or(s);
    let norm = primary.to_ascii_lowercase();
    (!norm.is_empty()).then_some(norm)
}

/// Pure-Rust energy-based VAD utterance segmenter converting 48 kHz mono `f32` PCM into
/// anti-aliased 16 kHz mono `f32` utterance buffers suitable for per-utterance multilingual
/// inference (Parakeet v3 & Whisper Turbo).
///
/// Uses the same band-limited overlap-add FFT [`RateConverter`] as offline clip decoding, a
/// 300 ms pre-roll ring buffer to preserve word-initial consonants, dual-threshold hysteresis to
/// keep quiet syllables intact, and an adaptive trailing silence window so natural mid-sentence
/// pauses don't fragment utterances into short low-context chunks.
pub struct VadSegmenter {
    resampler: Option<RateConverter>,
    scratch_16k: Vec<f32>,
    pre_roll: VecDeque<f32>,
    buf_16k: Vec<f32>,
    in_speech: bool,
    speech_samples: usize,
    silence_samples: usize,
}

const TARGET_RATE: usize = 16_000;
const PRE_ROLL_SAMPLES: usize = TARGET_RATE * 300 / 1000; // 300 ms lead-in ring buffer
const MIN_SPEECH_SAMPLES: usize = TARGET_RATE * 400 / 1000; // 400 ms minimum voiced speech
const TRAILING_SILENCE_SHORT_SAMPLES: usize = TARGET_RATE; // 1000 ms pause window for short/mid turns
const TRAILING_SILENCE_LONG_SAMPLES: usize = TARGET_RATE * 650 / 1000; // 650 ms pause window once >= 8s
const LONG_UTTERANCE_THRESHOLD_SAMPLES: usize = TARGET_RATE * 8; // 8 s before tightening silence window
const TRAILING_SILENCE_PAD_SAMPLES: usize = TARGET_RATE * 300 / 1000; // keep 300 ms trailing pad
const MAX_UTTERANCE_SAMPLES: usize = TARGET_RATE * 15; // 15 s hard cap
const SPEECH_START_RMS: f32 = 0.015; // onset threshold (~-36 dBFS)
const SPEECH_HOLD_RMS: f32 = 0.008; // hysteresis hold threshold (~-42 dBFS)
const SPEAKER_HANDOFF_DEBOUNCE_SAMPLES: usize = SAMPLE_RATE as usize * 300 / 1000; // 300 ms

impl Default for VadSegmenter {
    fn default() -> Self {
        Self::new()
    }
}

impl VadSegmenter {
    pub fn new() -> Self {
        let resampler = RateConverter::new(SAMPLE_RATE, TARGET_RATE as u32, FRAME_20MS).ok();
        Self {
            resampler,
            scratch_16k: Vec::with_capacity(TARGET_RATE / 25),
            pre_roll: VecDeque::with_capacity(PRE_ROLL_SAMPLES),
            buf_16k: Vec::with_capacity(TARGET_RATE * 4),
            in_speech: false,
            speech_samples: 0,
            silence_samples: 0,
        }
    }

    fn resample_48k_to_16k(&mut self, pcm_48k: &[f32]) {
        self.scratch_16k.clear();
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.process(pcm_48k, &mut self.scratch_16k);
        } else {
            for chunk in pcm_48k.as_chunks::<3>().0 {
                self.scratch_16k
                    .push((chunk[0] + chunk[1] + chunk[2]) * (1.0 / 3.0));
            }
        }
        for s in &mut self.scratch_16k {
            *s = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
    }

    fn push_pre_roll(&mut self, samples: &[f32]) {
        if samples.len() >= PRE_ROLL_SAMPLES {
            self.pre_roll.clear();
            self.pre_roll
                .extend(&samples[samples.len() - PRE_ROLL_SAMPLES..]);
            return;
        }
        let excess = (self.pre_roll.len() + samples.len()).saturating_sub(PRE_ROLL_SAMPLES);
        if excess > 0 {
            let drop_n = excess.min(self.pre_roll.len());
            self.pre_roll.drain(..drop_n);
        }
        self.pre_roll.extend(samples.iter().copied());
    }

    /// Feed a 48 kHz mono `f32` frame; returns `Some(samples_16k)` when a complete utterance ends.
    pub fn push_48k(&mut self, pcm_48k: &[f32]) -> Option<Vec<f32>> {
        if pcm_48k.is_empty() {
            return None;
        }
        self.resample_48k_to_16k(pcm_48k);
        if self.scratch_16k.is_empty() {
            return None;
        }

        let rms = compute_rms_mono(&self.scratch_16k);
        let threshold = if self.in_speech {
            SPEECH_HOLD_RMS
        } else {
            SPEECH_START_RMS
        };
        let voiced = rms >= threshold;

        if !self.in_speech && !voiced {
            // Keep pre-roll continuously topped up during silence so word-initial unvoiced
            // consonants and quiet starts are preserved once speech crosses `SPEECH_START_RMS`.
            let scratch = std::mem::take(&mut self.scratch_16k);
            self.push_pre_roll(&scratch);
            self.scratch_16k = scratch;
            return None;
        }

        if !self.in_speech {
            self.in_speech = true;
            self.buf_16k.extend(self.pre_roll.drain(..));
        }

        let added = self.scratch_16k.len();
        self.buf_16k.extend_from_slice(&self.scratch_16k);

        if voiced {
            self.speech_samples += added;
            self.silence_samples = 0;
        } else {
            self.silence_samples += added;
        }

        let silence_limit = if self.buf_16k.len() >= LONG_UTTERANCE_THRESHOLD_SAMPLES {
            TRAILING_SILENCE_LONG_SAMPLES
        } else {
            TRAILING_SILENCE_SHORT_SAMPLES
        };
        let should_flush = (self.in_speech && self.silence_samples >= silence_limit)
            || self.buf_16k.len() >= MAX_UTTERANCE_SAMPLES;

        if should_flush {
            return self.flush_inner(false);
        }
        None
    }

    pub fn is_in_speech(&self) -> bool {
        self.in_speech
    }

    /// Force-flush any buffered speech (e.g. when muting or leaving a huddle).
    pub fn flush(&mut self) -> Option<Vec<f32>> {
        self.flush_inner(true)
    }

    /// Split an in-progress utterance at a confirmed remote speaker handoff so the previous
    /// speaker's audio is emitted up to `split_idx_16k` while the new speaker's debounced
    /// onset remains buffered cleanly for the next utterance.
    fn split_handoff(&mut self, split_idx_16k: usize, speech_at_start: usize) -> Option<Vec<f32>> {
        let idx = split_idx_16k.min(self.buf_16k.len());
        let tail = self.buf_16k.split_off(idx);
        let prev_speech = speech_at_start.min(self.speech_samples);
        let tail_speech = self.speech_samples.saturating_sub(prev_speech);
        let prev = if prev_speech >= MIN_SPEECH_SAMPLES {
            Some(std::mem::take(&mut self.buf_16k))
        } else {
            self.buf_16k.clear();
            None
        };
        self.buf_16k = tail;
        self.speech_samples = tail_speech;
        self.silence_samples = self.silence_samples.min(self.buf_16k.len());
        self.in_speech = !self.buf_16k.is_empty();
        self.pre_roll.clear();
        prev
    }

    fn flush_inner(&mut self, flush_resampler_tail: bool) -> Option<Vec<f32>> {
        // When flushing immediately mid-speech (mute / hangup), push one silent block through
        // `RateConverter` to drain its ~10 ms overlap-add filter delay so final phonemes aren't
        // clipped.
        if flush_resampler_tail
            && self.in_speech
            && self.silence_samples < TARGET_RATE / 50
            && let Some(resampler) = self.resampler.as_mut()
        {
            let pad = vec![0.0f32; resampler.chunk_in()];
            self.scratch_16k.clear();
            resampler.process(&pad, &mut self.scratch_16k);
            for &s in &self.scratch_16k {
                self.buf_16k.push(if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        }
        let ready = self.speech_samples >= MIN_SPEECH_SAMPLES;
        if ready && self.silence_samples > TRAILING_SILENCE_PAD_SAMPLES {
            let trim = self.silence_samples - TRAILING_SILENCE_PAD_SAMPLES;
            let new_len = self.buf_16k.len().saturating_sub(trim);
            self.buf_16k.truncate(new_len);
        }
        self.in_speech = false;
        self.speech_samples = 0;
        self.silence_samples = 0;
        self.pre_roll.clear();
        if ready {
            Some(std::mem::take(&mut self.buf_16k))
        } else {
            self.buf_16k.clear();
            None
        }
    }
}

/// Quantize normalized `[-1.0, 1.0]` `f32` PCM samples to signed 16-bit PCM.
fn f32_to_i16_pcm(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| {
            let clamped = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            (clamped * f32::from(i16::MAX)) as i16
        })
        .collect()
}

/// Encode 16 kHz mono 16-bit PCM into a standard RIFF WAVE byte buffer.
pub fn encode_wav_16khz_mono(samples: &[i16]) -> Vec<u8> {
    crate::clips::encode_wav_pcm16(samples, TARGET_RATE as u32, 1)
}

/// Encode 16 kHz mono `f32` PCM into a standard 16-bit RIFF WAVE byte buffer.
pub fn encode_wav_16khz_mono_f32(samples: &[f32]) -> Vec<u8> {
    let pcm_i16 = f32_to_i16_pcm(samples);
    encode_wav_16khz_mono(&pcm_i16)
}

fn parse_whisper_timestamp_str(raw: &str) -> Option<f64> {
    let trimmed = raw.trim().replace(',', ".");
    let parts: Vec<&str> = trimmed.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        [h, m, s] => (
            h.parse::<f64>().ok()?,
            m.parse::<f64>().ok()?,
            s.parse::<f64>().ok()?,
        ),
        _ => return None,
    };
    if h.is_finite() && m.is_finite() && s.is_finite() && h >= 0.0 && m >= 0.0 && s >= 0.0 {
        Some(h * 3600.0 + m * 60.0 + s)
    } else {
        None
    }
}

/// Parse `whisper-cli -oj` or `whisper-server` (`verbose_json`) JSON output into
/// `(detected_language, cleaned_text, timed_cues)`, shifting all cue timestamps by `offset_secs`.
pub fn parse_whisper_json_cues(
    raw: &str,
    offset_secs: f64,
    fallback_dur_secs: f64,
) -> Option<(Option<String>, String, Vec<TranscriptCue>)> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let offset = if offset_secs.is_finite() && offset_secs >= 0.0 {
        offset_secs
    } else {
        0.0
    };
    let fallback_dur = if fallback_dur_secs.is_finite() && fallback_dur_secs > 0.0 {
        fallback_dur_secs
    } else {
        0.0
    };
    let lang = normalize_lang_tag(
        val.pointer("/result/language")
            .or_else(|| val.get("language"))
            .and_then(|v| v.as_str()),
    );
    let mut parts = Vec::new();
    let mut cues = Vec::new();
    let mut push_segment = |raw_text: &str, start: Option<f64>, end: Option<f64>| {
        let t = raw_text.trim();
        if t.is_empty() || is_stt_artifact(t) {
            return;
        }
        parts.push(t.to_owned());
        if let Some(s) = start.filter(|v| v.is_finite() && *v >= 0.0) {
            let start_secs = offset + s;
            let end_secs = end
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map_or(start_secs, |e| (offset + e).max(start_secs));
            cues.push(TranscriptCue {
                start_secs,
                end_secs,
                text: t.to_owned(),
            });
        }
    };
    if let Some(items) = val.get("transcription").and_then(|v| v.as_array()) {
        for item in items {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                let start = item
                    .pointer("/offsets/from")
                    .and_then(|v| v.as_f64())
                    .map(|ms| ms / 1000.0)
                    .or_else(|| {
                        item.pointer("/timestamps/from")
                            .and_then(|v| v.as_str())
                            .and_then(parse_whisper_timestamp_str)
                    });
                let end = item
                    .pointer("/offsets/to")
                    .and_then(|v| v.as_f64())
                    .map(|ms| ms / 1000.0)
                    .or_else(|| {
                        item.pointer("/timestamps/to")
                            .and_then(|v| v.as_str())
                            .and_then(parse_whisper_timestamp_str)
                    });
                push_segment(text, start, end);
            }
        }
    } else if let Some(segments) = val.get("segments").and_then(|v| v.as_array()) {
        for seg in segments {
            if let Some(text) = seg.get("text").and_then(|v| v.as_str()) {
                let start = seg.get("start").and_then(|v| v.as_f64());
                let end = seg.get("end").and_then(|v| v.as_f64());
                push_segment(text, start, end);
            }
        }
    } else if let Some(text) = val.get("text").and_then(|v| v.as_str()) {
        push_segment(text, None, None);
    }
    let combined = parts.join(" ").trim().to_owned();
    if combined.is_empty() {
        return None;
    }
    if cues.is_empty() && fallback_dur > 0.0 {
        cues.push(TranscriptCue {
            start_secs: offset,
            end_secs: offset + fallback_dur,
            text: combined.clone(),
        });
    }
    let resolved_lang = lang.or_else(|| detect_spoken_lang(&combined).map(str::to_owned));
    Some((resolved_lang, combined, cues))
}

/// Parse `whisper-cli -oj` or `whisper-server` JSON output into `(detected_language, cleaned_text)`.
#[cfg(test)]
pub fn parse_whisper_json(raw: &str) -> Option<(Option<String>, String)> {
    parse_whisper_json_cues(raw, 0.0, 0.0).map(|(lang, text, _)| (lang, text))
}

fn is_stt_artifact(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.is_empty()
        || (lower.starts_with('[') && lower.ends_with(']'))
        || (lower.starts_with('(') && lower.ends_with(')'))
        || lower == "you"
        || lower == "thank you."
        || lower == "tack."
        || lower == BILINGUAL_WHISPER_PROMPT.to_ascii_lowercase()
}

/// Normalize one word token for repetition / echo comparison (lowercase alphanumerics only).
fn normalize_word(word: &str) -> String {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// True if `word` ends with sentence or clause punctuation (`.`, `,`, `!`, `?`, `;`, `:`).
fn ends_with_pause_punct(word: &str) -> bool {
    word.chars()
        .last()
        .is_some_and(|c| matches!(c, '.' | ',' | '!' | '?' | ';' | ':'))
}

/// Collapse ASR decoding stutters and hallucinated phrase loops inside a single utterance:
///
/// - Consecutive repeated n-grams of 2..=8 words (e.g. `"I think we should I think we should"`
///   -> `"I think we should"`).
/// - 3+ consecutive identical words (e.g. `"yes yes yes"` -> `"yes"`).
/// - Adjacent bare duplicate words with no clause punctuation between them (e.g. `"the the"`,
///   `"working working"`, `"jag jag tror"` -> `"the"`, `"working"`, `"jag tror"`), while keeping
///   punctuation-separated short double replies like `"ja, ja"`.
fn clean_stt_repetitions(text: &str) -> String {
    let raw_words: Vec<&str> = text.split_whitespace().collect();
    if raw_words.len() < 2 {
        return text.trim().to_owned();
    }

    // 1. Collapse repeated consecutive n-grams (longest match first, 2..=8 words).
    let mut words: Vec<&str> = raw_words;
    let mut changed = true;
    while changed && words.len() >= 4 {
        changed = false;
        let norms: Vec<String> = words.iter().map(|w| normalize_word(w)).collect();
        let max_n = (words.len() / 2).min(8);
        'outer: for n in (2..=max_n).rev() {
            let mut i = 0;
            while i + 2 * n <= words.len() {
                if !norms[i].is_empty() && norms[i..i + n] == norms[i + n..i + 2 * n] {
                    // Keep the second copy if it carries trailing punctuation the first lacked.
                    let keep_second = !ends_with_pause_punct(words[i + n - 1])
                        && ends_with_pause_punct(words[i + 2 * n - 1]);
                    if keep_second {
                        words.drain(i..i + n);
                    } else {
                        words.drain(i + n..i + 2 * n);
                    }
                    changed = true;
                    break 'outer;
                }
                i += 1;
            }
        }
    }

    // 2. Collapse consecutive identical single words (3+ always; 2x when unpunctuated).
    let mut out: Vec<&str> = Vec::with_capacity(words.len());
    let mut run_norm = String::new();
    let mut run_count = 0usize;
    for w in words {
        let norm = normalize_word(w);
        if !norm.is_empty() && norm == run_norm {
            run_count += 1;
            let prev_punct = out.last().is_some_and(|p| ends_with_pause_punct(p));
            // Allow at most two short punctuation-separated replies like `"ja, ja"`, but collapse
            // any bare stutter (`"the the"`, `"working working"`) or 3+ repeats (`"yes, yes, yes"`).
            if run_count == 2 && prev_punct && norm.chars().count() <= 3 {
                out.push(w);
            } else if let Some(last) = out.last_mut()
                && ((!ends_with_pause_punct(last) && ends_with_pause_punct(w))
                    || (last.ends_with(',') && !w.ends_with(',')))
            {
                // Preserve final punctuation (or strip a dangling comma when dropping trailing repeats).
                *last = w;
            }
        } else {
            run_norm = norm;
            run_count = 1;
            out.push(w);
        }
    }
    out.join(" ")
}

/// Recent finalized caption remembered by [`LiveCaptionFilter`] for boundary overlap trimming,
/// same-speaker deduplication, and cross-stream acoustic echo suppression.
struct RecentCaption {
    is_local: bool,
    speaker: UserId,
    words: Vec<String>,
    at_ms: u64,
}

/// Stateful live-caption post-processor running on the STT worker before emitting captions:
///
/// 1. Cleans within-utterance ASR word/phrase repetitions ([`clean_stt_repetitions`]).
/// 2. Trims 1..=4 word boundary overlaps when consecutive utterances from the same speaker repeat
///    the end of the prior utterance within 4 s.
/// 3. Suppresses duplicate same-speaker captions within 3.5 s.
/// 4. Suppresses cross-stream acoustic echoes (local mic picking up remote speakers, or a remote
///    peer echoing our own voice back) within 3.5 s so echoed words neither repeat nor get
///    misattributed to the wrong speaker.
#[derive(Default)]
struct LiveCaptionFilter {
    recent: VecDeque<RecentCaption>,
}

const SAME_SPEAKER_OVERLAP_WINDOW_MS: u64 = 4_000;
const DUPLICATE_SUPPRESS_WINDOW_MS: u64 = 3_500;
const ECHO_SUPPRESS_WINDOW_MS: u64 = 3_500;
const ECHO_SINGLE_WORD_WINDOW_MS: u64 = 2_000;

impl LiveCaptionFilter {
    fn filter(
        &mut self,
        is_local: bool,
        speaker: &UserId,
        raw_text: &str,
        at_ms: u64,
    ) -> Option<String> {
        let mut cleaned = clean_stt_repetitions(raw_text);
        if cleaned.is_empty() || is_stt_artifact(&cleaned) {
            return None;
        }

        // Evict stale history entries outside the longest comparison window.
        while let Some(front) = self.recent.front() {
            if at_ms.saturating_sub(front.at_ms) > SAME_SPEAKER_OVERLAP_WINDOW_MS {
                self.recent.pop_front();
            } else {
                break;
            }
        }

        let mut cur_words: Vec<String> = cleaned
            .split_whitespace()
            .map(normalize_word)
            .filter(|w| !w.is_empty())
            .collect();
        if cur_words.is_empty() {
            return None;
        }

        // 1. Check against recent captions from the opposite stream (acoustic echo suppression)
        //    and same speaker (duplicate suppression).
        for prev in self.recent.iter().rev() {
            let dt = at_ms.saturating_sub(prev.at_ms);
            if prev.is_local != is_local {
                if dt <= ECHO_SUPPRESS_WINDOW_MS && is_echo_match(&prev.words, &cur_words, dt) {
                    return None;
                }
            } else if prev.speaker == *speaker
                && dt <= DUPLICATE_SUPPRESS_WINDOW_MS
                && is_same_speaker_duplicate(&prev.words, &cur_words)
            {
                return None;
            }
        }

        // 2. Trim a 1..=4 word overlap prefix repeated from the end of the same speaker's
        //    immediately preceding utterance (e.g. across a 15 s split or brief pause).
        if let Some(prev) = self
            .recent
            .iter()
            .rev()
            .find(|r| r.is_local == is_local && r.speaker == *speaker)
            && at_ms.saturating_sub(prev.at_ms) <= SAME_SPEAKER_OVERLAP_WINDOW_MS
            && let Some(overlap) = suffix_prefix_overlap(&prev.words, &cur_words, 4)
        {
            let tokens: Vec<&str> = cleaned.split_whitespace().collect();
            // `overlap` counts non-empty normalized words; map it onto raw `tokens` indices so
            // leading punctuation-only tokens (e.g. `"-"` or `"..."`) don't misalign the cut.
            let mut seen_words = 0usize;
            let mut cut_idx = tokens.len();
            for (idx, tok) in tokens.iter().enumerate() {
                if !normalize_word(tok).is_empty() {
                    seen_words += 1;
                    if seen_words == overlap {
                        cut_idx = idx + 1;
                        break;
                    }
                }
            }
            // Only strip a 1-word overlap when the previous utterance was long enough to be a
            // sliding-window boundary (avoids stripping or dropping short replies like
            // `"Sure thing."` -> `"Thing!"` or `"Yeah."` -> `"Yeah, let's go"`).
            let strip = overlap >= 2 || prev.words.len() >= 4;
            if strip {
                if cut_idx >= tokens.len() {
                    return None;
                }
                cleaned = tokens[cut_idx..].join(" ");
                cur_words = cleaned
                    .split_whitespace()
                    .map(normalize_word)
                    .filter(|w| !w.is_empty())
                    .collect();
                if cur_words.is_empty() || is_stt_artifact(&cleaned) {
                    return None;
                }
            }
        }

        self.recent.push_back(RecentCaption {
            is_local,
            speaker: speaker.clone(),
            words: cur_words,
            at_ms,
        });
        while self.recent.len() > 8 {
            self.recent.pop_front();
        }
        Some(cleaned)
    }
}

fn is_same_speaker_duplicate(prev: &[String], cur: &[String]) -> bool {
    if prev == cur {
        return true;
    }
    if cur.len() >= 2 && contains_subslice(prev, cur) {
        return true;
    }
    false
}

fn is_echo_match(prev: &[String], cur: &[String], dt_ms: u64) -> bool {
    if cur.is_empty() || prev.is_empty() {
        return false;
    }
    if cur.len() == 1 {
        return dt_ms <= ECHO_SINGLE_WORD_WINDOW_MS && prev == cur;
    }
    if prev == cur || contains_subslice(prev, cur) || contains_subslice(cur, prev) {
        return true;
    }
    // Check symmetric multiset/word overlap: echoes often drop or alter 1 word at the edge.
    let mut matched = 0usize;
    let mut used = vec![false; prev.len()];
    for w in cur {
        if let Some(pos) = prev
            .iter()
            .enumerate()
            .position(|(i, pw)| !used[i] && pw == w)
        {
            used[pos] = true;
            matched += 1;
        }
    }
    let min_len = cur.len().min(prev.len());
    min_len >= 2 && matched * 4 >= min_len * 3
}

fn contains_subslice(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack.windows(needle.len()).any(|w| w == needle)
}

fn suffix_prefix_overlap(prev: &[String], cur: &[String], max_words: usize) -> Option<usize> {
    let cap = max_words.min(prev.len()).min(cur.len());
    (1..=cap)
        .rev()
        .find(|&n| prev[prev.len() - n..] == cur[..n])
}

/// Tagged 48 kHz mono audio chunk sent to [`LocalTranscriber`].
pub struct TranscribeChunk {
    pub is_local: bool,
    pub speaker: UserId,
    pub pcm_48k: Vec<f32>,
}

/// Active local backend kept resident in RAM strictly for the lifetime of a huddle.
enum ActiveSttBackend {
    Parakeet(Box<ParakeetModel>),
    WhisperServer {
        child: Arc<Mutex<Option<Child>>>,
        url: String,
        http: reqwest::Client,
    },
    WhisperCli {
        bin: PathBuf,
        model: PathBuf,
    },
}

fn kill_whisper_server(slot: &Mutex<Option<Child>>) {
    if let Ok(mut guard) = slot.lock()
        && let Some(mut child) = guard.take()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for ActiveSttBackend {
    fn drop(&mut self) {
        if let ActiveSttBackend::WhisperServer { child, .. } = self {
            kill_whisper_server(child);
        }
    }
}

/// Parsed/inferred result for a single transcribed chunk: `(detected_language, cleaned_text, cues)`.
type TranscribedChunk = (Option<String>, String, Vec<TranscriptCue>);

impl ActiveSttBackend {
    fn transcribe(&mut self, seq: u64, samples_16k: &[f32]) -> Option<(Option<String>, String)> {
        match self.transcribe_timed(seq, samples_16k, 0.0) {
            Ok(Some((lang, text, _))) => Some((lang, text)),
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(%err, seq, "local STT utterance transcription failed");
                None
            }
        }
    }

    fn transcribe_timed(
        &mut self,
        seq: u64,
        samples_16k: &[f32],
        offset_secs: f64,
    ) -> std::result::Result<Option<TranscribedChunk>, String> {
        let chunk_dur = samples_16k.len() as f64 / TARGET_RATE as f64;
        match self {
            ActiveSttBackend::Parakeet(model) => {
                let params = ParakeetParams {
                    language: None,
                    timestamp_granularity: Some(TimestampGranularity::Segment),
                };
                let res = model
                    .transcribe_with(samples_16k, &params)
                    .map_err(|e| format!("Parakeet transcription failed: {e}"))?;
                let cues = parakeet_segments_to_cues(&res, offset_secs, chunk_dur);
                let text = if !cues.is_empty() {
                    TranscriptCue::plain_text(&cues)
                } else {
                    res.text.trim().to_owned()
                };
                if text.is_empty() || is_stt_artifact(&text) {
                    return Ok(None);
                }
                let lang = detect_spoken_lang(&text).map(str::to_owned);
                Ok(Some((lang, text, cues)))
            }
            ActiveSttBackend::WhisperServer { url, http, .. } => {
                let wav_bytes = encode_wav_16khz_mono_f32(samples_16k);
                let url = url.clone();
                let http = http.clone();
                Ok(block_on_http(async move {
                    let part = reqwest::multipart::Part::bytes(wav_bytes)
                        .file_name("utterance.wav")
                        .mime_str("audio/wav")
                        .ok()?;
                    let form = reqwest::multipart::Form::new()
                        .part("file", part)
                        .text("response_format", "verbose_json")
                        .text("language", "auto")
                        .text("prompt", BILINGUAL_WHISPER_PROMPT);
                    let resp = http.post(&url).multipart(form).send().await.ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    let body = resp.text().await.ok()?;
                    parse_whisper_json_cues(&body, offset_secs, chunk_dur)
                }))
            }
            ActiveSttBackend::WhisperCli { bin, model } => Ok(run_whisper_cli_utterance_timed(
                bin,
                model,
                seq,
                samples_16k,
                offset_secs,
                chunk_dur,
            )),
        }
    }
}

fn parakeet_segments_to_cues(
    res: &transcribe_rs::TranscriptionResult,
    offset_secs: f64,
    chunk_dur_secs: f64,
) -> Vec<TranscriptCue> {
    let offset = if offset_secs.is_finite() && offset_secs >= 0.0 {
        offset_secs
    } else {
        0.0
    };
    let mut cues = Vec::new();
    if let Some(segments) = res.segments.as_ref() {
        for seg in segments {
            let text = seg.text.trim();
            if text.is_empty() || is_stt_artifact(text) {
                continue;
            }
            let start = if seg.start.is_finite() && seg.start >= 0.0 {
                offset + f64::from(seg.start)
            } else {
                offset
            };
            let end = if seg.end.is_finite() && seg.end >= 0.0 {
                (offset + f64::from(seg.end)).max(start)
            } else {
                start
            };
            cues.push(TranscriptCue {
                start_secs: start,
                end_secs: end,
                text: text.to_owned(),
            });
        }
    }
    if cues.is_empty() {
        let fallback = res.text.trim();
        if !fallback.is_empty() && !is_stt_artifact(fallback) {
            let dur = if chunk_dur_secs.is_finite() && chunk_dur_secs > 0.0 {
                chunk_dur_secs
            } else {
                0.0
            };
            cues.push(TranscriptCue {
                start_secs: offset,
                end_secs: offset + dur,
                text: fallback.to_owned(),
            });
        }
    }
    cues
}

/// Completed 16 kHz mono utterance queued from the VAD router to the STT worker thread.
struct QueuedUtterance {
    is_local: bool,
    speaker: UserId,
    samples_16k: Vec<f32>,
}

struct PendingRemoteHandoff {
    speaker: UserId,
    samples_48k: usize,
    split_idx_16k: usize,
    speech_samples_at_start: usize,
}

/// Pure, synchronous local + remote VAD router with debounced remote speaker handoff and
/// majority-voted speaker attribution.
///
/// Runs on a dedicated non-blocking VAD thread so audio frames are never dropped while the
/// STT backend is busy running ONNX/HTTP inference.
struct VadRouter {
    local_vad: VadSegmenter,
    remote_vad: VadSegmenter,
    last_local_speaker: UserId,
    last_remote_speaker: UserId,
    /// Voiced 48 kHz samples attributed to each named remote speaker during the current remote
    /// utterance; breaks stale-onset ties cleanly when Chime's `AUDIO_METADATA` lags RTP onset.
    remote_speaker_samples: HashMap<UserId, usize>,
    pending_remote: Option<PendingRemoteHandoff>,
}

impl VadRouter {
    fn new() -> Self {
        Self {
            local_vad: VadSegmenter::new(),
            remote_vad: VadSegmenter::new(),
            last_local_speaker: UserId::from("U0SELF"),
            last_remote_speaker: UserId::from("U0REMOTE"),
            remote_speaker_samples: HashMap::new(),
            pending_remote: None,
        }
    }

    fn resolve_remote_speaker(&self) -> UserId {
        self.remote_speaker_samples
            .iter()
            .max_by(|(ua, ca), (ub, cb)| {
                ca.cmp(cb).then_with(|| {
                    (**ua == self.last_remote_speaker).cmp(&(**ub == self.last_remote_speaker))
                })
            })
            .map(|(u, _)| u.clone())
            .unwrap_or_else(|| self.last_remote_speaker.clone())
    }

    fn reset_remote_attribution(&mut self) {
        self.last_remote_speaker = UserId::from("U0REMOTE");
        self.remote_speaker_samples.clear();
        self.pending_remote = None;
    }

    fn push(&mut self, chunk: TranscribeChunk, mut emit: impl FnMut(QueuedUtterance)) {
        if chunk.pcm_48k.is_empty() {
            // Explicit flush sentinel (e.g. mic muted mid-sentence).
            if chunk.is_local
                && let Some(samples_16k) = self.local_vad.flush()
            {
                emit(QueuedUtterance {
                    is_local: true,
                    speaker: self.last_local_speaker.clone(),
                    samples_16k,
                });
            }
            return;
        }
        if chunk.is_local {
            self.last_local_speaker = chunk.speaker;
            if let Some(samples_16k) = self.local_vad.push_48k(&chunk.pcm_48k) {
                emit(QueuedUtterance {
                    is_local: true,
                    speaker: self.last_local_speaker.clone(),
                    samples_16k,
                });
            }
            return;
        }

        let is_named_speaker = chunk.speaker.as_str() != "U0REMOTE";
        let frame_voiced = compute_rms_mono(&chunk.pcm_48k) >= SPEECH_HOLD_RMS;

        if !self.remote_vad.is_in_speech() {
            // Clear attribution during idle silence so a previous turn's speaker never bleeds onto
            // a brand-new utterance whose RTP audio arrives slightly ahead of `AUDIO_METADATA`.
            self.pending_remote = None;
            self.remote_speaker_samples.clear();
            self.last_remote_speaker = chunk.speaker.clone();
        } else if is_named_speaker {
            if frame_voiced {
                *self
                    .remote_speaker_samples
                    .entry(chunk.speaker.clone())
                    .or_insert(0) += chunk.pcm_48k.len();
            }
            if self.last_remote_speaker.as_str() == "U0REMOTE" {
                self.last_remote_speaker = chunk.speaker;
                self.pending_remote = None;
            } else if chunk.speaker == self.last_remote_speaker {
                self.pending_remote = None;
            } else {
                let confirmed = match self.pending_remote.as_mut() {
                    Some(pending) if pending.speaker == chunk.speaker => {
                        pending.samples_48k += chunk.pcm_48k.len();
                        pending.samples_48k >= SPEAKER_HANDOFF_DEBOUNCE_SAMPLES
                    }
                    _ => {
                        let samples_48k = chunk.pcm_48k.len();
                        let reached = samples_48k >= SPEAKER_HANDOFF_DEBOUNCE_SAMPLES;
                        self.pending_remote = Some(PendingRemoteHandoff {
                            speaker: chunk.speaker,
                            samples_48k,
                            split_idx_16k: self.remote_vad.buf_16k.len(),
                            speech_samples_at_start: self.remote_vad.speech_samples,
                        });
                        reached
                    }
                };
                if confirmed && let Some(pending) = self.pending_remote.take() {
                    if pending.speech_samples_at_start >= MIN_SPEECH_SAMPLES {
                        // True mid-utterance handoff: emit the previous speaker's audio up to the
                        // handoff boundary and continue buffering the new speaker's tail.
                        if let Some(samples_16k) = self
                            .remote_vad
                            .split_handoff(pending.split_idx_16k, pending.speech_samples_at_start)
                        {
                            emit(QueuedUtterance {
                                is_local: false,
                                speaker: self.last_remote_speaker.clone(),
                                samples_16k,
                            });
                        }
                        self.last_remote_speaker = pending.speaker.clone();
                        self.remote_speaker_samples.clear();
                        self.remote_speaker_samples
                            .insert(pending.speaker, pending.samples_48k);
                    } else {
                        // Previous speaker had <400 ms (stale onset metadata before the real
                        // speaker's `AUDIO_METADATA` arrived): keep the full onset intact and
                        // reassign the utterance to the new speaker without splitting.
                        self.last_remote_speaker = pending.speaker;
                    }
                }
            }
        }
        // Note: when `!is_named_speaker` (`"U0REMOTE"`) arrives during a brief volume dip or
        // trailing silence while `in_speech`, keep `last_remote_speaker`, `remote_speaker_samples`,
        // and any `pending_remote` intact so short turns aren't attributed back to a stale speaker.

        let was_in_speech = self.remote_vad.is_in_speech();
        let emitted = self.remote_vad.push_48k(&chunk.pcm_48k);
        if !was_in_speech && self.remote_vad.is_in_speech() && is_named_speaker && frame_voiced {
            // Record the onset frame's speaker vote when this frame triggered speech onset.
            *self
                .remote_speaker_samples
                .entry(self.last_remote_speaker.clone())
                .or_insert(0) += chunk.pcm_48k.len();
        }
        if let Some(samples_16k) = emitted {
            let speaker = self.resolve_remote_speaker();
            emit(QueuedUtterance {
                is_local: false,
                speaker,
                samples_16k,
            });
            self.reset_remote_attribution();
        }
    }

    fn flush_all(&mut self, mut emit: impl FnMut(QueuedUtterance)) {
        if let Some(samples_16k) = self.local_vad.flush() {
            emit(QueuedUtterance {
                is_local: true,
                speaker: self.last_local_speaker.clone(),
                samples_16k,
            });
        }
        if let Some(samples_16k) = self.remote_vad.flush() {
            let speaker = self.resolve_remote_speaker();
            emit(QueuedUtterance {
                is_local: false,
                speaker,
                samples_16k,
            });
        }
        self.reset_remote_attribution();
    }
}

/// Background opt-in local multilingual transcriber for a live huddle.
/// Loads weights only while the huddle is active; drops completely on hangup (**0 MB RAM idle**)
/// and joins its VAD + STT worker threads / terminates any spawned `whisper-server` synchronously
/// on drop.
pub struct LocalTranscriber {
    tx: Option<SyncSender<TranscribeChunk>>,
    cancel_startup: Arc<std::sync::atomic::AtomicBool>,
    stop_draining: Arc<std::sync::atomic::AtomicBool>,
    server_child: Arc<Mutex<Option<Child>>>,
    vad_worker: Option<std::thread::JoinHandle<()>>,
    stt_worker: Option<std::thread::JoinHandle<()>>,
}

impl LocalTranscriber {
    /// Start a local transcriber for `provider` when ready on the host. Returns `None` for
    /// [`TranscriptionProvider::SlackBuiltIn`] or when the selected model isn't downloaded yet.
    pub fn try_start(
        provider: TranscriptionProvider,
        updates: tokio_mpsc::UnboundedSender<HuddleUpdate>,
    ) -> Option<Self> {
        if !provider.is_local() {
            return None;
        }
        let setup = detect_provider_setup(provider);
        if !setup.is_ready() {
            tracing::warn!(
                ?provider,
                model_ready = setup.model_ready,
                binary_ready = setup.binary_ready,
                "local transcription provider selected but not ready; skipping"
            );
            return None;
        }
        let cancel_startup = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel_startup);
        let stop_draining = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_stop_draining = Arc::clone(&stop_draining);
        let server_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let worker_server_child = Arc::clone(&server_child);

        // Two-stage bounded pipeline:
        // 1. `audio_tx -> vad_worker` drains 20 ms frames in microseconds (never blocks on STT),
        //    so frames are never dropped during inference or model startup.
        // 2. `utt_tx -> stt_worker` queues completed 16 kHz utterances for sequential inference.
        let (audio_tx, audio_rx) = mpsc::sync_channel::<TranscribeChunk>(512);
        let (utt_tx, utt_rx) = mpsc::sync_channel::<QueuedUtterance>(32);

        let stt_worker = std::thread::Builder::new()
            .name(format!("slackless-stt-{}", provider.source_tag()))
            .spawn(move || {
                let mut backend = match init_stt_backend(
                    provider,
                    &setup,
                    worker_server_child,
                    worker_cancel,
                ) {
                    Ok(backend) => backend,
                    Err(err) => {
                        tracing::error!(?provider, %err, "failed to initialize local STT backend");
                        return;
                    }
                };
                tracing::info!(
                    ?provider,
                    "local multilingual STT backend loaded for huddle"
                );

                let mut seq: u64 = 0;
                let mut filter = LiveCaptionFilter::default();
                while let Ok(utt) = utt_rx.recv() {
                    if worker_stop_draining.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    seq = seq.wrapping_add(1);
                    emit_transcribed(
                        &mut backend,
                        &mut filter,
                        seq,
                        utt.is_local,
                        utt.speaker,
                        &utt.samples_16k,
                        &updates,
                    );
                }
                tracing::info!(?provider, "local multilingual STT backend unloaded");
            })
            .ok()?;

        let vad_worker = match std::thread::Builder::new()
            .name(format!("slackless-stt-vad-{}", provider.source_tag()))
            .spawn(move || {
                let mut router = VadRouter::new();
                let mut stt_alive = true;
                while let Ok(chunk) = audio_rx.recv() {
                    router.push(chunk, |utt| {
                        if !stt_alive {
                            return;
                        }
                        match utt_tx.try_send(utt) {
                            Ok(()) => {}
                            Err(TrySendError::Disconnected(_)) => {
                                stt_alive = false;
                            }
                            Err(TrySendError::Full(_)) => {
                                tracing::warn!(
                                    "local STT utterance queue full; dropping oldest overflow utterance"
                                );
                            }
                        }
                    });
                    if !stt_alive {
                        return;
                    }
                }
                router.flush_all(|utt| {
                    let _ = utt_tx.try_send(utt);
                });
            }) {
            Ok(handle) => handle,
            Err(_) => {
                // Dropping `audio_rx` / `utt_tx` closes `utt_rx`; stop and join `stt_worker`
                // cleanly so we never leak a background thread or child process.
                cancel_startup.store(true, std::sync::atomic::Ordering::Release);
                stop_draining.store(true, std::sync::atomic::Ordering::Release);
                kill_whisper_server(&server_child);
                let _ = stt_worker.join();
                return None;
            }
        };

        Some(Self {
            tx: Some(audio_tx),
            cancel_startup,
            stop_draining,
            server_child,
            vad_worker: Some(vad_worker),
            stt_worker: Some(stt_worker),
        })
    }

    /// Non-blocking enqueue of a 48 kHz mono frame (drops silently under backpressure so real-time
    /// huddle audio never stalls).
    pub fn push(&self, is_local: bool, speaker: UserId, pcm_48k: &[f32]) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(TranscribeChunk {
                is_local,
                speaker,
                pcm_48k: pcm_48k.to_vec(),
            });
        }
    }

    /// Request an immediate non-blocking flush of buffered local speech (e.g. on mute).
    pub fn flush_local(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(TranscribeChunk {
                is_local: true,
                speaker: UserId::from("U0SELF"),
                pcm_48k: Vec::new(),
            });
        }
    }
}

impl Drop for LocalTranscriber {
    fn drop(&mut self) {
        // 1. Signal any in-progress `whisper-server` startup health probe to abort immediately and
        //    close the audio channel so the non-blocking VAD thread flushes any trailing speech
        //    into the utterance queue and exits within ~1 ms.
        self.cancel_startup
            .store(true, std::sync::atomic::Ordering::Release);
        drop(self.tx.take());
        if let Some(vad) = self.vad_worker.take() {
            let _ = vad.join();
        }
        // 2. Wait briefly for final flush inference before stopping backlog drain / killing
        //    `whisper-server` so leave/hangup neither drops final sentences nor hangs indefinitely.
        if let Some(handle) = self.stt_worker.take() {
            let deadline = std::time::Instant::now() + Duration::from_millis(2500);
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(25));
            }
            if !handle.is_finished() {
                self.stop_draining
                    .store(true, std::sync::atomic::Ordering::Release);
                kill_whisper_server(&self.server_child);
            }
            let _ = handle.join();
        }
        kill_whisper_server(&self.server_child);
    }
}

/// Load the Parakeet v3 INT8 model from `dir`, loading ONNX Runtime into the process first.
fn load_parakeet(dir: &Path) -> std::result::Result<ParakeetModel, String> {
    onnx_runtime::ensure_loaded()?;
    ParakeetModel::load(dir, &Quantization::Int8).map_err(|err| err.to_string())
}

fn init_stt_backend(
    provider: TranscriptionProvider,
    setup: &ProviderSetupStatus,
    server_child: Arc<Mutex<Option<Child>>>,
    cancel_startup: Arc<std::sync::atomic::AtomicBool>,
) -> std::result::Result<ActiveSttBackend, String> {
    init_stt_backend_with(
        provider,
        setup,
        server_child,
        cancel_startup,
        find_whisper_binary,
    )
}

fn init_stt_backend_with(
    provider: TranscriptionProvider,
    setup: &ProviderSetupStatus,
    server_child: Arc<Mutex<Option<Child>>>,
    cancel_startup: Arc<std::sync::atomic::AtomicBool>,
    mut find_bin: impl FnMut(&[&str]) -> Option<PathBuf>,
) -> std::result::Result<ActiveSttBackend, String> {
    match provider {
        TranscriptionProvider::SlackBuiltIn => {
            Err("Slack built-in provider does not support local transcription.".to_owned())
        }
        TranscriptionProvider::ParakeetV3 => load_parakeet(&setup.model_path)
            .map(|model| ActiveSttBackend::Parakeet(Box::new(model)))
            .map_err(|err| format!("failed to load Parakeet v3 model: {err}")),
        TranscriptionProvider::WhisperTurbo => {
            if cancel_startup.load(std::sync::atomic::Ordering::Acquire) {
                return Err("local Whisper transcription startup cancelled".to_owned());
            }
            if let Some(server_bin) = find_bin(&["whisper-server"]) {
                if let Some(srv) = spawn_whisper_server(
                    &server_bin,
                    &setup.model_path,
                    server_child,
                    Arc::clone(&cancel_startup),
                ) {
                    return Ok(srv);
                }
                if cancel_startup.load(std::sync::atomic::Ordering::Acquire) {
                    return Err("local Whisper transcription startup cancelled".to_owned());
                }
            }
            let cli_bin = find_bin(&["whisper-cli", "whisper-cpp"]).ok_or_else(|| {
                "failed to initialize local Whisper transcription backend".to_owned()
            })?;
            Ok(ActiveSttBackend::WhisperCli {
                bin: cli_bin,
                model: setup.model_path.clone(),
            })
        }
    }
}

fn spawn_whisper_server(
    bin: &Path,
    model: &Path,
    server_child: Arc<Mutex<Option<Child>>>,
    cancel_startup: Arc<std::sync::atomic::AtomicBool>,
) -> Option<ActiveSttBackend> {
    if cancel_startup.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    drop(listener);

    let child = Command::new(bin)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("-m")
        .arg(model)
        .arg("-l")
        .arg("auto")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Ok(mut slot) = server_child.lock() {
        *slot = Some(child);
    }

    crate::signaling::install_default_crypto_provider();
    let Ok(http) = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
    else {
        kill_whisper_server(&server_child);
        return None;
    };

    // Wait up to 8s for `whisper-server` to finish loading the model onto Metal/CPU, stopping
    // immediately if `LocalTranscriber` is dropped or the child exits early.
    let health_url = format!("http://127.0.0.1:{port}/");
    let http_probe = http.clone();
    let child_probe = Arc::clone(&server_child);
    let ready = block_on_http(async move {
        for _ in 0..80 {
            if cancel_startup.load(std::sync::atomic::Ordering::Acquire) {
                return false;
            }
            let exited = child_probe
                .lock()
                .ok()
                .and_then(|mut g| g.as_mut().and_then(|c| c.try_wait().ok().flatten()))
                .is_some();
            if exited {
                return false;
            }
            if http_probe.get(&health_url).send().await.is_ok() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    });
    if !ready {
        kill_whisper_server(&server_child);
        return None;
    }

    Some(ActiveSttBackend::WhisperServer {
        child: server_child,
        url: format!("http://127.0.0.1:{port}/inference"),
        http,
    })
}

fn emit_transcribed(
    backend: &mut ActiveSttBackend,
    filter: &mut LiveCaptionFilter,
    seq: u64,
    is_local: bool,
    speaker: UserId,
    samples_16k: &[f32],
    updates: &tokio_mpsc::UnboundedSender<HuddleUpdate>,
) {
    let Some((lang, raw_text)) = backend.transcribe(seq, samples_16k) else {
        return;
    };
    let at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let Some(text) = filter.filter(is_local, &speaker, &raw_text, at_ms) else {
        return;
    };
    let _ = updates.send(HuddleUpdate::DataEvent(HuddleDataEvent::Caption {
        user: speaker,
        text,
        is_partial: false,
        at_ms,
        lang,
    }));
}

static WHISPER_CLI_TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn run_whisper_cli_utterance_timed(
    bin: &Path,
    model: &Path,
    seq: u64,
    samples_16k: &[f32],
    offset_secs: f64,
    chunk_dur_secs: f64,
) -> Option<(Option<String>, String, Vec<TranscriptCue>)> {
    let pid = std::process::id();
    let uniq = WHISPER_CLI_TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = std::env::temp_dir().join(format!("slackless-stt-{pid}-{seq}-{uniq}"));
    let wav_path = stem.with_extension("wav");
    let json_path = stem.with_extension("json");

    struct Cleanup(PathBuf, PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(&self.1);
        }
    }
    let _cleanup = Cleanup(wav_path.clone(), json_path.clone());

    let wav_bytes = encode_wav_16khz_mono_f32(samples_16k);
    std::fs::write(&wav_path, wav_bytes).ok()?;

    let ok = Command::new(bin)
        .arg("-m")
        .arg(model)
        .arg("-f")
        .arg(&wav_path)
        .arg("-l")
        .arg("auto")
        .arg("--prompt")
        .arg(BILINGUAL_WHISPER_PROMPT)
        .arg("-oj")
        .arg("-of")
        .arg(&stem)
        .arg("--no-prints")
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return None;
    }

    let raw_json = std::fs::read_to_string(&json_path).ok()?;
    parse_whisper_json_cues(&raw_json, offset_secs, chunk_dur_secs)
}

// ---------------------------------------------------------------------------
// Offline Media File Audio Extraction & Local Transcription
// ---------------------------------------------------------------------------

/// Cap extracted offline audio at 120 minutes @ 16 kHz mono (115.2M samples).
const MAX_OFFLINE_AUDIO_SAMPLES: usize = TARGET_RATE * 60 * 120;
/// Maximum chunk duration fed to local STT models (~28s keeps Whisper & Parakeet fast & accurate).
const MAX_CHUNK_SAMPLES: usize = TARGET_RATE * 28;
/// Start searching for a low-energy silence boundary after 20s so words aren't cut mid-syllable.
const MIN_SPLIT_SEARCH_SAMPLES: usize = TARGET_RATE * 20;
/// Analysis window for silence boundary detection (100 ms @ 16 kHz).
const SPLIT_WINDOW_SAMPLES: usize = TARGET_RATE / 10;
/// Hop size for silence boundary scan (50 ms @ 16 kHz).
const SPLIT_HOP_SAMPLES: usize = TARGET_RATE / 20;

/// Decode a RIFF WAVE byte buffer (integer PCM of any depth or 32-bit IEEE float, any channel
/// count and sample rate) into 16 kHz mono `f32` samples in `[-1.0, 1.0]`.
fn decode_wav_bytes_to_16k_mono(bytes: &[u8]) -> std::result::Result<Vec<f32>, String> {
    let reader = hound::WavReader::new(bytes).map_err(|e| format!("unreadable WAV: {e}"))?;
    let spec = reader.spec();
    let sample_rate = spec.sample_rate;
    if !(8_000..=384_000).contains(&sample_rate) {
        return Err(format!("unsupported WAV sample rate: {sample_rate} Hz"));
    }
    if spec.channels == 0 || spec.bits_per_sample == 0 {
        return Err("invalid WAV channel count or bit depth".to_owned());
    }
    // Cap decoded source frames to at most the number needed to fill `MAX_OFFLINE_AUDIO_SAMPLES`
    // after resampling (plus one chunk of headroom) and never trust the WAV header's declared
    // duration beyond the actual slice length.
    let bytes_per_frame =
        (usize::from(spec.channels) * usize::from(spec.bits_per_sample).div_ceil(8)).max(1);
    let max_frames_from_bytes = bytes.len() / bytes_per_frame;
    let max_src_frames = ((MAX_OFFLINE_AUDIO_SAMPLES as u64).saturating_mul(u64::from(sample_rate))
        / (TARGET_RATE as u64))
        .saturating_add(u64::from(sample_rate))
        .min(usize::MAX as u64) as usize;
    let frame_cap = max_frames_from_bytes.min(max_src_frames);
    let mono = match spec.sample_format {
        hound::SampleFormat::Int => {
            let scale = 2f32.powi(1 - i32::from(spec.bits_per_sample));
            downmix_wav(reader, frame_cap, |s: i32| s as f32 * scale)
        }
        hound::SampleFormat::Float => {
            downmix_wav(
                reader,
                frame_cap,
                |s: f32| if s.is_finite() { s } else { 0.0 },
            )
        }
    };

    let mut resampled = if sample_rate == TARGET_RATE as u32 {
        mono
    } else {
        // 100 ms blocks: a steep anti-aliasing filter, so nothing above 8 kHz folds into the
        // speech band; pad one chunk of trailing zeros to flush the final partial block.
        let chunk_in = (sample_rate as usize / 10).max(1);
        let mut converter = RateConverter::new(sample_rate, TARGET_RATE as u32, chunk_in)
            .map_err(|e| e.to_string())?;
        let expected_out = ((mono.len() as u64)
            .saturating_mul(TARGET_RATE as u64)
            .div_ceil(u64::from(sample_rate))) as usize;
        let mut out = Vec::with_capacity(converter.output_capacity(mono.len() + chunk_in));
        converter.process(&mono, &mut out);
        if !mono.is_empty() {
            let pad = vec![0.0f32; chunk_in];
            converter.process(&pad, &mut out);
            if out.len() > expected_out {
                out.truncate(expected_out);
            }
        }
        out
    };
    if resampled.len() > MAX_OFFLINE_AUDIO_SAMPLES {
        resampled.truncate(MAX_OFFLINE_AUDIO_SAMPLES);
    }
    Ok(resampled)
}

/// Average each interleaved frame of `reader`'s samples into one mono sample. A truncated data
/// chunk ends the audio early rather than failing the whole file.
fn downmix_wav<S: hound::Sample>(
    mut reader: hound::WavReader<&[u8]>,
    frame_cap: usize,
    to_f32: impl Fn(S) -> f32,
) -> Vec<f32> {
    let channels = usize::from(reader.spec().channels).max(1);
    let declared = usize::try_from(reader.duration()).unwrap_or(frame_cap);
    let mut mono = Vec::with_capacity(declared.min(frame_cap));
    let mut sum = 0.0f32;
    for (i, sample) in reader.samples::<S>().enumerate() {
        match sample {
            Ok(s) => sum += to_f32(s),
            Err(err) => {
                tracing::warn!(%err, "WAV data ends early; decoding the readable part");
                break;
            }
        }
        if (i + 1) % channels == 0 {
            mono.push((sum / channels as f32).clamp(-1.0, 1.0));
            sum = 0.0;
            if mono.len() >= frame_cap {
                break;
            }
        }
    }
    mono
}

/// Read the first 12 bytes of `path` to detect a RIFF/WAVE container without loading large video
/// files into memory.
fn is_riff_wave_file(path: &Path) -> std::io::Result<bool> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    let mut header = [0u8; 12];
    let mut read = 0usize;
    while read < header.len() {
        let n = file.read(&mut header[read..])?;
        if n == 0 {
            return Ok(false);
        }
        read += n;
    }
    Ok(&header[0..4] == b"RIFF" && &header[8..12] == b"WAVE")
}

/// Extract audio from any supported media file (MP4, MOV, M4A, MP3, WAV, AAC, etc.) as 16 kHz mono
/// `f32` PCM samples suitable for local transcription.
///
/// PCM/float WAV files are decoded directly in pure Rust on every platform; all other containers
/// (and exotic WAV encodings) delegate to [`crate::backend::MediaBackend::extract_audio_16k_mono`]
/// (native `AVAssetReader` on macOS, `ffmpeg` on portable/Linux/Windows backends).
pub fn extract_audio_16k_mono(path: &Path) -> std::result::Result<Vec<f32>, String> {
    if !path.is_file() {
        return Err(format!("media file not found: {}", path.display()));
    }

    let mut wav_err = None;
    if is_riff_wave_file(path).map_err(|e| format!("failed to read {}: {e}", path.display()))? {
        let bytes =
            std::fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        match decode_wav_bytes_to_16k_mono(&bytes) {
            Ok(samples) => return Ok(samples),
            Err(err) => wav_err = Some(err),
        }
    }

    if let Some(res) =
        crate::backend::platform_backend().extract_audio_16k_mono(path, MAX_OFFLINE_AUDIO_SAMPLES)
    {
        return res;
    }

    Err(wav_err.unwrap_or_else(|| format!("no readable audio track in {}", path.display())))
}

/// Resolve which ready local transcription provider to use for offline media file transcription.
///
/// Prefers `preferred` when it is a local provider that is ready on disk; otherwise falls back to
/// [`TranscriptionProvider::ParakeetV3`] and then [`TranscriptionProvider::WhisperTurbo`]. Returns
/// `None` if no local model is downloaded and ready yet.
pub fn resolve_local_file_provider(
    preferred: TranscriptionProvider,
) -> Option<TranscriptionProvider> {
    if preferred.is_local() && detect_provider_setup(preferred).is_ready() {
        return Some(preferred);
    }
    [
        TranscriptionProvider::ParakeetV3,
        TranscriptionProvider::WhisperTurbo,
    ]
    .into_iter()
    .find(|&candidate| candidate != preferred && detect_provider_setup(candidate).is_ready())
}

/// Result of offline media transcription preserving both plain searchable text and timed cues.
#[derive(Debug, Clone, PartialEq)]
pub struct TimedTranscription {
    pub provider: TranscriptionProvider,
    pub text: String,
    pub cues: Vec<TranscriptCue>,
}

/// Split 16 kHz mono audio into `(start_sample, chunk)` slices of at most 28 seconds, preferring
/// the lowest-energy silence boundary between 20s and 28s so words are not cut in half.
pub fn chunk_audio_for_transcription_with_offsets(samples: &[f32]) -> Vec<(usize, &[f32])> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;

    while start < samples.len() {
        let remaining = samples.len() - start;
        if remaining <= MAX_CHUNK_SAMPLES {
            chunks.push((start, &samples[start..]));
            break;
        }

        let search_start = start + MIN_SPLIT_SEARCH_SAMPLES;
        let search_end = start + MAX_CHUNK_SAMPLES;
        let mut best_split = search_end;
        let mut best_energy = f32::INFINITY;

        let mut win_start = search_start;
        while win_start + SPLIT_WINDOW_SAMPLES <= search_end {
            let window = &samples[win_start..win_start + SPLIT_WINDOW_SAMPLES];
            let energy: f32 = window.iter().map(|&s| s * s).sum::<f32>() / window.len() as f32;
            if energy < best_energy {
                best_energy = energy;
                best_split = win_start + SPLIT_WINDOW_SAMPLES / 2;
            }
            win_start += SPLIT_HOP_SAMPLES;
        }

        chunks.push((start, &samples[start..best_split]));
        start = best_split;
    }

    chunks
}

/// Split 16 kHz mono audio into chunks of at most 28 seconds, preferring the lowest-energy
/// silence boundary between 20s and 28s so words are not cut in half.
#[cfg(test)]
fn chunk_audio_for_transcription(samples: &[f32]) -> Vec<&[f32]> {
    chunk_audio_for_transcription_with_offsets(samples)
        .into_iter()
        .map(|(_, slice)| slice)
        .collect()
}

fn is_effectively_silent(samples: &[f32]) -> bool {
    samples.iter().all(|&s| s.abs() < 1e-4)
}

/// Transcribe an offline audio or video file using a locally downloaded STT model (`ParakeetV3`
/// or `WhisperTurbo`), preserving per-segment cue timestamps (`start_secs`, `end_secs`, `text`)
/// alongside the combined plain text. Loads model weights only for the duration of this call
/// (0 MB idle RAM) and tears down any spawned `whisper-server` cleanly before returning.
pub fn transcribe_media_file_timed(
    path: &Path,
    preferred: TranscriptionProvider,
) -> std::result::Result<TimedTranscription, String> {
    let Some(provider) = resolve_local_file_provider(preferred) else {
        // A downloaded Parakeet model that only lacks its runtime is the more useful thing to report.
        if detect_provider_setup(TranscriptionProvider::ParakeetV3).model_ready {
            onnx_runtime::locate()?;
        }
        return Err(
            "No local transcription model is downloaded yet. Download Parakeet v3 or Whisper Turbo in Preferences → Audio & Video."
                .to_owned(),
        );
    };

    let samples = extract_audio_16k_mono(path)?;
    if samples.is_empty() || is_effectively_silent(&samples) {
        return Ok(TimedTranscription {
            provider,
            text: String::new(),
            cues: Vec::new(),
        });
    }

    if !provider.is_local() {
        return Err(
            "Slack built-in provider does not support offline file transcription.".to_owned(),
        );
    }

    let chunks = chunk_audio_for_transcription_with_offsets(&samples);
    let setup = detect_provider_setup(provider);
    let server_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let cancel_startup = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut backend = init_stt_backend(provider, &setup, server_child, cancel_startup)?;

    let mut parts: Vec<String> = Vec::with_capacity(chunks.len());
    let mut cues: Vec<TranscriptCue> = Vec::new();
    for (idx, (start_sample, chunk)) in chunks.into_iter().enumerate() {
        if is_effectively_silent(chunk) {
            continue;
        }
        let offset_secs = start_sample as f64 / TARGET_RATE as f64;
        if let Some((_, text, chunk_cues)) =
            backend.transcribe_timed(idx as u64 + 1, chunk, offset_secs)?
        {
            if !chunk_cues.is_empty() {
                parts.push(TranscriptCue::plain_text(&chunk_cues));
                cues.extend(chunk_cues);
            } else if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    drop(backend);

    let text = if !cues.is_empty() {
        TranscriptCue::plain_text(&cues)
    } else {
        parts.join(" ")
    };
    Ok(TimedTranscription {
        provider,
        text,
        cues,
    })
}

/// Transcribe an offline audio or video file using a locally downloaded STT model (`ParakeetV3`
/// or `WhisperTurbo`). Loads model weights only for the duration of this call (0 MB idle RAM) and
/// tears down any spawned `whisper-server` cleanly before returning.
pub fn transcribe_media_file(
    path: &Path,
    preferred: TranscriptionProvider,
) -> std::result::Result<(TranscriptionProvider, String), String> {
    let timed = transcribe_media_file_timed(path, preferred)?;
    Ok((timed.provider, timed.text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_index_round_trip_and_tags() {
        for prov in [
            TranscriptionProvider::SlackBuiltIn,
            TranscriptionProvider::ParakeetV3,
            TranscriptionProvider::WhisperTurbo,
        ] {
            assert_eq!(TranscriptionProvider::from_index(prov.to_index()), prov);
        }
        assert!(!TranscriptionProvider::SlackBuiltIn.is_local());
        assert!(TranscriptionProvider::ParakeetV3.is_local());
        assert!(TranscriptionProvider::WhisperTurbo.is_local());
        assert_eq!(
            TranscriptionProvider::ParakeetV3.source_tag(),
            "parakeet-v3"
        );
    }

    #[test]
    fn detect_spoken_lang_handles_swedish_english_and_code_switching() {
        assert_eq!(
            detect_spoken_lang("Hej allihopa, vi behöver kolla på mötet imorgon"),
            Some("sv")
        );
        assert_eq!(
            detect_spoken_lang("Let's deploy the release and check what happens next"),
            Some("en")
        );
        assert_eq!(
            detect_spoken_lang("Vi kan göra en deploy av checkout-order idag"),
            Some("sv")
        );
        assert_eq!(detect_spoken_lang("   "), None);
    }

    #[test]
    fn normalize_lang_tag_strips_region_and_auto() {
        assert_eq!(normalize_lang_tag(Some("sv-SE")), Some("sv".into()));
        assert_eq!(normalize_lang_tag(Some("en_US")), Some("en".into()));
        assert_eq!(normalize_lang_tag(Some("auto")), None);
        assert_eq!(normalize_lang_tag(None), None);
    }

    #[test]
    fn vad_segmenter_frames_utterance_and_encodes_valid_wav() {
        let mut vad = VadSegmenter::new();
        assert!(
            vad.resampler.is_some(),
            "48k->16k RateConverter must initialize"
        );
        let voiced = vec![0.12f32; 960];
        let silent = vec![0.0f32; 960];

        assert!(vad.push_48k(&silent).is_none());
        for _ in 0..25 {
            assert!(vad.push_48k(&voiced).is_none());
        }
        // Short utterance (<8s) waits 1000 ms (50 frames) before flushing, so 35 frames (700 ms)
        // of mid-sentence thinking pause must not split it prematurely.
        for _ in 0..35 {
            assert!(
                vad.push_48k(&silent).is_none(),
                "700ms pause in short utterance must not flush early"
            );
        }
        let mut emitted = None;
        for _ in 0..25 {
            if let Some(samples) = vad.push_48k(&silent) {
                emitted = Some(samples);
                break;
            }
        }
        let samples = emitted.expect("utterance should flush after 1000ms trailing silence");
        assert!(samples.len() >= MIN_SPEECH_SAMPLES);

        let wav = encode_wav_16khz_mono_f32(&samples);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + samples.len() * 2);
    }

    #[test]
    fn vad_segmenter_preserves_pre_roll_hysteresis_and_adaptive_silence() {
        let mut vad = VadSegmenter::new();
        // 1) Feed 200 ms (10 frames) of quiet unvoiced consonant lead-in (~0.010 RMS, below
        //    SPEECH_START_RMS=0.015) before loud vowel onset. Pre-roll must preserve it.
        let quiet_lead = vec![0.010f32; 960];
        for _ in 0..10 {
            assert!(vad.push_48k(&quiet_lead).is_none());
            assert!(!vad.is_in_speech());
        }
        let loud = vec![0.15f32; 960];
        for _ in 0..25 {
            assert!(vad.push_48k(&loud).is_none());
        }
        assert!(vad.is_in_speech());

        // 2) Hysteresis: quiet syllables at 0.010 RMS (between SPEECH_HOLD_RMS=0.008 and
        //    SPEECH_START_RMS=0.015) must keep speech active even for 1.5s without flushing.
        for _ in 0..75 {
            assert!(
                vad.push_48k(&quiet_lead).is_none(),
                "quiet syllable above hold threshold must not count as silence"
            );
        }

        let flushed = vad.flush().expect("buffered utterance must flush");
        // Leading samples should contain the preserved quiet pre-roll (~0.010), not jump straight
        // to loud onset.
        let lead_rms = compute_rms_mono(&flushed[320..320 * 8]);
        assert!(
            lead_rms > 0.005 && lead_rms < 0.02,
            "expected preserved ~0.010 pre-roll lead-in, got rms={lead_rms}"
        );

        // 3) Adaptive silence window: once >= 8s is buffered (420 frames = 8.4s), a 700ms pause
        //    (35 frames) must flush promptly at the 650ms threshold.
        for _ in 0..420 {
            assert!(vad.push_48k(&loud).is_none());
        }
        let silent = vec![0.0f32; 960];
        let mut long_emitted = None;
        for _ in 0..35 {
            if let Some(samples) = vad.push_48k(&silent) {
                long_emitted = Some(samples);
                break;
            }
        }
        assert!(
            long_emitted.is_some(),
            "utterance >= 8s must flush after 650ms trailing silence"
        );
    }

    #[test]
    fn vad_segmenter_anti_aliases_high_frequencies_while_passing_speech_band() {
        let mut vad_hi = VadSegmenter::new();
        // 12 kHz sine wave at 48 kHz (above 8 kHz Nyquist of 16 kHz target): an anti-aliased
        // resampler must heavily attenuate it so it never triggers VAD or aliases into 4 kHz.
        let mut phase = 0usize;
        for _ in 0..40 {
            let frame: Vec<f32> = (0..960)
                .map(|_| {
                    let s =
                        (phase as f32 * 12_000.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.4;
                    phase += 1;
                    s
                })
                .collect();
            assert!(vad_hi.push_48k(&frame).is_none());
        }
        assert!(
            !vad_hi.is_in_speech(),
            "12 kHz out-of-band tone must be attenuated by anti-aliasing filter"
        );

        // 1 kHz speech-band sine wave at 48 kHz passes with full amplitude (~0.283 RMS).
        let mut vad_speech = VadSegmenter::new();
        phase = 0;
        for _ in 0..30 {
            let frame: Vec<f32> = (0..960)
                .map(|_| {
                    let s = (phase as f32 * 1_000.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.4;
                    phase += 1;
                    s
                })
                .collect();
            assert!(vad_speech.push_48k(&frame).is_none());
        }
        let speech = vad_speech
            .flush()
            .expect("1 kHz speech-band tone must pass cleanly");
        let mid = &speech[speech.len() / 4..speech.len() * 3 / 4];
        let rms = compute_rms_mono(mid);
        assert!(
            rms > 0.24 && rms < 0.32,
            "expected ~0.283 RMS for 1 kHz passband tone, got {rms}"
        );
    }

    #[test]
    fn vad_router_debounces_remote_speaker_flicker_and_splits_sustained_handoff() {
        let mut router = VadRouter::new();
        let mut emitted: Vec<QueuedUtterance> = Vec::new();
        let voiced = vec![0.15f32; 960];
        let silent = vec![0.0f32; 960];
        let alice = UserId::from("U_ALICE");
        let bob = UserId::from("U_BOB");
        let fallback = UserId::from("U0REMOTE");

        // Alice speaks for 600 ms (30 frames).
        for _ in 0..30 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: alice.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        // Brief 160 ms (8 frames < 300 ms) flicker to Bob, then back to Alice: must NOT split!
        for _ in 0..8 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: bob.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        for _ in 0..10 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: alice.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        assert!(
            emitted.is_empty(),
            "brief <300ms speaker flicker must not split Alice mid-sentence"
        );

        // Sustained 400 ms (20 frames >= 300 ms) handoff to Bob: must flush Alice and keep Bob's
        // onset buffered under Bob.
        for _ in 0..25 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: bob.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        assert_eq!(emitted.len(), 1, "sustained handoff must emit Alice once");
        assert_eq!(emitted[0].speaker, alice);
        assert!(emitted[0].samples_16k.len() >= MIN_SPEECH_SAMPLES);

        // Bob finishes with trailing silence where active_remote_speaker resets to "U0REMOTE":
        // attribution must stay Bob.
        for _ in 0..60 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: fallback.clone(),
                    pcm_48k: silent.clone(),
                },
                |u| emitted.push(u),
            );
        }
        assert_eq!(emitted.len(), 2, "Bob must flush after trailing silence");
        assert_eq!(emitted[1].speaker, bob);
        // Bob spoke 25 frames (500ms = 8000 samples @ 16k) + trailing pad: nothing clipped at onset.
        assert!(emitted[1].samples_16k.len() >= 8_000);
    }

    #[test]
    fn vad_router_does_not_bleed_stale_speaker_across_silence_or_late_metadata() {
        let mut router = VadRouter::new();
        let mut emitted: Vec<QueuedUtterance> = Vec::new();
        let voiced = vec![0.15f32; 960];
        let silent = vec![0.0f32; 960];
        let alice = UserId::from("U_ALICE");
        let bob = UserId::from("U_BOB");
        let fallback = UserId::from("U0REMOTE");

        // 1. Bob speaks and finishes cleanly.
        for _ in 0..30 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: bob.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        for _ in 0..60 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: fallback.clone(),
                    pcm_48k: silent.clone(),
                },
                |u| emitted.push(u),
            );
        }
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].speaker, bob);

        // 2. After silence, Alice starts speaking 160 ms BEFORE Chime's AUDIO_METADATA updates
        //    active_remote_speaker (so her first 8 frames arrive tagged U0REMOTE), then speaks
        //    only 240 ms (12 frames < 300 ms handoff debounce) before trailing silence drops
        //    active_remote_speaker back to U0REMOTE. Must be attributed to Alice, NEVER Bob!
        for _ in 0..8 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: fallback.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        for _ in 0..12 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: alice.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        for _ in 0..60 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: fallback.clone(),
                    pcm_48k: silent.clone(),
                },
                |u| emitted.push(u),
            );
        }
        assert_eq!(emitted.len(), 2);
        assert_eq!(
            emitted[1].speaker, alice,
            "late AUDIO_METADATA on a short turn must attribute to Alice, not stale Bob"
        );

        // 3. Even if stale Bob metadata lingered for 100 ms (5 frames < MIN_SPEECH_SAMPLES) right
        //    at onset before Alice's metadata took over for 400 ms (20 frames), Alice must own
        //    the entire utterance without emitting a bogus Bob fragment or dropping her onset.
        for _ in 0..5 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: bob.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        for _ in 0..20 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: alice.clone(),
                    pcm_48k: voiced.clone(),
                },
                |u| emitted.push(u),
            );
        }
        for _ in 0..60 {
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: fallback.clone(),
                    pcm_48k: silent.clone(),
                },
                |u| emitted.push(u),
            );
        }
        assert_eq!(emitted.len(), 3, "stale <400ms onset must not split");
        assert_eq!(emitted[2].speaker, alice);
    }

    #[test]
    fn stt_repetition_cleanup_and_live_caption_echo_filter() {
        assert_eq!(
            clean_stt_repetitions("I think we should I think we should ship it."),
            "I think we should ship it."
        );
        assert_eq!(
            clean_stt_repetitions("the the meeting is working working great"),
            "the meeting is working great"
        );
        assert_eq!(clean_stt_repetitions("yes yes yes yes"), "yes");
        assert_eq!(clean_stt_repetitions("ja, ja"), "ja, ja");
        assert_eq!(clean_stt_repetitions("ja, ja, ja"), "ja, ja");

        let mut filter = LiveCaptionFilter::default();
        let me = UserId::from("U_ME");
        let bob = UserId::from("U_BOB");

        // 1. Local speaker says a sentence -> accepted.
        assert_eq!(
            filter.filter(true, &me, "Let's deploy the fix today.", 10_000),
            Some("Let's deploy the fix today.".into())
        );
        // 2. 400 ms later, Bob's leaky mic echoes the same words back on the remote stream ->
        //    suppressed instead of repeating and showing up under Bob!
        assert_eq!(
            filter.filter(false, &bob, "Let's deploy the fix today.", 10_400),
            None
        );
        // 3. Same speaker boundary overlap within 4 s strips the repeated trailing words.
        assert_eq!(
            filter.filter(
                true,
                &me,
                "the fix today and check metrics afterwards.",
                12_000
            ),
            Some("and check metrics afterwards.".into())
        );
        // 4. Genuine remote reply from Bob passes through cleanly.
        assert_eq!(
            filter.filter(false, &bob, "Sounds good to me.", 13_000),
            Some("Sounds good to me.".into())
        );
    }

    #[test]
    fn parse_whisper_json_handles_cli_and_server_shapes() {
        let sv_cli = r#"{
            "result": { "language": "sv" },
            "transcription": [
                { "text": " [BLANK_AUDIO] " },
                { "text": " Vi tar det i morgon bitti." }
            ]
        }"#;
        assert_eq!(
            parse_whisper_json(sv_cli),
            Some((Some("sv".into()), "Vi tar det i morgon bitti.".into()))
        );

        let en_server = r#"{ "language": "english", "text": " Sounds good, let's ship it." }"#;
        assert_eq!(
            parse_whisper_json(en_server),
            Some((Some("english".into()), "Sounds good, let's ship it.".into()))
        );

        let blank_only =
            r#"{ "result": { "language": "en" }, "transcription": [{ "text": "[BLANK_AUDIO]" }] }"#;
        assert_eq!(parse_whisper_json(blank_only), None);
    }

    #[test]
    fn parse_whisper_json_cues_extracts_cli_and_server_timestamps_with_offset() {
        let cli_json = r#"{
            "result": { "language": "en" },
            "transcription": [
                { "offsets": { "from": 0, "to": 1800 }, "text": " First sentence." },
                { "offsets": { "from": 1800, "to": 3200 }, "text": " [MUSIC] " },
                { "timestamps": { "from": "00:00:03,200", "to": "00:00:05,700" }, "text": " Second sentence." }
            ]
        }"#;
        let (lang, text, cues) =
            parse_whisper_json_cues(cli_json, 20.0, 6.0).expect("parse whisper-cli JSON");
        assert_eq!(lang.as_deref(), Some("en"));
        assert_eq!(text, "First sentence. Second sentence.");
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_secs - 20.0).abs() < 1e-6);
        assert!((cues[0].end_secs - 21.8).abs() < 1e-6);
        assert_eq!(cues[0].text, "First sentence.");
        assert!((cues[1].start_secs - 23.2).abs() < 1e-6);
        assert!((cues[1].end_secs - 25.7).abs() < 1e-6);
        assert_eq!(cues[1].text, "Second sentence.");

        let server_verbose = r#"{
            "language": "sv",
            "segments": [
                { "start": 0.25, "end": 2.5, "text": " Hej alla!" },
                { "start": 2.5, "end": 5.0, "text": " Nu kör vi." }
            ]
        }"#;
        let (lang, text, cues) =
            parse_whisper_json_cues(server_verbose, 10.0, 5.0).expect("parse whisper-server JSON");
        assert_eq!(lang.as_deref(), Some("sv"));
        assert_eq!(text, "Hej alla! Nu kör vi.");
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_secs - 10.25).abs() < 1e-6);
        assert!((cues[0].end_secs - 12.5).abs() < 1e-6);
        assert!((cues[1].start_secs - 12.5).abs() < 1e-6);
        assert!((cues[1].end_secs - 15.0).abs() < 1e-6);

        let plain_only = r#"{ "language": "en", "text": "Fallback line" }"#;
        let (_, _, cues) = parse_whisper_json_cues(plain_only, 4.0, 3.0).expect("fallback cue");
        assert_eq!(cues.len(), 1);
        assert!((cues[0].start_secs - 4.0).abs() < 1e-6);
        assert!((cues[0].end_secs - 7.0).abs() < 1e-6);
        assert_eq!(cues[0].text, "Fallback line");
    }

    #[test]
    fn parakeet_segments_and_chunk_offsets_preserve_timestamps() {
        let res = transcribe_rs::TranscriptionResult {
            text: "Hello world. Ship it.".into(),
            segments: Some(vec![
                transcribe_rs::TranscriptionSegment {
                    start: 0.2,
                    end: 1.4,
                    text: "Hello world.".into(),
                },
                transcribe_rs::TranscriptionSegment {
                    start: 1.5,
                    end: 2.9,
                    text: "Ship it.".into(),
                },
            ]),
        };
        let cues = parakeet_segments_to_cues(&res, 25.0, 4.0);
        assert_eq!(cues.len(), 2);
        assert!((cues[0].start_secs - 25.2).abs() < 1e-4);
        assert!((cues[0].end_secs - 26.4).abs() < 1e-4);
        assert!((cues[1].start_secs - 26.5).abs() < 1e-4);
        assert!((cues[1].end_secs - 27.9).abs() < 1e-4);

        // 40 seconds of audio splits into 2 chunks with contiguous sample offsets.
        let samples = vec![0.1f32; TARGET_RATE * 40];
        let chunks = chunk_audio_for_transcription_with_offsets(&samples);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, 0);
        assert_eq!(chunks[1].0, chunks[0].1.len());
        assert_eq!(chunks[0].1.len() + chunks[1].1.len(), samples.len());
    }

    #[test]
    fn extract_audio_16k_mono_decodes_16khz_and_44100hz_wav() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();

        // 1) 1.0s 16 kHz mono 440 Hz sine wave WAV.
        let pcm_16k: Vec<i16> = (0..16_000)
            .map(|i| {
                ((i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 16_000.0) as i16
            })
            .collect();
        let wav_16k = crate::clips::encode_wav_pcm16(&pcm_16k, 16_000, 1);
        let path_16k = dir.join(format!("slackless-extract-16k-{pid}.wav"));
        std::fs::write(&path_16k, &wav_16k).expect("write 16k WAV");

        let extracted_16k = extract_audio_16k_mono(&path_16k).expect("extract 16k WAV");
        let _ = std::fs::remove_file(&path_16k);
        assert!(
            (extracted_16k.len() as isize - 16_000).abs() <= 256,
            "expected ~16000 samples, got {}",
            extracted_16k.len()
        );
        let rms_16k =
            (extracted_16k.iter().map(|&s| s * s).sum::<f32>() / extracted_16k.len() as f32).sqrt();
        assert!(
            rms_16k > 0.2 && rms_16k < 0.6,
            "expected ~0.35 RMS for 16k sine, got {rms_16k}"
        );

        // 2) 1.0s 44.1 kHz stereo 440 Hz sine wave WAV -> downmixed & resampled to 16 kHz mono.
        let mut pcm_44k_stereo = Vec::with_capacity(44_100 * 2);
        for i in 0..44_100 {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 16_000.0) as i16;
            pcm_44k_stereo.push(s);
            pcm_44k_stereo.push(s);
        }
        let wav_44k = crate::clips::encode_wav_pcm16(&pcm_44k_stereo, 44_100, 2);
        let path_44k = dir.join(format!("slackless-extract-44k-{pid}.wav"));
        std::fs::write(&path_44k, &wav_44k).expect("write 44.1k stereo WAV");

        let extracted_44k = extract_audio_16k_mono(&path_44k).expect("extract 44.1k stereo WAV");
        let _ = std::fs::remove_file(&path_44k);
        assert!(
            (extracted_44k.len() as isize - 16_000).abs() <= 512,
            "expected ~16000 resampled samples, got {}",
            extracted_44k.len()
        );
        let rms_44k =
            (extracted_44k.iter().map(|&s| s * s).sum::<f32>() / extracted_44k.len() as f32).sqrt();
        assert!(
            rms_44k > 0.2 && rms_44k < 0.6,
            "expected ~0.35 RMS for 44.1k stereo sine, got {rms_44k}"
        );

        // 3) Pure-Rust WAV fallback decoder matches on 44.1 kHz stereo directly.
        let fallback_44k = decode_wav_bytes_to_16k_mono(&wav_44k).expect("pure-Rust WAV decode");
        assert_eq!(fallback_44k.len(), 16_000);

        // 4) ...and reads 24-bit PCM (written as WAVE_FORMAT_EXTENSIBLE) at the same scale.
        let spec_24 = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut wav_24 = std::io::Cursor::new(Vec::new());
        let mut writer = hound::WavWriter::new(&mut wav_24, spec_24).unwrap();
        for &s in &pcm_16k {
            writer.write_sample(i32::from(s) << 8).unwrap();
        }
        writer.finalize().unwrap();
        let decoded_24 = decode_wav_bytes_to_16k_mono(wav_24.get_ref()).expect("24-bit WAV decode");
        assert_eq!(decoded_24.len(), pcm_16k.len());
        assert!((decoded_24[100] - f32::from(pcm_16k[100]) / 32_768.0).abs() < 1e-6);
        let missing = dir.join(format!("slackless-extract-missing-{pid}.wav"));
        assert!(extract_audio_16k_mono(&missing).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn extract_audio_16k_mono_decodes_aac_h264_mp4_and_rejects_silent_video() {
        use crate::clips::{encode_wav_pcm16, mux_h264_aac_mp4, mux_h264_mp4, parse_adts_frames};
        use crate::video::H264VideoEncoder;

        let dir = std::env::temp_dir();
        let pid = std::process::id();

        // Build 1.0s of H.264 video frames.
        let w = 160usize;
        let h = 96usize;
        let fps = 12u32;
        let mut enc = H264VideoEncoder::new_screen().expect("openh264 encoder");
        let rgb = vec![128u8; w * h * 3];
        let frames: Vec<Vec<u8>> = (0..12)
            .map(|_| enc.encode_rgb(&rgb, w, h).expect("encode H.264"))
            .collect();

        // 1) Silent H.264-only MP4 has no audio track -> returns Err cleanly.
        let silent_mp4 = mux_h264_mp4(w as u32, h as u32, fps, &frames).expect("mux silent MP4");
        let silent_path = dir.join(format!("slackless-extract-silent-{pid}.mp4"));
        std::fs::write(&silent_path, &silent_mp4).expect("write silent MP4");
        assert!(
            extract_audio_16k_mono(&silent_path).is_err(),
            "video without audio track should fail cleanly"
        );
        let _ = std::fs::remove_file(&silent_path);

        // 2) H.264 + AAC MP4 decoded natively via macOS AVAssetReader.
        let tone_pcm: Vec<i16> = (0..48_000)
            .map(|i| {
                ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 14_000.0) as i16
            })
            .collect();
        let wav_bytes = encode_wav_pcm16(&tone_pcm, 48_000, 1);
        let adts_bytes = crate::backend::platform_backend()
            .transcode_wav_to_aac(&wav_bytes, crate::backend::AacOutputFormat::Adts)
            .expect("transcode tone WAV to ADTS AAC");
        let aac_track = parse_adts_frames(&adts_bytes).expect("parse ADTS AAC frames");

        let av_mp4 = mux_h264_aac_mp4(w as u32, h as u32, fps, &frames, Some(&aac_track))
            .expect("mux A/V MP4");
        let av_path = dir.join(format!("slackless-extract-av-{pid}.mp4"));
        std::fs::write(&av_path, &av_mp4).expect("write A/V MP4");

        let samples = extract_audio_16k_mono(&av_path).expect("extract audio from H.264+AAC MP4");
        let _ = std::fs::remove_file(&av_path);
        assert!(
            samples.len() >= 14_000 && samples.len() <= 18_500,
            "expected ~16000 samples (~1.0s), got {}",
            samples.len()
        );
        let rms = (samples.iter().map(|&s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        assert!(
            rms > 0.15 && rms < 0.6,
            "expected audible 440 Hz tone from AAC track, got rms={rms}"
        );
    }

    #[test]
    fn chunk_audio_for_transcription_respects_max_len_and_prefers_silence() {
        assert!(chunk_audio_for_transcription(&[]).is_empty());

        // Short audio (<= 28s) stays a single chunk.
        let short = vec![0.25f32; TARGET_RATE * 10];
        let short_chunks = chunk_audio_for_transcription(&short);
        assert_eq!(short_chunks.len(), 1);
        assert_eq!(short_chunks[0].len(), short.len());

        // 50s audio with a clear 1s silence gap at 23s..24s: split must land inside 23s..24s.
        let mut with_gap = vec![0.3f32; TARGET_RATE * 50];
        let gap_start = TARGET_RATE * 23;
        let gap_end = TARGET_RATE * 24;
        with_gap[gap_start..gap_end].fill(0.0);

        let gap_chunks = chunk_audio_for_transcription(&with_gap);
        assert_eq!(gap_chunks.len(), 2);
        assert!(
            gap_chunks[0].len() >= gap_start && gap_chunks[0].len() <= gap_end,
            "expected first split inside 23s..24s silence ({gap_start}..{gap_end}), got {}",
            gap_chunks[0].len()
        );
        assert_eq!(
            gap_chunks.iter().map(|c| c.len()).sum::<usize>(),
            with_gap.len()
        );
        for chunk in &gap_chunks {
            assert!(!chunk.is_empty());
            assert!(chunk.len() <= MAX_CHUNK_SAMPLES);
        }

        // 75s continuous speech -> lossless partitioning, every chunk <= 28s.
        let continuous: Vec<f32> = (0..TARGET_RATE * 75)
            .map(|i| (i as f32 * 0.01).sin() * 0.4)
            .collect();
        let cont_chunks = chunk_audio_for_transcription(&continuous);
        assert!(cont_chunks.len() >= 3);
        let mut rebuilt = Vec::with_capacity(continuous.len());
        for chunk in &cont_chunks {
            assert!(!chunk.is_empty());
            assert!(chunk.len() <= MAX_CHUNK_SAMPLES);
            rebuilt.extend_from_slice(chunk);
        }
        assert_eq!(rebuilt, continuous);
    }

    #[test]
    fn decode_wav_rejects_out_of_range_sample_rates_and_caps_bogus_data_chunk_size() {
        // Minimal 44-byte PCM WAV header with custom sample_rate and declared data chunk size.
        let make_wav = |sample_rate: u32, declared_data_bytes: u32| {
            let mut buf = Vec::with_capacity(44);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&36u32.to_le_bytes());
            buf.extend_from_slice(b"WAVE");
            buf.extend_from_slice(b"fmt ");
            buf.extend_from_slice(&16u32.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
            buf.extend_from_slice(&1u16.to_le_bytes()); // mono
            buf.extend_from_slice(&sample_rate.to_le_bytes());
            buf.extend_from_slice(&sample_rate.to_le_bytes()); // byte rate
            buf.extend_from_slice(&1u16.to_le_bytes()); // block align
            buf.extend_from_slice(&8u16.to_le_bytes()); // 8-bit
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&declared_data_bytes.to_le_bytes());
            buf
        };

        // 1. sample_rate < 8000 (e.g. 5 Hz -> sample_rate / 10 == 0) must return Err, not panic.
        assert!(decode_wav_bytes_to_16k_mono(&make_wav(5, 16)).is_err());
        // 2. Huge bogus sample_rate must return Err, not OOM in FFT planning.
        assert!(decode_wav_bytes_to_16k_mono(&make_wav(1_000_000_007, 16)).is_err());
        // 3. Valid sample_rate with declared data_len = u32::MAX (16 GiB if trusted) must NOT OOM.
        let samples = decode_wav_bytes_to_16k_mono(&make_wav(16_000, u32::MAX)).unwrap();
        assert!(samples.is_empty());
    }

    #[test]
    fn vad_segmenter_flush_emits_speech_on_mute_and_resampler_flushes_tail_samples() {
        // 1. VadSegmenter::flush() emits an in-progress utterance (>= 400ms) immediately when
        //    muted or when a speaker switches, and resets internal state so a second flush is None.
        let mut vad = VadSegmenter::new();
        let voiced_20ms: Vec<f32> = (0..960)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.25)
            .collect();
        for _ in 0..30 {
            assert!(vad.push_48k(&voiced_20ms).is_none());
        }
        let flushed = vad
            .flush()
            .expect("600ms buffered speech must emit on flush");
        assert!(flushed.len() >= MIN_SPEECH_SAMPLES);
        assert!(
            vad.flush().is_none(),
            "second flush after reset must return None"
        );

        // 2. 48 kHz -> 16 kHz WAV resampling flushes the RateConverter tail so 1.0s audio retains
        //    at least 15,800 of the expected 16,000 samples (no truncated trailing words).
        let pcm_48k: Vec<i16> = (0..48_000)
            .map(|i| {
                ((i as f32 * 300.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16
            })
            .collect();
        let wav = crate::clips::encode_wav_pcm16(&pcm_48k, 48_000, 1);
        let decoded = decode_wav_bytes_to_16k_mono(&wav).expect("48k WAV decode");
        assert!(
            decoded.len() >= 15_800 && decoded.len() <= 16_200,
            "expected ~16000 samples after tail flush, got {}",
            decoded.len()
        );
    }

    #[test]
    fn live_caption_filter_trims_overlap_past_leading_punctuation_tokens() {
        let mut filter = LiveCaptionFilter::default();
        let speaker = UserId::from("U1");
        assert_eq!(
            filter.filter(false, &speaker, "I think we should", 1_000),
            Some("I think we should".to_owned())
        );
        // Leading punctuation token `"-"` normalizes to empty; overlap is 2 words ("we", "should")
        // so the filter must advance past `"-", "we", "should"` and emit only `"ship today"`.
        assert_eq!(
            filter.filter(false, &speaker, "- we should ship today", 2_000),
            Some("ship today".to_owned())
        );

        // 1-word overlap after a short (<4-word) utterance must NOT be dropped.
        assert_eq!(
            filter.filter(true, &speaker, "Sure thing.", 10_000),
            Some("Sure thing.".to_owned())
        );
        assert_eq!(
            filter.filter(true, &speaker, "Thing!", 11_000),
            Some("Thing!".to_owned())
        );
    }

    #[test]
    fn parakeet_segments_to_cues_filters_artifacts_clamps_times_and_uses_text_fallback() {
        use transcribe_rs::{TranscriptionResult, TranscriptionSegment};

        let with_segments = TranscriptionResult {
            text: "ignored when segments present".into(),
            segments: Some(vec![
                TranscriptionSegment {
                    start: -1.0,
                    end: -0.5,
                    text: "  Hello team ".into(),
                },
                TranscriptionSegment {
                    start: 1.0,
                    end: 2.0,
                    text: "[BLANK_AUDIO]".into(),
                },
                TranscriptionSegment {
                    start: 2.5,
                    end: 1.0, // end < start must clamp to start
                    text: "ship it".into(),
                },
            ]),
        };
        let cues = parakeet_segments_to_cues(&with_segments, 10.0, 5.0);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Hello team");
        assert_eq!(cues[0].start_secs, 10.0);
        assert_eq!(cues[0].end_secs, 10.0);
        assert_eq!(cues[1].text, "ship it");
        assert_eq!(cues[1].start_secs, 12.5);
        assert_eq!(cues[1].end_secs, 12.5);

        // When all segments are artifacts or missing, fall back to res.text spanning chunk_dur_secs.
        let fallback_res = TranscriptionResult {
            text: "  Fallback sentence. ".into(),
            segments: Some(vec![TranscriptionSegment {
                start: 0.0,
                end: 1.0,
                text: "   ".into(),
            }]),
        };
        let fb = parakeet_segments_to_cues(&fallback_res, -5.0, 4.5);
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0].text, "Fallback sentence.");
        assert_eq!(fb[0].start_secs, 0.0);
        assert_eq!(fb[0].end_secs, 4.5);
    }

    #[test]
    fn vad_router_local_flush_sentinel_and_flush_all_and_model_discovery_behave_accurately() {
        let mut router = VadRouter::new();
        let voiced_20ms: Vec<f32> = (0..960)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.25)
            .collect();
        let mut emitted = Vec::new();

        // Push 500ms of local speech, then explicit empty-PCM flush sentinel -> emits local utterance.
        for _ in 0..25 {
            router.push(
                TranscribeChunk {
                    is_local: true,
                    speaker: UserId::from("U0ME"),
                    pcm_48k: voiced_20ms.clone(),
                },
                |u| emitted.push(u),
            );
        }
        router.push(
            TranscribeChunk {
                is_local: true,
                speaker: UserId::from("U0ME"),
                pcm_48k: Vec::new(),
            },
            |u| emitted.push(u),
        );
        assert_eq!(emitted.len(), 1);
        assert!(emitted[0].is_local);
        assert_eq!(emitted[0].speaker, UserId::from("U0ME"));
        assert!(!is_effectively_silent(&emitted[0].samples_16k));
        assert!(is_effectively_silent(&vec![0.0f32; 1600]));

        // Buffer both local and remote speech, then flush_all emits both with resolved speakers.
        emitted.clear();
        for _ in 0..25 {
            router.push(
                TranscribeChunk {
                    is_local: true,
                    speaker: UserId::from("U0ME"),
                    pcm_48k: voiced_20ms.clone(),
                },
                |u| emitted.push(u),
            );
            router.push(
                TranscribeChunk {
                    is_local: false,
                    speaker: UserId::from("U0ALICE"),
                    pcm_48k: voiced_20ms.clone(),
                },
                |u| emitted.push(u),
            );
        }
        router.flush_all(|u| emitted.push(u));
        assert_eq!(emitted.len(), 2);
        assert!(
            emitted
                .iter()
                .any(|u| u.is_local && u.speaker == UserId::from("U0ME"))
        );
        assert!(
            emitted
                .iter()
                .any(|u| !u.is_local && u.speaker == UserId::from("U0ALICE"))
        );

        // find_whisper_model prefers explicit custom path, then preferred names, then skips `.en.`.
        let dir = std::env::temp_dir().join(format!(
            "slackless-whisper-model-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp model dir");
        let en_only = dir.join("ggml-custom.en.bin");
        let multi = dir.join("ggml-custom.bin");
        std::fs::write(&en_only, b"en").expect("write en model");
        std::fs::write(&multi, b"multi").expect("write multi model");
        assert_eq!(find_whisper_model(None, &dir), Some(multi.clone()));
        assert_eq!(
            find_whisper_model(Some(en_only.to_str().expect("utf8")), &dir),
            Some(en_only)
        );
        let preferred = dir.join("ggml-tiny.bin");
        std::fs::write(&preferred, b"tiny").expect("write preferred model");
        assert_eq!(find_whisper_model(None, &dir), Some(preferred));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_on_http_and_offline_audio_helpers_cover_runtime_and_edge_cases() {
        // 1. block_on_http works outside Tokio, inside current_thread Tokio, and inside multi_thread Tokio.
        assert_eq!(block_on_http(async { 40 + 2 }), 42);
        let ct = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread rt");
        assert_eq!(ct.block_on(async { block_on_http(async { 7 * 6 }) }), 42);
        let mt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("multi_thread rt");
        assert_eq!(mt.block_on(async { block_on_http(async { 21 * 2 }) }), 42);

        // 2. Non-local SlackBuiltIn rejects download and deletes 0 bytes without touching disk.
        assert!(download_provider_model(TranscriptionProvider::SlackBuiltIn, |_| {}).is_err());
        assert_eq!(
            delete_provider_model(TranscriptionProvider::SlackBuiltIn).expect("noop delete"),
            0
        );

        // 3. Spoken language detection, resampling edge cases, and WAV decode validation.
        assert_eq!(detect_spoken_lang("   "), None);
        assert_eq!(detect_spoken_lang("12345"), None);
        assert_eq!(
            detect_spoken_lang("Vi ska träffas på kontoret idag"),
            Some("sv")
        );
        assert_eq!(
            detect_spoken_lang("Let's deploy the release to production"),
            Some("en")
        );
        // Fallback decimation (resampler = None) averages 3-sample chunks and clamps NaN/bounds.
        let mut seg = VadSegmenter {
            resampler: None,
            ..Default::default()
        };
        seg.resample_48k_to_16k(&[0.3, 0.6, 0.9, f32::NAN, 0.0, 0.0]);
        assert_eq!(seg.scratch_16k.len(), 2);
        assert!((seg.scratch_16k[0] - 0.6).abs() < 1e-5);
        assert_eq!(seg.scratch_16k[1], 0.0);
        // Oversized pre-roll keeps only the trailing PRE_ROLL_SAMPLES.
        seg.push_pre_roll(&vec![0.25; PRE_ROLL_SAMPLES + 100]);
        assert_eq!(seg.pre_roll.len(), PRE_ROLL_SAMPLES);
        assert!(decode_wav_bytes_to_16k_mono(b"not a wav file").is_err());

        // Stereo 48 kHz WAV (200 ms) round-trips to 16 kHz mono samples.
        let stereo_pcm: Vec<i16> = (0..9_600)
            .flat_map(|i| {
                let s =
                    ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16;
                [s, s]
            })
            .collect();
        let wav = crate::clips::encode_wav_pcm16(&stereo_pcm, 48_000, 2);
        let mono_16k = decode_wav_bytes_to_16k_mono(&wav).expect("decode stereo 48k wav");
        assert_eq!(mono_16k.len(), 3_200);
        assert!(!is_effectively_silent(&mono_16k));

        // Default TranscriptionProvider is SlackBuiltIn.
        assert_eq!(
            TranscriptionProvider::default(),
            TranscriptionProvider::SlackBuiltIn
        );
    }

    #[test]
    fn whisper_server_cli_and_parakeet_cues_emit_captions_and_cleanup_temp_files() {
        use std::io::{Read as _, Write as _};
        use std::os::unix::fs::PermissionsExt as _;

        // 1. Local HTTP stub simulating whisper-server /inference (200 verbose_json, then 500).
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub whisper-server");
        let addr = listener.local_addr().expect("stub addr");
        let server = std::thread::spawn(move || {
            for idx in 0..3 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let resp = if idx < 2 {
                    let body = r#"{"text":"Ship the release today.","language":"en","segments":[{"start":0.2,"end":1.4,"text":"Ship the release today."}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
                        .to_owned()
                };
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });

        let samples: Vec<f32> = (0..1600)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin() * 0.25)
            .collect();
        crate::signaling::install_default_crypto_provider();
        let mut backend = ActiveSttBackend::WhisperServer {
            child: Arc::new(Mutex::new(None)),
            url: format!("http://{addr}/inference"),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .expect("http client"),
        };
        let mut filter = LiveCaptionFilter::default();
        let (tx, mut rx) = tokio_mpsc::unbounded_channel();

        // First call emits a real Caption event; immediate duplicate is suppressed by LiveCaptionFilter.
        emit_transcribed(
            &mut backend,
            &mut filter,
            1,
            false,
            UserId::from("U0ALICE"),
            &samples,
            &tx,
        );
        emit_transcribed(
            &mut backend,
            &mut filter,
            2,
            false,
            UserId::from("U0ALICE"),
            &samples,
            &tx,
        );
        // Third call hits 500 and emits nothing.
        emit_transcribed(
            &mut backend,
            &mut filter,
            3,
            true,
            UserId::from("U0ME"),
            &samples,
            &tx,
        );
        server.join().expect("stub server join");

        let ev = rx.try_recv().expect("caption event emitted");
        match ev {
            HuddleUpdate::DataEvent(HuddleDataEvent::Caption {
                user,
                text,
                is_partial,
                lang,
                ..
            }) => {
                assert_eq!(user, UserId::from("U0ALICE"));
                assert_eq!(text, "Ship the release today.");
                assert!(!is_partial);
                assert_eq!(lang.as_deref(), Some("en"));
            }
            other => panic!("unexpected update: {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "duplicate and 500 responses must not emit extra captions"
        );

        // 2. WhisperCli backend invokes binary with valid RIFF WAV, parses offset cues, cleans up temp files.
        let dir =
            std::env::temp_dir().join(format!("slackless-whisper-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ok_bin = dir.join("fake-whisper-ok.sh");
        std::fs::write(
            &ok_bin,
            "#!/bin/sh\nwav=\"\"; of=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -f) wav=\"$2\"; shift 2;;\n    -of) of=\"$2\"; shift 2;;\n    *) shift;;\n  esac\ndone\nhead -c 4 \"$wav\" | grep -q RIFF || exit 2\nprintf '{\"result\":{\"language\":\"en\"},\"transcription\":[{\"offsets\":{\"from\":500,\"to\":2000},\"text\":\"Hello from whisper cli.\"}]}' > \"${of}.json\"\n",
        )
        .expect("write fake ok script");
        std::fs::set_permissions(&ok_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod ok script");
        let fail_bin = dir.join("fake-whisper-fail.sh");
        std::fs::write(&fail_bin, "#!/bin/sh\nexit 1\n").expect("write fail script");
        std::fs::set_permissions(&fail_bin, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fail script");

        let dummy_model = dir.join("ggml-tiny.bin");
        std::fs::write(&dummy_model, b"model").expect("dummy model");

        let mut cli_ok = ActiveSttBackend::WhisperCli {
            bin: ok_bin,
            model: dummy_model.clone(),
        };
        let (lang, text, cues) = cli_ok
            .transcribe_timed(7, &samples, 10.0)
            .expect("cli ok result")
            .expect("cli ok chunk");
        assert_eq!(lang.as_deref(), Some("en"));
        assert_eq!(text, "Hello from whisper cli.");
        assert_eq!(cues.len(), 1);
        assert!((cues[0].start_secs - 10.5).abs() < 1e-6);
        assert!((cues[0].end_secs - 12.0).abs() < 1e-6);

        let mut cli_fail = ActiveSttBackend::WhisperCli {
            bin: fail_bin.clone(),
            model: dummy_model.clone(),
        };
        assert_eq!(
            cli_fail
                .transcribe_timed(8, &samples, 0.0)
                .expect("cli fail result"),
            None
        );

        // 3. init_stt_backend rejects SlackBuiltIn; spawn_whisper_server aborts on cancel or early exit.
        let dummy_setup = ProviderSetupStatus {
            provider: TranscriptionProvider::SlackBuiltIn,
            model_ready: false,
            binary_ready: false,
            model_path: dummy_model.clone(),
            binary_path: None,
            disk_bytes: 0,
            download_size_hint: "",
        };
        assert!(
            init_stt_backend(
                TranscriptionProvider::SlackBuiltIn,
                &dummy_setup,
                Arc::new(Mutex::new(None)),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .is_err()
        );
        assert!(
            spawn_whisper_server(
                &fail_bin,
                &dummy_model,
                Arc::new(Mutex::new(None)),
                Arc::new(std::sync::atomic::AtomicBool::new(true)),
            )
            .is_none()
        );
        assert!(
            spawn_whisper_server(
                &fail_bin,
                &dummy_model,
                Arc::new(Mutex::new(None)),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .is_none()
        );

        // 4. parakeet_segments_to_cues filters artifacts, shifts offsets, and falls back to res.text.
        let with_segs = transcribe_rs::TranscriptionResult {
            text: "ignored".into(),
            segments: Some(vec![
                transcribe_rs::TranscriptionSegment {
                    start: 0.0,
                    end: 0.5,
                    text: "[BLANK_AUDIO]".into(),
                },
                transcribe_rs::TranscriptionSegment {
                    start: 1.0,
                    end: 2.5,
                    text: "  Deploy looks green. ".into(),
                },
            ]),
        };
        let cues = parakeet_segments_to_cues(&with_segs, 5.0, 3.0);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Deploy looks green.");
        assert!((cues[0].start_secs - 6.0).abs() < 1e-6);
        assert!((cues[0].end_secs - 7.5).abs() < 1e-6);

        let fallback = transcribe_rs::TranscriptionResult {
            text: "Fallback utterance".into(),
            segments: None,
        };
        let fb_cues = parakeet_segments_to_cues(&fallback, 2.0, 1.5);
        assert_eq!(fb_cues.len(), 1);
        assert_eq!(fb_cues[0].text, "Fallback utterance");
        assert!((fb_cues[0].start_secs - 2.0).abs() < 1e-6);
        assert!((fb_cues[0].end_secs - 3.5).abs() < 1e-6);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whisper_bin_override_matches_requested_role_only() {
        let dir = std::env::temp_dir().join(format!(
            "slackless-whisper-override-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let cli = dir.join("whisper-cli");
        let server = dir.join("whisper-server");
        let server_exe = dir.join("whisper-server.EXE");
        let cpp_exe = dir.join("whisper-cpp.exe");
        let missing = dir.join("missing-whisper-server");
        for p in [&cli, &server, &server_exe, &cpp_exe] {
            std::fs::write(p, b"bin").expect("write dummy bin");
        }

        assert_eq!(match_whisper_bin_override(&cli, &["whisper-server"]), None);
        assert_eq!(
            match_whisper_bin_override(&cli, &["whisper-cli", "whisper-cpp"]),
            Some(cli.clone())
        );
        assert_eq!(
            match_whisper_bin_override(&server, &["whisper-cli", "whisper-cpp"]),
            None
        );
        assert_eq!(
            match_whisper_bin_override(&server, &["whisper-server"]),
            Some(server.clone())
        );
        assert_eq!(
            match_whisper_bin_override(&server_exe, &["whisper-server"]),
            Some(server_exe.clone())
        );
        assert_eq!(
            match_whisper_bin_override(&cpp_exe, &["whisper-cli", "whisper-cpp"]),
            Some(cpp_exe.clone())
        );
        assert_eq!(
            match_whisper_bin_override(&missing, &["whisper-server"]),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn init_stt_backend_bails_on_cancel_and_never_wraps_whisper_server_as_cli() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "slackless-whisper-init-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let fake_server = dir.join("whisper-server");
        std::fs::write(&fake_server, "#!/bin/sh\nexit 1\n").expect("write fake whisper-server");
        std::fs::set_permissions(&fake_server, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake whisper-server");

        let fake_cli = dir.join("whisper-cli");
        std::fs::write(&fake_cli, "#!/bin/sh\nexit 0\n").expect("write fake whisper-cli");
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake whisper-cli");

        let model = dir.join("ggml-tiny.bin");
        std::fs::write(&model, b"model").expect("write dummy model");

        let setup_with_server = ProviderSetupStatus {
            provider: TranscriptionProvider::WhisperTurbo,
            model_ready: true,
            binary_ready: true,
            model_path: model.clone(),
            binary_path: Some(fake_server.clone()),
            disk_bytes: 5,
            download_size_hint: "",
        };

        // (a) When cancel_startup is true (either immediately or during server startup),
        // init_stt_backend must return Err instead of falling back to WhisperCli.
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let res = init_stt_backend(
            TranscriptionProvider::WhisperTurbo,
            &setup_with_server,
            Arc::new(Mutex::new(None)),
            Arc::clone(&cancelled),
        );
        assert!(
            res.is_err(),
            "cancelled init must not fall back to WhisperCli"
        );

        // Simulate cancellation racing right as whisper-server lookup returns.
        let cancel_mid = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_flip = Arc::clone(&cancel_mid);
        let server_clone = fake_server.clone();
        let cli_clone = fake_cli.clone();
        let res_mid = init_stt_backend_with(
            TranscriptionProvider::WhisperTurbo,
            &setup_with_server,
            Arc::new(Mutex::new(None)),
            cancel_mid,
            move |names| {
                if names.contains(&"whisper-server") {
                    cancel_flip.store(true, std::sync::atomic::Ordering::Release);
                    Some(server_clone.clone())
                } else {
                    Some(cli_clone.clone())
                }
            },
        );
        assert!(
            res_mid.is_err(),
            "cancel_startup set while spawning whisper-server must bail instead of falling back"
        );

        // (b) When setup.binary_path is whisper-server and server startup fails with no CLI
        // binary installed, init_stt_backend must return Err and never wrap whisper-server in WhisperCli.
        let server_only = fake_server.clone();
        let res_no_cli = init_stt_backend_with(
            TranscriptionProvider::WhisperTurbo,
            &setup_with_server,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            move |names| {
                if names.contains(&"whisper-server") {
                    Some(server_only.clone())
                } else {
                    None
                }
            },
        );
        assert!(
            res_no_cli.is_err(),
            "failed whisper-server must not wrap setup.binary_path (whisper-server) as WhisperCli"
        );

        // When a real whisper-cli binary IS available, fallback must resolve that CLI binary
        // rather than setup.binary_path (whisper-server).
        let server_fb = fake_server.clone();
        let cli_fb = fake_cli.clone();
        let res_cli_fb = init_stt_backend_with(
            TranscriptionProvider::WhisperTurbo,
            &setup_with_server,
            Arc::new(Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            move |names| {
                if names.contains(&"whisper-server") {
                    Some(server_fb.clone())
                } else {
                    Some(cli_fb.clone())
                }
            },
        );
        match res_cli_fb {
            Ok(ActiveSttBackend::WhisperCli { ref bin, .. }) => {
                assert_eq!(
                    bin, &fake_cli,
                    "CLI fallback must use whisper-cli, not whisper-server"
                );
            }
            other => panic!(
                "expected WhisperCli fallback using whisper-cli, got {}",
                other.is_ok()
            ),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
