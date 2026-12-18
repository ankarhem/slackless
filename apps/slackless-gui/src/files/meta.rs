//! Pure file attachment classification, sizing, formatting, transcript, and snippet metadata seams.

use std::cell::RefCell;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::gpui::{App, Hsla};
use slackless_core::types::{File, FileMode};

/// Largest rendered thumbnail box (px) for video/Block Kit fallbacks; images scale down to fit.
pub(super) const MAX_THUMB_W: f32 = 360.;
pub(super) const MAX_THUMB_H: f32 = 240.;
/// Slack's minimum container side for single-image thumbnails (`OhBn` `getDimensions`).
pub(super) const MIN_IMAGE_BOX: f32 = 108.;
pub(super) const CARD_W: f32 = 340.;

/// Which message column is rendering an inline image attachment; determines Slack's breakpoint
/// height caps (`OhBn` `w`: `large` for the channel pane, `medium` for the thread panel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageSurface {
    /// Main channel transcript (`>= 636px` container: landscape 235, portrait 354, square 314).
    Channel,
    /// Side thread panel (`472..636px` container: landscape 154, portrait 276, square 206).
    Thread,
}

/// Fitted container box and inner image dimensions for a single inline image attachment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ImageBox {
    pub box_w: f32,
    pub box_h: f32,
    pub img_w: f32,
    pub img_h: f32,
}
/// Inline preview threshold when the user disabled "show large files" (2 MiB).
pub(super) const INLINE_MAX_BYTES: i64 = 2 * 1024 * 1024;

pub(super) const SNIPPET_COLLAPSED_LINES: usize = 5;
/// Maximum lines rendered inline when a snippet is expanded: high enough to show full files like
/// Slack does inline (e.g. 252-line configs) while keeping multi-thousand-line files responsive.
pub(super) const SNIPPET_MAX_EXPANDED_LINES: usize = 1_000;

/// Whether `file` is eligible for inline image/gallery rendering under `show_large`.
pub(super) fn inline_allowed(file: &File, show_large: bool) -> bool {
    show_large || file.size.unwrap_or(0) <= INLINE_MAX_BYTES
}

/// Where a file's original downloads from: Slack's download link, else its private url.
pub(crate) fn download_url(file: &File) -> Option<String> {
    file.url_private_download
        .clone()
        .or_else(|| file.url_private.clone())
}

/// Returns `false` for media container/format URLs that GPUI's `image` + `usvg` loader cannot
/// decode as a static or animated image (such as `.mp4` `thumb_video` clips or `.heic` originals),
/// preventing noisy `gpui::asset_cache` decode errors and allowing clean fallback to JPEG/PNG
/// thumbnails.
pub(crate) fn is_decodable_image_url(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    !matches!(
        path.rsplit_once('.').map(|(_, ext)| ext),
        Some(
            "mp4"
                | "mov"
                | "webm"
                | "mkv"
                | "avi"
                | "m4v"
                | "mp3"
                | "m4a"
                | "wav"
                | "aac"
                | "ogg"
                | "flac"
                | "opus"
                | "heic"
                | "heif"
                | "pdf"
        )
    )
}

/// Static poster image URL for a video card, skipping non-image `thumb_video` `.mp4` URLs.
pub(crate) fn video_poster_url(file: &File) -> Option<String> {
    [
        file.thumb_video.as_deref(),
        file.thumb_480.as_deref(),
        file.thumb_360.as_deref(),
        file.thumb_720.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|url| is_decodable_image_url(url))
    .map(str::to_owned)
}

/// Direct playback URL for a Slack video file (`extra["mp4"]` -> `url_private` ->
/// `url_private_download` -> `extra["vjs_hls"]`).
pub(crate) fn video_playback_url(file: &File) -> Option<String> {
    file.extra
        .get("mp4")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| file.url_private.clone())
        .or_else(|| file.url_private_download.clone())
        .or_else(|| {
            file.extra
                .get("vjs_hls")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
}

/// Pick the smallest Slack thumbnail rendition whose resolution covers `(box_w, box_h)` at
/// `scale_factor` (avoiding 2.25× unnecessary decoded bytes when `thumb_360` or `thumb_480`
/// already fits). Uses the `ObjectFit::Cover` scale when `original_w`/`original_h` are known so a
/// wide panorama or tall portrait inside a square gallery tile is never upscaled from a smaller
/// long-side tier. For animated GIFs, prefers the animated rendition sized for the target.
pub(super) fn remote_thumbnail_for_box(
    file: &File,
    box_w: f32,
    box_h: f32,
    scale_factor: f32,
) -> Option<String> {
    if !file
        .mimetype
        .as_deref()
        .is_some_and(|mime| mime.starts_with("image/"))
    {
        return None;
    }
    let scale = scale_factor.clamp(1.0, 3.0);
    let target_w = box_w * scale;
    let target_h = box_h * scale;
    let needed = match (
        file.original_w.filter(|&w| w > 0),
        file.original_h.filter(|&h| h > 0),
    ) {
        (Some(w), Some(h)) => {
            let (orig_w, orig_h) = (w as f32, h as f32);
            let cover_scale = (target_w / orig_w).max(target_h / orig_h);
            orig_w.max(orig_h) * cover_scale
        }
        _ => target_w.max(target_h),
    };
    let gifs = if needed <= 360. {
        [file.thumb_360_gif.as_deref(), file.thumb_480_gif.as_deref()]
    } else {
        [file.thumb_480_gif.as_deref(), file.thumb_360_gif.as_deref()]
    };
    let statics = if needed <= 360. {
        [
            file.thumb_360.as_deref(),
            file.thumb_480.as_deref(),
            file.thumb_720.as_deref(),
        ]
    } else if needed <= 480. {
        [
            file.thumb_480.as_deref(),
            file.thumb_720.as_deref(),
            file.thumb_360.as_deref(),
        ]
    } else {
        [
            file.thumb_720.as_deref(),
            file.thumb_480.as_deref(),
            file.thumb_360.as_deref(),
        ]
    };
    gifs.into_iter()
        .chain(statics)
        .flatten()
        .find(|url| is_decodable_image_url(url))
        .map(str::to_owned)
}

/// Default thumbnail check / fallback at standard preview size.
pub(super) fn remote_thumbnail(file: &File) -> Option<String> {
    remote_thumbnail_for_box(file, MAX_THUMB_W, MAX_THUMB_H, 2.0)
}

pub(super) fn is_audio(file: &File) -> bool {
    if file
        .mimetype
        .as_deref()
        .is_some_and(|m| m.starts_with("audio/"))
    {
        return true;
    }
    matches!(
        file.filetype
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "mp3" | "m4a" | "wav" | "aac" | "ogg" | "flac" | "opus"
    )
}

pub(crate) fn is_video(file: &File) -> bool {
    if file
        .mimetype
        .as_deref()
        .is_some_and(|m| m.starts_with("video/"))
    {
        return true;
    }
    matches!(
        file.filetype
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v"
    )
}

/// Whether `file` lives on an external provider (Google Drive, Dropbox, OneDrive, etc.) rather
/// than being hosted by Slack. Slack sends `"external_type": ""` on normal hosted uploads, so an
/// empty string must not classify a hosted file as external.
pub(super) fn is_external_file(file: &File) -> bool {
    file.is_external
        || file
            .external_type
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

pub(crate) fn is_pdf(file: &File) -> bool {
    if is_external_file(file) {
        return false;
    }
    if file
        .mimetype
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("application/pdf"))
    {
        return true;
    }
    if file
        .filetype
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("pdf"))
    {
        return true;
    }
    file.name
        .as_deref()
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".pdf"))
}

/// Static preview thumbnail URL for a PDF file when Slack provides a rasterized PNG/JPG thumb.
pub(crate) fn pdf_thumb_url(file: &File) -> Option<String> {
    [
        file.thumb_pdf.as_deref(),
        file.thumb_480.as_deref(),
        file.thumb_360.as_deref(),
        file.thumb_720.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|url| is_decodable_image_url(url))
    .map(str::to_owned)
}

pub(super) fn is_snippet(file: &File) -> bool {
    let has_preview = file
        .preview
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty());
    has_preview
        && (file.mode == Some(FileMode::Snippet)
            || (!is_external_file(file)
                && !is_audio(file)
                && !is_video(file)
                && !is_pdf(file)
                && remote_thumbnail(file).is_none()
                && !matches!(file.filetype.as_deref(), Some("quip" | "list"))))
}

pub(crate) fn media_duration_ms(file: &File) -> Option<u64> {
    file.extra
        .get("duration_ms")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        .filter(|&ms| ms > 0)
}

pub(super) use slackless_core::types::time::format_duration;

pub(crate) fn file_ext(file: &File, default: &str) -> String {
    if let Some(ft) = file.filetype.as_deref().filter(|s| !s.is_empty()) {
        return ft.to_owned();
    }
    file.name
        .as_deref()
        .and_then(|n| n.rsplit_once('.').map(|(_, ext)| ext.to_owned()))
        .unwrap_or_else(|| default.to_owned())
}

pub(super) fn file_name(file: &File) -> String {
    file.name
        .clone()
        .or_else(|| file.title.clone())
        .unwrap_or_else(|| file.id.to_string())
}

pub(crate) use slackless_core::domain::webvtt::{
    clip_vtt_url, inline_clip_transcript, parse_webvtt, parse_webvtt_cues,
};

/// Maximum cached audio waveforms kept in the thread-local LRU.
const MAX_WAVE_CACHE_ENTRIES: usize = 128;

fn audio_wave_fingerprint(file: &File, arr: &[serde_json::Value]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    let id = file.id.as_str();
    for &b in id.as_bytes() {
        mix(u64::from(b));
    }
    mix(arr.len() as u64);
    let sample_bits = |v: &serde_json::Value| v.as_f64().map_or(u64::MAX, f64::to_bits);
    if id.is_empty() {
        for v in arr {
            mix(sample_bits(v));
        }
    } else {
        if let Some(first) = arr.first() {
            mix(sample_bits(first));
        }
        if let Some(last) = arr.last() {
            mix(sample_bits(last));
        }
    }
    h
}

/// Normalized waveform samples (`0.12..=1.0`) from Slack's `audio_wave_samples` metadata,
/// cached in a bounded thread-local LRU as `Arc<[f32]>` so repeated renders never re-scan JSON
/// arrays or reallocate a `Vec<f32>`.
pub(super) fn audio_wave_bars(file: &File) -> Arc<[f32]> {
    struct WaveEntry {
        file_id: String,
        len: usize,
        fingerprint: u64,
        bars: Arc<[f32]>,
    }
    thread_local! {
        static EMPTY: Arc<[f32]> = Arc::from([]);
        static CACHE: RefCell<Vec<WaveEntry>> = const { RefCell::new(Vec::new()) };
    }
    let Some(arr) = file
        .extra
        .get("audio_wave_samples")
        .and_then(|v| v.as_array())
        .filter(|arr| !arr.is_empty())
    else {
        return EMPTY.with(Arc::clone);
    };

    let file_id = file.id.as_str();
    let len = arr.len();
    let fingerprint = audio_wave_fingerprint(file, arr);
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(pos) = cache
            .iter()
            .position(|e| e.fingerprint == fingerprint && e.len == len && e.file_id == file_id)
        {
            let entry = cache.remove(pos);
            let bars = Arc::clone(&entry.bars);
            cache.push(entry);
            return bars;
        }
        let raw: Vec<f32> = arr
            .iter()
            .filter_map(|v| v.as_f64().map(|n| n as f32))
            .collect();
        let bars: Arc<[f32]> = if raw.is_empty() {
            EMPTY.with(Arc::clone)
        } else {
            let max = raw.iter().copied().fold(1.0f32, f32::max);
            let target = 28usize.min(raw.len());
            let step = (raw.len() as f32 / target as f32).max(1.0);
            let computed: Vec<f32> = (0..target)
                .map(|i| {
                    let ix = ((i as f32 * step) as usize).min(raw.len() - 1);
                    (raw[ix] / max).clamp(0.12, 1.0)
                })
                .collect();
            Arc::from(computed)
        };
        if cache.len() >= MAX_WAVE_CACHE_ENTRIES {
            cache.remove(0);
        }
        cache.push(WaveEntry {
            file_id: file_id.to_owned(),
            len,
            fingerprint,
            bars: Arc::clone(&bars),
        });
        bars
    })
}

/// `(visible_count, omitted_lines_when_expanded)` for a snippet card.
pub(super) fn snippet_visible_and_omitted(total_loaded: usize, expanded: bool) -> (usize, usize) {
    if !expanded {
        return (total_loaded.min(SNIPPET_COLLAPSED_LINES), 0);
    }
    let visible = total_loaded.min(SNIPPET_MAX_EXPANDED_LINES);
    (visible, total_loaded.saturating_sub(visible))
}

pub(super) fn extra_usize(file: &File, key: &str) -> Option<usize> {
    let val = file.extra.get(key)?;
    val.as_u64()
        .map(|n| n as usize)
        .or_else(|| val.as_str().and_then(|s| s.parse::<usize>().ok()))
}

#[cfg(test)]
pub(super) fn text_lines(text: &str) -> Vec<String> {
    text.trim_end_matches(['\n', '\r'])
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
pub(super) fn snippet_lines(file: &File) -> Vec<String> {
    text_lines(file.preview.as_deref().unwrap_or_default())
}

/// Whether Slack truncated `file.preview` on the server (typically to 5 lines), so expanding or
/// copying needs to fetch the full file text from `url_private`.
pub(super) fn snippet_is_truncated(file: &File, preview_len: usize) -> bool {
    let flagged = file
        .extra
        .get("preview_is_truncated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let lines_more = extra_usize(file, "lines_more").unwrap_or(0);
    let server_total = extra_usize(file, "lines").unwrap_or(0);
    flagged || lines_more > 0 || server_total > preview_len
}

/// Extra lines beyond the collapsed 5-line preview: uses Slack's `lines` / `lines_more` metadata
/// when available so truncated previews report the real line count (`Show more (247 lines)`).
pub(super) fn snippet_hidden_lines(file: &File, loaded_len: usize, has_full_text: bool) -> usize {
    let from_loaded = loaded_len.saturating_sub(SNIPPET_COLLAPSED_LINES);
    if has_full_text {
        return from_loaded;
    }
    let from_total = extra_usize(file, "lines")
        .unwrap_or(0)
        .saturating_sub(SNIPPET_COLLAPSED_LINES);
    let from_more = extra_usize(file, "lines_more").unwrap_or(0);
    from_loaded.max(from_total).max(from_more)
}

/// Human-readable provider label for an external Slack file (`F-COLLAB-586`).
pub(super) fn external_provider_label(file: &File) -> String {
    match file
        .external_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "gdrive" => "Google Drive".to_owned(),
        "dropbox" => "Dropbox".to_owned(),
        "box" => "Box".to_owned(),
        "onedrive" | "sharepoint" => "OneDrive".to_owned(),
        "notion" => "Notion".to_owned(),
        "figma" => "Figma".to_owned(),
        "jira" => "Jira".to_owned(),
        "github" => "GitHub".to_owned(),
        other if !other.is_empty() => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "External file".to_owned(),
            }
        }
        _ => "External file".to_owned(),
    }
}

/// Subtitle for an external file card (`Provider · Pretty Type`, omitting duplicate type labels).
pub(super) fn external_subtitle(file: &File) -> String {
    let provider = external_provider_label(file);
    let kind = file
        .pretty_type
        .clone()
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&provider));
    match kind {
        Some(k) => format!("{provider} \u{b7} {k}"),
        None => provider,
    }
}

/// Semantic tile accent bucket for [`file_icon`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum FileTileTone {
    Danger,
    Success,
    Warning,
    Link,
}

/// Pure file type -> `(IconName, FileTileTone)` classification.
pub(super) fn file_icon_kind(file: &File) -> (IconName, FileTileTone) {
    match file.filetype.as_deref().unwrap_or_default() {
        "pdf" => (IconName::FileText, FileTileTone::Danger),
        "xlsx" | "xls" | "csv" | "gsheet" => (IconName::FileSpreadsheet, FileTileTone::Success),
        "zip" | "gz" | "tar" => (IconName::FileArchive, FileTileTone::Warning),
        "png" | "jpg" | "jpeg" | "gif" | "webp" => (IconName::FileImage, FileTileTone::Link),
        "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v" => (IconName::Video, FileTileTone::Link),
        "mp3" | "m4a" | "wav" | "aac" | "ogg" | "flac" | "opus" => {
            (IconName::Mic, FileTileTone::Link)
        }
        // Slack's canvases are `quip` files; its lists are `list` files.
        "quip" => (IconName::StickyNote, FileTileTone::Link),
        "list" => (IconName::Table2, FileTileTone::Link),
        _ => (IconName::File, FileTileTone::Link),
    }
}

/// Type icon and tile color: PDFs red, spreadsheets green, images, canvases, lists and the
/// rest blue.
pub(crate) fn file_icon(file: &File, cx: &App) -> (IconName, Hsla) {
    let theme = cx.theme();
    let (icon, tone) = file_icon_kind(file);
    let color = match tone {
        FileTileTone::Danger => theme.danger,
        FileTileTone::Success => theme.success,
        FileTileTone::Warning => theme.warning,
        FileTileTone::Link => theme.link,
    };
    (icon, color)
}

fn extra_i64(file: &File, key: &str) -> Option<i64> {
    let val = file.extra.get(key)?;
    val.as_i64()
        .or_else(|| val.as_u64().and_then(|n| i64::try_from(n).ok()))
        .or_else(|| val.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
        .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn positive_dims(w: Option<i64>, h: Option<i64>) -> Option<(i64, i64)> {
    match (w, h) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

/// Best available `(width, height)` metadata for a video file, falling back from `original_w/h`
/// (honoring 90°/270° `image_exif_rotation`) through `thumb_video_w/h` and Slack's thumbnail
/// derivative dimensions.
pub(crate) fn video_dimensions(file: &File) -> Option<(i64, i64)> {
    let original = positive_dims(file.original_w, file.original_h).map(|(w, h)| {
        let swapped = matches!(extra_i64(file, "image_exif_rotation"), Some(5..=8));
        if swapped { (h, w) } else { (w, h) }
    });
    original
        .or_else(|| {
            positive_dims(
                extra_i64(file, "thumb_video_w"),
                extra_i64(file, "thumb_video_h"),
            )
        })
        .or_else(|| {
            positive_dims(
                extra_i64(file, "thumb_1024_w"),
                extra_i64(file, "thumb_1024_h"),
            )
        })
        .or_else(|| {
            positive_dims(
                extra_i64(file, "thumb_960_w"),
                extra_i64(file, "thumb_960_h"),
            )
        })
        .or_else(|| {
            positive_dims(
                extra_i64(file, "thumb_800_w"),
                extra_i64(file, "thumb_800_h"),
            )
        })
        .or_else(|| {
            positive_dims(
                extra_i64(file, "thumb_720_w"),
                extra_i64(file, "thumb_720_h"),
            )
        })
        .or_else(|| positive_dims(file.thumb_480_w, file.thumb_480_h))
        .or_else(|| positive_dims(file.thumb_360_w, file.thumb_360_h))
}

/// Compute the rendered inline video card `(w, h)` from live player dimensions, Slack file
/// metadata dimensions, and/or decoded poster image dimensions while preserving aspect ratio.
pub(crate) fn resolve_video_preview_size(
    meta_dims: Option<(i64, i64)>,
    poster_dims: Option<(i64, i64)>,
    snap_dims: Option<(u32, u32)>,
) -> (f32, f32) {
    if let Some((sw, sh)) = snap_dims.filter(|&(w, h)| w > 0 && h > 0) {
        return fit(Some(i64::from(sw)), Some(i64::from(sh)));
    }
    let chosen = match (meta_dims, poster_dims) {
        (Some((mw, mh)), Some((pw, ph))) if (mw > mh) != (pw > ph) => Some((pw, ph)),
        (Some(m), _) => Some(m),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    };
    match chosen {
        Some((w, h)) => fit(Some(w), Some(h)),
        None => fit(None, None),
    }
}

/// Best matched `(width, height)` pair for an inline image file, matching Slack's `OhBn`
/// `getFileDimensions` (`shouldUseThumbDimensions: true`): always reads width and height from
/// the same thumbnail/original pair so mismatched sources can never distort aspect ratio, and
/// honors 90°/270° `image_exif_rotation` on `original_w/h`.
pub(crate) fn image_dimensions(file: &File) -> Option<(i64, i64)> {
    positive_dims(
        extra_i64(file, "thumb_1024_w"),
        extra_i64(file, "thumb_1024_h"),
    )
    .or_else(|| {
        positive_dims(
            extra_i64(file, "thumb_960_w"),
            extra_i64(file, "thumb_960_h"),
        )
    })
    .or_else(|| {
        positive_dims(
            extra_i64(file, "thumb_720_w"),
            extra_i64(file, "thumb_720_h"),
        )
    })
    .or_else(|| positive_dims(file.thumb_480_w, file.thumb_480_h))
    .or_else(|| positive_dims(file.thumb_360_w, file.thumb_360_h))
    .or_else(|| {
        positive_dims(file.original_w, file.original_h).map(|(w, h)| {
            let swapped = matches!(extra_i64(file, "image_exif_rotation"), Some(5..=8));
            if swapped { (h, w) } else { (w, h) }
        })
    })
}

/// Slack's single-image container and inner image sizing (`OhBn` `getDimensions` +
/// `getImageDimensionsForContainer`): caps height by surface breakpoint and orientation
/// (`Channel`: 235 landscape / 354 portrait / 314 square; `Thread`: 154 / 276 / 206), leaves
/// width free up to the pane cap, enforces the 108px minimum container box, and never stretches
/// or upscales the inner image.
pub(crate) fn single_image_box(dims: Option<(i64, i64)>, surface: ImageSurface) -> ImageBox {
    let (max_w, max_land, max_port, max_sq) = match surface {
        ImageSurface::Channel => (716., 235., 354., 314.),
        ImageSurface::Thread => (540., 154., 276., 206.),
    };
    let Some((ow, oh)) = dims.filter(|&(w, h)| w > 0 && h > 0) else {
        let fallback_w = (max_land * 1.5_f32).round().min(max_w);
        return ImageBox {
            box_w: fallback_w,
            box_h: max_land,
            img_w: fallback_w,
            img_h: max_land,
        };
    };
    let (w, h) = (ow as f32, oh as f32);
    let aspect = w / h;
    let max_h = if ow > oh {
        max_land
    } else if ow < oh {
        max_port
    } else {
        max_sq
    };
    let d = w.min(max_w).max(MIN_IMAGE_BOX);
    let box_h = (d / aspect).min(max_h).min(h).floor().max(MIN_IMAGE_BOX);
    let box_w = (box_h * aspect).floor().min(d).max(MIN_IMAGE_BOX);
    let scale = (box_w / w).min(box_h / h).min(1.0);
    ImageBox {
        box_w,
        box_h,
        img_w: w * scale,
        img_h: h * scale,
    }
}

/// Scale `(w, h)` into the thumbnail box, keeping the aspect ratio; smaller images keep
/// their size.
pub(crate) fn fit(width: Option<i64>, height: Option<i64>) -> (f32, f32) {
    let (w, h) = match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (MAX_THUMB_W, MAX_THUMB_H),
    };
    let scale = (MAX_THUMB_W / w).min(MAX_THUMB_H / h).min(1.);
    (w * scale, h * scale)
}

/// Bytes formatted in binary IEC units (`0 B`, `512 B`, `1.0 KiB`, `2.3 MiB`).
pub(crate) fn human_size(bytes: i64) -> String {
    slackless_core::types::time::format_bytes(bytes.max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use slackless_core::types::FileId;

    #[test]
    fn audio_wave_bars_caches_arc_and_bounds_lru_entries() {
        let mut f = File {
            id: FileId::from("F_WAVE_CACHE"),
            ..Default::default()
        };
        f.extra.insert(
            "audio_wave_samples".into(),
            serde_json::json!([10, 40, 80, 60, 20, 100]),
        );
        let first = audio_wave_bars(&f);
        let second = audio_wave_bars(&f);
        assert!(
            Arc::ptr_eq(&first, &second),
            "repeated calls for the same audio file must return the cached Arc<[f32]>"
        );
        assert_eq!(first.len(), 6);
        assert!(first.iter().all(|&b| (0.12..=1.0).contains(&b)));

        // Exceed MAX_WAVE_CACHE_ENTRIES to exercise LRU eviction cleanly.
        for i in 0..(MAX_WAVE_CACHE_ENTRIES + 8) {
            let mut extra_file = File {
                id: FileId::from(format!("F_WAVE_EVICT_{i}")),
                ..Default::default()
            };
            extra_file.extra.insert(
                "audio_wave_samples".into(),
                serde_json::json!([i as f64 + 1.0, (i as f64 + 2.0) * 2.0]),
            );
            let bars = audio_wave_bars(&extra_file);
            assert_eq!(bars.len(), 2);
        }
    }
}
