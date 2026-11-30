//! The shown item's live playback: nothing for a still image, the native player for a video,
//! the parsed multi-page document + lazy page textures for a PDF - exactly one at a time, owned
//! by the viewer and dropped with it. [`video`] and [`pdf`] drive their kind.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::gpui::{Context, ImageSource, RenderImage, ScrollHandle, Task, Window};
use slackless_core::huddle::{NativeVideoPlayer, PdfDoc};

use super::{ImageViewer, ViewerMedia};

/// The shown item's live playback, when it has any.
pub(super) enum Playback {
    Video(VideoPlayback),
    Pdf(Box<PdfPlayback>),
}

/// A video's native player, its latest frame and the tasks that drive it.
pub(super) struct VideoPlayback {
    pub(super) loading: bool,
    pub(super) player: Option<NativeVideoPlayer>,
    pub(super) last_frame: Option<Arc<crate::media::VideoSurface>>,
    pub(super) error: Option<String>,
    /// The duration the transport shows until the player reports its own.
    pub(super) fallback_duration_secs: f64,
    /// The fetch-and-open task, held so dropping the playback cancels it.
    pub(super) _load_task: Option<Task<()>>,
    /// The frame tick; restarting it (play, seek) cancels the previous one.
    pub(super) tick_task: Option<Task<()>>,
}

/// A PDF's parsed document, page geometry, scroll handle, and lazily rendered page textures.
pub(super) struct PdfPlayback {
    /// True while downloading and parsing the PDF document itself.
    pub(super) loading_doc: bool,
    /// Parsed `hayro` PDF document reused across lazy page rasterizations.
    pub(super) doc: Option<PdfDoc>,
    /// Visual `(width_pt, height_pt)` of every page in PDF points (`0..page_count`).
    pub(super) page_dims: Vec<(f32, f32)>,
    /// Zero-based index of the page currently in view (synced with scroll and pager buttons).
    pub(super) page_index: u32,
    /// Known total page count.
    pub(super) page_count: Option<u32>,
    /// Rendered page GPU textures currently pinned for visible/nearby pages:
    /// `page_index -> (render_tier_w, texture)`.
    pub(super) pages: HashMap<u32, (u32, Arc<RenderImage>)>,
    /// Compact page-thumbnail textures for the left minimap rail (`page_index -> texture`).
    pub(super) thumbs: HashMap<u32, Arc<RenderImage>>,
    /// In-flight page rasterizations (`(page_index, render_tier_w)`).
    pub(super) rendering: HashSet<(u32, u32)>,
    /// In-flight minimap thumbnail rasterizations (`page_index`).
    pub(super) rendering_thumbs: HashSet<u32>,
    /// Download or parse error message.
    pub(super) error: Option<String>,
    /// Scroll handle for the continuous multi-page vertical (and zoomed horizontal) stage.
    pub(super) scroll: ScrollHandle,
    /// Independent scroll handle for the left page-thumbnail minimap rail.
    pub(super) minimap_scroll: ScrollHandle,
    /// Last active page synced into `minimap_scroll` so main-doc scrolling keeps the active page
    /// visible in the minimap without fighting manual scrolling of the minimap itself.
    pub(super) last_synced_minimap_page: Option<u32>,
    /// Pending document fetch/open task (dropped on close or item switch to cancel).
    pub(super) _doc_task: Option<Task<()>>,
    /// Active per-page render tasks (dropped on close or item switch to cancel).
    pub(super) render_tasks: HashMap<u32, Task<()>>,
    /// Active per-page minimap thumbnail render tasks (dropped on close or item switch).
    pub(super) thumb_tasks: HashMap<u32, Task<()>>,
}

impl ImageViewer {
    /// The shown video's playback, if a video is shown.
    pub(super) fn video_playback(&self) -> Option<&VideoPlayback> {
        match &self.playback {
            Some(Playback::Video(pb)) => Some(pb),
            Some(Playback::Pdf(_)) | None => None,
        }
    }

    /// The shown PDF's playback, if a PDF is shown.
    pub(super) fn pdf_playback(&self) -> Option<&PdfPlayback> {
        match &self.playback {
            Some(Playback::Pdf(pb)) => Some(pb),
            Some(Playback::Video(_)) | None => None,
        }
    }

    /// Sync playback to the shown item: stop whatever played before, then open a PDF document
    /// or start the video.
    pub(super) fn sync_current_media(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_playback();
        match self.current().media.clone() {
            ViewerMedia::Image => {}
            ViewerMedia::Pdf(_) => self.open_pdf_document(window, cx),
            ViewerMedia::Video(video) => self.start_video(video, window, cx),
        }
    }

    /// Stop and drop any active video player and background tasks immediately.
    pub fn stop_video(&mut self) {
        if matches!(self.playback, Some(Playback::Video(_))) {
            self.stop_playback();
        }
    }

    /// Stop and drop any active PDF render tasks and page state immediately.
    pub fn stop_pdf(&mut self) {
        if matches!(self.playback, Some(Playback::Pdf(_))) {
            self.stop_playback();
        }
    }

    /// Drop the playback and its tasks; a load still in flight lands on a newer generation.
    pub(super) fn stop_playback(&mut self) {
        self.media_gen = self.media_gen.wrapping_add(1);
        self.playback = None;
    }

    /// Evict decoded full-resolution image and PDF page textures loaded by this viewer from GPUI's
    /// window & asset caches and immediately stop any active video playback or PDF render tasks.
    pub fn evict_assets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_video();
        let active_pdf_pages: Vec<Arc<RenderImage>> = self
            .pdf_playback()
            .map(|pb| {
                pb.pages
                    .values()
                    .map(|(_, img)| img.clone())
                    .chain(pb.thumbs.values().cloned())
                    .collect()
            })
            .unwrap_or_default();
        self.stop_pdf();
        let pdf_ids: Vec<String> = self
            .images
            .iter()
            .filter_map(|entry| match &entry.media {
                ViewerMedia::Pdf(pdf) => Some(pdf.file_id.clone()),
                ViewerMedia::Image | ViewerMedia::Video(_) => None,
            })
            .collect();
        if !pdf_ids.is_empty() {
            crate::media::evict_viewer_pdf_pages(&pdf_ids, window, cx);
        }
        for img in active_pdf_pages {
            crate::media::evict_pdf_image(img, Some(window));
        }
        for entry in self.images.iter() {
            if let ImageSource::Resource(ref resource) = entry.source {
                if let Some(Ok(data)) =
                    window.get_asset::<gpui_kit::gpui::ImgResourceLoader>(resource, cx)
                {
                    let _ = window.drop_image(data);
                }
                entry.source.remove_asset(cx);
            }
        }
    }
}
