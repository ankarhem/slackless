//! The shown item's live playback: nothing for a still image, the native player for a video,
//! the parsed multi-page document + lazy page textures for a PDF - exactly one at a time, owned
//! by the viewer and dropped with it. [`video`] and [`pdf`] drive their kind.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::gpui::{App, Bounds, Context, Pixels, RenderImage, ScrollHandle, Task, Window};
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

/// Cache key for laid-out PDF page rectangles (`(zoom, stage_w, stage_h)` in IEEE-754 bits plus
/// `page_count` so document loads or test mutations automatically invalidate stale layouts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PdfPageLayoutKey {
    pub(super) zoom_bits: u32,
    pub(super) stage_w_bits: u32,
    pub(super) stage_h_bits: u32,
    pub(super) page_count: usize,
}

/// A PDF's parsed document, page geometry, scroll handle, and lazily rendered page textures.
pub(super) struct PdfPlayback {
    /// True while downloading and parsing the PDF document itself.
    pub(super) loading_doc: bool,
    /// Parsed `hayro` PDF document reused across lazy page rasterizations.
    pub(super) doc: Option<PdfDoc>,
    /// Visual `(width_pt, height_pt)` of every page in PDF points (`0..page_count`).
    pub(super) page_dims: Vec<(f32, f32)>,
    /// Cached laid-out main-stage page rectangles keyed by `(zoom, stage_w, stage_h, page_count)`.
    pub(super) cached_page_layout: Option<(PdfPageLayoutKey, Rc<Vec<super::pdf::PdfPageRect>>)>,
    /// Cached laid-out left minimap thumbnail geometries keyed by `page_count`.
    pub(super) cached_minimap_layout: Option<(usize, Rc<Vec<super::pdf::PdfMinimapItem>>)>,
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
    /// Legacy test-only override used by existing `image_viewer/tests.rs` rendering-state coverage;
    /// production code tracks in-flight renders exclusively in `render_tasks`.
    #[cfg(test)]
    pub(super) rendering: HashSet<(u32, u32)>,
    /// In-flight minimap thumbnail rasterizations (`page_index`).
    pub(super) rendering_thumbs: HashSet<u32>,
    /// In-flight per-page text extractions (`page_index`).
    pub(super) extracting_text: HashSet<u32>,
    /// Failed full-page rasterizations (`(page_index, render_tier_w)`) so errors never spin-loop.
    pub(super) failed_pages: HashSet<(u32, u32)>,
    /// Failed minimap thumbnail rasterizations (`page_index`).
    pub(super) failed_thumbs: HashSet<u32>,
    /// Failed per-page text extractions (`page_index`).
    pub(super) failed_texts: HashSet<u32>,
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
    /// Active per-page render tasks keyed by `page_index`, storing `(render_tier_w, task)`.
    /// Replacing an entry cancels the superseded tier's task cleanly without leaving stale
    /// in-flight markers behind.
    pub(super) render_tasks: HashMap<u32, (u32, Task<()>)>,
    /// Active per-page minimap thumbnail render tasks (dropped on close or item switch).
    pub(super) thumb_tasks: HashMap<u32, Task<()>>,
    /// Active per-page text extraction tasks (dropped on close or item switch to cancel).
    pub(super) text_tasks: HashMap<u32, Task<()>>,
}

impl PdfPlayback {
    /// Whether `page_ix` currently has an in-flight render task at `tier_w`.
    pub(super) fn is_rendering_page_at_tier(&self, page_ix: u32, tier_w: u32) -> bool {
        self.render_tasks
            .get(&page_ix)
            .is_some_and(|(active_tier, _)| *active_tier == tier_w)
    }

    /// Whether `page_ix` currently has any in-flight page rasterization.
    pub(super) fn is_rendering_page(&self, page_ix: u32) -> bool {
        #[cfg(test)]
        if self.rendering.iter().any(|&(p, _)| p == page_ix) {
            return true;
        }
        self.render_tasks.contains_key(&page_ix)
    }

    /// Cached main-stage page layout for `(stage_w, stage_h, zoom)`, recomputed only when
    /// viewport size, zoom level, or page count changes.
    pub(super) fn page_layout(
        &mut self,
        stage_w: f32,
        stage_h: f32,
        zoom: f32,
    ) -> Rc<Vec<super::pdf::PdfPageRect>> {
        let key = PdfPageLayoutKey {
            zoom_bits: zoom.to_bits(),
            stage_w_bits: stage_w.to_bits(),
            stage_h_bits: stage_h.to_bits(),
            page_count: self.page_dims.len(),
        };
        if let Some((cached_key, cached)) = &self.cached_page_layout
            && *cached_key == key
        {
            return Rc::clone(cached);
        }
        let computed = Rc::new(super::pdf::pdf_page_layout(
            &self.page_dims,
            stage_w,
            stage_h,
            zoom,
        ));
        self.cached_page_layout = Some((key, Rc::clone(&computed)));
        computed
    }

    /// Cached left minimap layout, recomputed only when `page_dims` changes.
    pub(super) fn minimap_layout(&mut self) -> Rc<Vec<super::pdf::PdfMinimapItem>> {
        let len = self.page_dims.len();
        if let Some((cached_len, cached)) = &self.cached_minimap_layout
            && *cached_len == len
        {
            return Rc::clone(cached);
        }
        let computed = Rc::new(super::pdf::pdf_minimap_layout(&self.page_dims));
        self.cached_minimap_layout = Some((len, Rc::clone(&computed)));
        computed
    }
}

/// Evict uniquely-owned PDF page and minimap-thumbnail textures from GPUI's sprite atlas across
/// all windows when tearing down a [`PdfPlayback`]. Textures still referenced elsewhere (such as
/// `PdfRenderCache`) are left resident for instant cache hits; returns the number of textures
/// evicted.
fn evict_pdf_playback_textures(
    pb: &mut PdfPlayback,
    mut window: Option<&mut Window>,
    cx: &mut App,
) -> usize {
    let mut evicted = 0;
    for (_, (_, img)) in pb.pages.drain() {
        if Arc::strong_count(&img) == 1 {
            crate::media::evict_pdf_image(img, window.as_deref_mut(), cx);
            evicted += 1;
        }
    }
    for (_, img) in pb.thumbs.drain() {
        if Arc::strong_count(&img) == 1 {
            crate::media::evict_pdf_image(img, window.as_deref_mut(), cx);
            evicted += 1;
        }
    }
    evicted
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
        self.stop_playback_in(Some(window), cx);
        match self.current().media.clone() {
            ViewerMedia::Image => {}
            ViewerMedia::Pdf(_) => self.open_pdf_document(window, cx),
            ViewerMedia::Video(video) => self.start_video(video, window, cx),
        }
    }

    /// Stop and drop any active video player and background tasks immediately.
    pub fn stop_video(&mut self) {
        if matches!(self.playback, Some(Playback::Video(_))) {
            self.stop_playback(None);
        }
    }

    /// Stop and drop any active PDF render tasks and page state immediately.
    pub fn stop_pdf(&mut self, window: Option<&mut Window>, cx: &mut App) {
        if matches!(self.playback, Some(Playback::Pdf(_))) {
            self.stop_playback_in(window, cx);
        }
    }

    /// Drop the playback and its tasks without an `App` handle (used from `Drop` and `stop_video`);
    /// a load still in flight lands on a newer generation.
    pub(super) fn stop_playback(&mut self, _window: Option<&mut Window>) {
        self.media_gen = self.media_gen.wrapping_add(1);
        let _ = self.playback.take();
    }

    /// Drop the playback and its tasks, immediately evicting any uniquely-owned PDF page/thumbnail
    /// textures from GPUI's sprite atlas across all windows so stepping away from a PDF never
    /// leaks GPU memory.
    pub(super) fn stop_playback_in(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.media_gen = self.media_gen.wrapping_add(1);
        if let Some(Playback::Pdf(mut pb)) = self.playback.take() {
            evict_pdf_playback_textures(&mut pb, window, cx);
        }
    }

    /// Evict decoded full-resolution image and PDF page textures loaded by this viewer from GPUI's
    /// window & asset caches and immediately stop any active video playback or PDF render tasks.
    pub fn evict_assets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_video();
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
        self.stop_pdf(Some(window), cx);
        self.image_cache
            .update(cx, |cache, cx| cache.clear(Some(window), cx));
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Entity, IntoElement, Render};

    use super::*;
    use crate::image_viewer::item::{ViewerImage, ViewerPdf, empty_placeholder_source};

    fn dummy_texture() -> Arc<RenderImage> {
        let buf = image::RgbaImage::new(2, 2);
        Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
            buf
        )]))
    }

    fn empty_pdf_playback() -> PdfPlayback {
        PdfPlayback {
            loading_doc: false,
            doc: None,
            page_dims: Vec::new(),
            cached_page_layout: None,
            cached_minimap_layout: None,
            page_index: 0,
            page_count: None,
            pages: HashMap::new(),
            thumbs: HashMap::new(),
            page_texts: HashMap::new(),
            page_bounds: HashMap::new(),
            selection: None,
            rendering: HashSet::new(),
            rendering_thumbs: HashSet::new(),
            extracting_text: HashSet::new(),
            failed_pages: HashSet::new(),
            failed_thumbs: HashSet::new(),
            failed_texts: HashSet::new(),
            error: None,
            scroll: ScrollHandle::new(),
            minimap_scroll: ScrollHandle::new(),
            last_synced_minimap_page: None,
            _doc_task: None,
            render_tasks: HashMap::new(),
            thumb_tasks: HashMap::new(),
            text_tasks: HashMap::new(),
        }
    }

    #[gpui::test]
    fn evict_pdf_playback_textures_drops_only_uniquely_owned_pages_and_thumbs(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, vcx) = cx.add_window_view(|_, _| gpui::Empty);
        let deferred_weak = vcx.update(|window, cx| {
            let unique_page = dummy_texture();
            let unique_page_weak = Arc::downgrade(&unique_page);
            let shared_page = dummy_texture();
            let shared_cache_hold = Arc::clone(&shared_page);
            let thumb0 = dummy_texture();
            let thumb0_weak = Arc::downgrade(&thumb0);
            let thumb1 = dummy_texture();
            let thumb1_weak = Arc::downgrade(&thumb1);

            let mut pb = empty_pdf_playback();
            pb.pages.insert(0, (1200, unique_page));
            pb.pages.insert(1, (1200, shared_page));
            pb.thumbs.insert(0, thumb0);
            pb.thumbs.insert(1, thumb1);

            let evicted = evict_pdf_playback_textures(&mut pb, Some(window), cx);
            assert_eq!(
                evicted, 3,
                "only the 1 uniquely-owned page and 2 minimap thumbs should be evicted"
            );
            assert!(pb.pages.is_empty());
            assert!(pb.thumbs.is_empty());
            assert!(unique_page_weak.upgrade().is_none());
            assert!(thumb0_weak.upgrade().is_none());
            assert!(thumb1_weak.upgrade().is_none());
            assert_eq!(
                Arc::strong_count(&shared_cache_hold),
                1,
                "shared texture held by PdfRenderCache must remain alive"
            );

            // Evicting with `window: None` while a window update is active queues the drop onto
            // GPUI's `pending_image_drops` stack and releases it as soon as the window update exits.
            let deferred_page = dummy_texture();
            let deferred_weak = Arc::downgrade(&deferred_page);
            pb.pages.insert(0, (1200, deferred_page));
            assert_eq!(evict_pdf_playback_textures(&mut pb, None, cx), 1);
            deferred_weak
        });
        assert!(
            deferred_weak.upgrade().is_none(),
            "queued pending_image_drops texture must be released once window update exits"
        );

        // Evicting with `window: None` outside an active window update drops immediately.
        cx.update(|cx| {
            let mut pb = empty_pdf_playback();
            let headless_page = dummy_texture();
            let headless_weak = Arc::downgrade(&headless_page);
            pb.pages.insert(0, (1200, headless_page));
            assert_eq!(evict_pdf_playback_textures(&mut pb, None, cx), 1);
            assert!(
                headless_weak.upgrade().is_none(),
                "headless eviction with no borrowed window must release texture immediately"
            );
        });
    }

    #[gpui::test]
    fn stepping_away_from_pdf_stops_playback_and_releases_unique_textures(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let items = Rc::new(vec![
            ViewerImage {
                source: empty_placeholder_source(),
                name: "deck.pdf".into(),
                user: None,
                taken_at: None,
                download: None,
                media: ViewerMedia::Pdf(ViewerPdf {
                    file_id: "F_PDF_STEP_EVICT".into(),
                    url: String::new(),
                    local_path: None,
                }),
            },
            ViewerImage {
                source: empty_placeholder_source(),
                name: "photo.png".into(),
                user: None,
                taken_at: None,
                download: None,
                media: ViewerMedia::Image,
            },
        ]);

        let (host, vcx) = cx.add_window_view(|window, cx| {
            let entity = ImageViewer::new(
                Arc::new(crate::fixtures::load()),
                "#eng".into(),
                items,
                0,
                window,
                cx,
            );
            struct Host(Entity<ImageViewer>);
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    self.0.clone()
                }
            }
            Host(entity)
        });

        vcx.update(|window, cx| {
            let iv = host.read(cx).0.clone();
            let unique_page = dummy_texture();
            let unique_page_weak = Arc::downgrade(&unique_page);
            let shared_page = dummy_texture();
            let shared_hold = Arc::clone(&shared_page);
            let thumb = dummy_texture();
            let thumb_weak = Arc::downgrade(&thumb);

            let gen_before = iv.update(cx, |v, _| {
                let mut pb = empty_pdf_playback();
                pb.pages.insert(0, (1200, unique_page));
                pb.pages.insert(1, (1200, shared_page));
                pb.thumbs.insert(0, thumb);
                v.playback = Some(Playback::Pdf(Box::new(pb)));
                v.media_gen
            });

            // Stepping from PDF -> Image calls sync_current_media -> stop_playback(Some(window)).
            iv.update(cx, |v, cx| v.step(1, window, cx));
            assert!(!iv.read(cx).is_pdf());
            assert!(iv.read(cx).pdf_playback().is_none());
            assert!(iv.read(cx).media_gen > gen_before);
            assert!(
                unique_page_weak.upgrade().is_none(),
                "uniquely-owned PDF page texture must be evicted on step away"
            );
            assert!(
                thumb_weak.upgrade().is_none(),
                "minimap thumbnail texture must be evicted on step away"
            );
            assert_eq!(
                Arc::strong_count(&shared_hold),
                1,
                "externally cached PDF page texture must remain valid after stepping away"
            );

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });
    }
}
