//! The shown item's live playback: nothing for a still image, the native player for a video,
//! the parsed multi-page document + lazy page textures for a PDF - exactly one at a time, owned
//! by the viewer and dropped with it. [`video`] and [`pdf`] drive their kind.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::gpui::{
    Bounds, Context, ImageSource, Pixels, RenderImage, ScrollHandle, Task, Window,
};
use slackless_core::huddle::{NativeVideoPlayer, PdfDoc, PdfPageText};

use super::{ImageViewer, ViewerMedia};

/// One character position inside a multi-page PDF document (lexicographically ordered by page,
/// then reading-order character index).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PdfTextPos {
    pub(super) page: u32,
    pub(super) char_ix: usize,
}

/// Active text selection inside the PDF viewer (supports single-page and cross-page drags).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PdfTextSelection {
    pub(super) anchor: PdfTextPos,
    pub(super) focus: PdfTextPos,
    pub(super) dragging: bool,
    /// True once the drag moved across characters or originated from double/triple-click / Cmd+A.
    pub(super) active: bool,
}

impl PdfTextSelection {
    pub(super) fn ordered(&self) -> (PdfTextPos, PdfTextPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// Inclusive selected character range `(lo, hi)` on `page_ix` when `page_char_len > 0`.
    pub(super) fn page_range(&self, page_ix: u32, page_char_len: usize) -> Option<(usize, usize)> {
        if !self.active || page_char_len == 0 {
            return None;
        }
        let (start, end) = self.ordered();
        if page_ix < start.page || page_ix > end.page {
            return None;
        }
        let last = page_char_len - 1;
        let lo = if page_ix == start.page {
            start.char_ix.min(last)
        } else {
            0
        };
        let hi = if page_ix == end.page {
            end.char_ix.min(last)
        } else {
            last
        };
        (lo <= hi).then_some((lo, hi))
    }
}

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
    /// Lazily extracted selectable text per page (`page_index -> PdfPageText`).
    pub(super) page_texts: HashMap<u32, Arc<PdfPageText>>,
    /// Window-space painted bounds of each rendered page sheet (used for accurate text hit-testing).
    pub(super) page_bounds: HashMap<u32, Rc<Cell<Bounds<Pixels>>>>,
    /// Active text selection across one or more PDF pages.
    pub(super) selection: Option<PdfTextSelection>,
    /// In-flight page rasterizations (`(page_index, render_tier_w)`).
    pub(super) rendering: HashSet<(u32, u32)>,
    /// In-flight minimap thumbnail rasterizations (`page_index`).
    pub(super) rendering_thumbs: HashSet<u32>,
    /// In-flight per-page text extractions (`page_index`).
    pub(super) extracting_text: HashSet<u32>,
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
    /// Active per-page text extraction tasks (dropped on close or item switch to cancel).
    pub(super) text_tasks: HashMap<u32, Task<()>>,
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
