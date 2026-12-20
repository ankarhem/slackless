//! Remote images (profile photos, bot icons, custom emoji, the workspace icon) render with
//! GPUI's `img(url)`, which fetches through the app's `HttpClient` and decodes and caches the
//! result. Downloads, cached inline audio/video playback, and animated [`Picture`] rendering
//! live in focused submodules and are re-exported here.

mod audio_player;
mod cache;
mod clipboard;
mod downloads;
mod http;
mod pdf;
mod picture;
mod video_player;

pub(crate) use audio_player::fetch_cached_media;
#[cfg(test)]
pub(crate) use audio_player::seed_inline_audio_in_window_for_test;
pub use audio_player::{
    audio_state, cycle_audio_rate, media_cache_policy, seek_audio, set_media_cache_policy,
    stop_audio, stop_inline_audio_for_window, toggle_audio, toggle_audio_mute,
};
pub use cache::{BoundedImageCache, DEFAULT_MEDIA_IMAGE_CACHE_BYTES, TRANSIENT_IMAGE_CACHE_BYTES};
pub(crate) use cache::{default_image_cache, evict_resource_from_caches, set_default_image_cache};
pub use clipboard::image_context_menu;
pub(crate) use downloads::fetcher_for_url;
#[cfg(test)]
pub(crate) use downloads::seed_downloads_for_test;
pub use downloads::{
    DownloadStatus, clear_finished_downloads, disable_downloads, download, download_all,
    download_as, downloads, enable_downloads, fetch, open_local_file, reveal_in_finder,
    save_download, set_ask_download_location, set_download_dir,
};
pub use http::{CoreHttp, OfflineHttp, install_image_retry_watcher, retry_failed_images};
pub use pdf::{
    cached_pdf_inline_thumb, cached_pdf_page, cached_pdf_page_count, clear_pdf_cache,
    evict_viewer_pdf_pages, pdf_cache_usage, pdf_inline_thumb_failed, request_pdf_inline_thumb,
    store_cached_pdf_page, store_pdf_page_count,
};
pub(crate) use pdf::{
    evict_pdf_image, extract_pdf_doc_page_text, fetch_open_pdf_doc, render_pdf_doc_page,
};
pub use picture::{Picture, thumb_tiny_source};
pub use video_player::{
    InlineVideoMeta, VideoSurface, active_pip_video, cycle_inline_video_rate, finish_transcription,
    format_playback_rate, format_video_time, inline_video_begin_paint, inline_video_finish_paint,
    inline_video_snapshot, inline_video_visibility_probe, install_transcription_dispatcher,
    is_hls_url, is_transcribing, pip_stage_dimensions, play_inline_video,
    play_inline_video_with_meta, progress_fraction, render_video_surface,
    reset_transcriptions_for_workspace_switch, sanitize_secs, seek_inline_video,
    stop_active_inline_video, stop_inline_video, stop_inline_video_for_expand,
    stop_inline_video_for_window, toggle_inline_video_mute, toggle_inline_video_pause,
    transcribe_media, video_scrub_bar,
};
pub(crate) use video_player::{
    VIDEO_FRAME_INTERVAL, copy_player_surface, inline_media_active, take_inline_handoff_for_viewer,
};
#[cfg(test)]
pub(crate) use video_player::{seed_inline_video_for_test, seed_inline_video_in_window_for_test};
