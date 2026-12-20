//! Bounded LRU cache and pure-Rust (`hayro`) background rasterizer for in-app PDF previews &
//! scrollable multi-page document viewing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::gpui::{
    AnyWindowHandle, App, BackgroundExecutor, EntityId, Global, RenderImage, Window,
};
use slackless_core::huddle::{PdfDoc, PdfPageText, RenderedPdfBgra};

use super::audio_player::fetch_cached_media;
use super::downloads::fetcher_for_url;

/// Maximum rendered PDF page textures kept in memory simultaneously across all open documents.
const MAX_CACHED_PDF_PAGES: usize = 32;
/// Maximum total decoded BGRA bytes (`width * height * 4`) of cached PDF pages (96 MiB). Enough to
/// keep ~8-12 crisp high-DPI viewer pages warm while scrolling without unbounded GPU growth.
const MAX_CACHED_PDF_BYTES: u64 = 96 * 1024 * 1024;
/// Default inline preview thumbnail box for PDF attachment cards.
const INLINE_PDF_THUMB_W: u32 = 680;
const INLINE_PDF_THUMB_H: u32 = 380;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PdfPageKey {
    file_id: String,
    page_index: u32,
    max_w: u32,
    max_h: u32,
}

/// Cached rendered page GPU texture ready for GPUI (`ImageSource::Render`).
#[derive(Clone)]
pub struct CachedPdfPage {
    pub image: Arc<RenderImage>,
    /// Decoded BGRA texture size (`width * height * 4`) charged against [`MAX_CACHED_PDF_BYTES`].
    pub decoded_bytes: u64,
}

impl CachedPdfPage {
    /// Wrap a rendered page, computing its decoded BGRA footprint from pixel dimensions.
    pub fn new(image: Arc<RenderImage>, width: u32, height: u32) -> Self {
        Self {
            image,
            decoded_bytes: decoded_bgra_bytes(width, height),
        }
    }
}

/// Decoded 4-byte-per-pixel texture size for a `width x height` page.
pub(crate) fn decoded_bgra_bytes(width: u32, height: u32) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4)
}

/// Wrap raw BGRA bytes from `hayro` directly into a GPUI [`RenderImage`] with zero PNG
/// encode/decode overhead.
pub(crate) fn bgra_to_cached_pdf_page(rendered: RenderedPdfBgra) -> Result<CachedPdfPage, String> {
    if rendered.width == 0 || rendered.height == 0 {
        return Err("rendered PDF page has zero dimensions".to_owned());
    }
    let rgba = image::RgbaImage::from_raw(rendered.width, rendered.height, rendered.bgra_bytes)
        .ok_or_else(|| "rendered PDF BGRA buffer length mismatch".to_owned())?;
    let image = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
        rgba
    )]));
    Ok(CachedPdfPage::new(image, rendered.width, rendered.height))
}

#[derive(Default)]
struct PdfRenderCache {
    generation: u64,
    pages: HashMap<PdfPageKey, CachedPdfPage>,
    order: VecDeque<PdfPageKey>,
    /// Sum of `decoded_bytes` across `pages`.
    total_bytes: u64,
    page_counts: HashMap<String, u32>,
    thumb_in_flight: HashSet<String>,
    thumb_failed: HashSet<String>,
    thumb_waiters: HashMap<String, Vec<EntityId>>,
}

impl Global for PdfRenderCache {}

impl PdfRenderCache {
    fn register_thumb_waiter(&mut self, file_id: &str, view: EntityId) {
        let waiters = self.thumb_waiters.entry(file_id.to_owned()).or_default();
        if !waiters.contains(&view) {
            waiters.push(view);
        }
    }
    fn get_page(&mut self, key: &PdfPageKey) -> Option<CachedPdfPage> {
        let hit = self.pages.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(hit)
    }

    fn insert_page(&mut self, key: PdfPageKey, page: CachedPdfPage) -> Vec<CachedPdfPage> {
        self.insert_page_bounded(key, page, MAX_CACHED_PDF_PAGES, MAX_CACHED_PDF_BYTES)
    }

    /// Insert `page`, then evict least-recently-used pages until both the page-count and decoded
    /// byte budgets hold. The just-inserted page is always kept (even if it alone exceeds the
    /// byte budget) so the visible page never thrashes.
    fn insert_page_bounded(
        &mut self,
        key: PdfPageKey,
        page: CachedPdfPage,
        max_pages: usize,
        max_bytes: u64,
    ) -> Vec<CachedPdfPage> {
        let mut evicted_pages = Vec::new();
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        self.total_bytes = self.total_bytes.saturating_add(page.decoded_bytes);
        if let Some(replaced) = self.pages.insert(key.clone(), page) {
            self.total_bytes = self.total_bytes.saturating_sub(replaced.decoded_bytes);
            evicted_pages.push(replaced);
        }
        self.order.push_back(key);
        while self.order.len() > 1 && (self.order.len() > max_pages || self.total_bytes > max_bytes)
        {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.pages.remove(&evicted) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.decoded_bytes);
                evicted_pages.push(removed);
            }
        }
        evicted_pages
    }

    fn take_viewer_pages(&mut self, file_ids: &[String]) -> Vec<CachedPdfPage> {
        if file_ids.is_empty() {
            return Vec::new();
        }
        let mut removed = Vec::new();
        self.order.retain(|k| {
            let is_viewer_page = k.max_w != INLINE_PDF_THUMB_W || k.max_h != INLINE_PDF_THUMB_H;
            let matches = is_viewer_page && file_ids.iter().any(|id| id == &k.file_id);
            if matches && let Some(page) = self.pages.remove(k) {
                removed.push(page);
            }
            !matches
        });
        let freed: u64 = removed.iter().map(|p| p.decoded_bytes).sum();
        self.total_bytes = self.total_bytes.saturating_sub(freed);
        removed
    }

    fn take_all(&mut self) -> Vec<CachedPdfPage> {
        self.generation = self.generation.wrapping_add(1);
        self.order.clear();
        self.total_bytes = 0;
        self.page_counts.clear();
        self.thumb_in_flight.clear();
        self.thumb_failed.clear();
        self.thumb_waiters.clear();
        self.pages.drain().map(|(_, page)| page).collect()
    }
}

/// Drop a decoded PDF page texture from GPUI's sprite atlas across all open windows so evicted
/// pages never leak Metal/GPU memory (even in multi-window setups or when `window` is `None`).
pub(crate) fn evict_pdf_image(image: Arc<RenderImage>, window: Option<&mut Window>, cx: &mut App) {
    cx.drop_image(image, window);
}

/// Drop displaced PDF textures from the originating window (and all sibling windows), falling back
/// to an app-wide `cx.drop_image(..., None)` drop if `win` has already closed.
fn evict_pdf_pages_for_window(evicted: Vec<CachedPdfPage>, win: AnyWindowHandle, cx: &mut App) {
    if evicted.is_empty() {
        return;
    }
    let updated = win.update(cx, |_, window, cx| {
        for old in &evicted {
            evict_pdf_image(old.image.clone(), Some(window), cx);
        }
    });
    if updated.is_err() {
        for old in evicted {
            evict_pdf_image(old.image, None, cx);
        }
    }
}

/// Evict all full-resolution viewer PDF pages for `file_ids` from both the bounded LRU cache and
/// GPUI's window texture atlas (keeping compact inline card thumbnails intact).
pub fn evict_viewer_pdf_pages(file_ids: &[String], window: &mut Window, cx: &mut App) {
    let evicted = if cx.has_global::<PdfRenderCache>() {
        cx.global_mut::<PdfRenderCache>()
            .take_viewer_pages(file_ids)
    } else {
        Vec::new()
    };
    for page in evicted {
        evict_pdf_image(page.image, Some(window), cx);
    }
}

/// Clear inline PDF thumbnail failure markers (e.g. after network reconnect) so cards whose
/// thumbnail fetch failed transiently while offline retry on the next render.
pub(super) fn reset_failed_pdf_thumbs(cx: &mut App) -> usize {
    if !cx.has_global::<PdfRenderCache>() {
        return 0;
    }
    let cache = cx.global_mut::<PdfRenderCache>();
    let count = cache.thumb_failed.len();
    cache.thumb_failed.clear();
    count
}

/// Clear all cached PDF pages, thumbnails, and failure markers on workspace switch, releasing
/// their GPUI window textures.
pub fn clear_pdf_cache(window: &mut Window, cx: &mut App) {
    let evicted = if cx.has_global::<PdfRenderCache>() {
        cx.global_mut::<PdfRenderCache>().take_all()
    } else {
        Vec::new()
    };
    for page in evicted {
        evict_pdf_image(page.image, Some(window), cx);
    }
}

/// `(cached_pages, decoded_bytes)` currently held by the PDF page cache (diagnostics).
pub fn pdf_cache_usage(cx: &App) -> (usize, u64) {
    cx.try_global::<PdfRenderCache>()
        .map_or((0, 0), |cache| (cache.pages.len(), cache.total_bytes))
}

/// Cached page count for `file_id`, if already inspected.
pub fn cached_pdf_page_count(file_id: &str, cx: &App) -> Option<u32> {
    cx.try_global::<PdfRenderCache>()?
        .page_counts
        .get(file_id)
        .copied()
}

/// Record the inspected page count for `file_id` so inline attachment cards can show `N pages`.
pub fn store_pdf_page_count(file_id: String, page_count: u32, cx: &mut App) {
    if page_count > 0 {
        cx.default_global::<PdfRenderCache>()
            .page_counts
            .insert(file_id, page_count);
    }
}

/// Cached rendered page for `(file_id, page_index, max_w, max_h)`, if present in LRU memory.
pub fn cached_pdf_page(
    file_id: &str,
    page_index: u32,
    max_w: u32,
    max_h: u32,
    cx: &mut App,
) -> Option<CachedPdfPage> {
    let key = PdfPageKey {
        file_id: file_id.to_owned(),
        page_index,
        max_w,
        max_h,
    };
    cx.default_global::<PdfRenderCache>().get_page(&key)
}

/// Store a rendered PDF page and page count in the bounded LRU cache, evicting displaced GPU
/// textures from GPUI's window sprite atlas.
#[allow(clippy::too_many_arguments)]
pub fn store_cached_pdf_page(
    file_id: String,
    page_index: u32,
    max_w: u32,
    max_h: u32,
    page_count: u32,
    page: CachedPdfPage,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let evicted = {
        let cache = cx.default_global::<PdfRenderCache>();
        if page_count > 0 {
            cache.page_counts.insert(file_id.clone(), page_count);
        }
        cache.insert_page(
            PdfPageKey {
                file_id,
                page_index,
                max_w,
                max_h,
            },
            page,
        )
    };
    let mut window = window;
    for old in evicted {
        evict_pdf_image(old.image, window.as_deref_mut(), cx);
    }
}

/// Cached page-1 inline thumbnail for a PDF card, if already rendered.
pub fn cached_pdf_inline_thumb(file_id: &str, cx: &App) -> Option<Arc<RenderImage>> {
    let key = PdfPageKey {
        file_id: file_id.to_owned(),
        page_index: 0,
        max_w: INLINE_PDF_THUMB_W,
        max_h: INLINE_PDF_THUMB_H,
    };
    cx.try_global::<PdfRenderCache>()?
        .pages
        .get(&key)
        .map(|p| p.image.clone())
}

/// Whether local PDF page-1 thumbnail rasterization failed for `file_id` (lets cards whose remote
/// thumbnail also failed collapse the empty preview box cleanly).
pub fn pdf_inline_thumb_failed(file_id: &str, cx: &App) -> bool {
    cx.try_global::<PdfRenderCache>()
        .is_some_and(|cache| cache.thumb_failed.contains(file_id))
}

/// Lazily fetch and rasterize page 1 of a PDF file for its inline chat attachment card when
/// Slack did not provide a decodable PNG preview thumbnail.
pub fn request_pdf_inline_thumb(file_id: String, url: String, window: &mut Window, cx: &mut App) {
    if url.is_empty() {
        return;
    }
    let key = PdfPageKey {
        file_id: file_id.clone(),
        page_index: 0,
        max_w: INLINE_PDF_THUMB_W,
        max_h: INLINE_PDF_THUMB_H,
    };
    {
        let cache = cx.default_global::<PdfRenderCache>();
        if cache.pages.contains_key(&key) || cache.thumb_failed.contains(&file_id) {
            return;
        }
        if cache.thumb_in_flight.contains(&file_id) {
            cache.register_thumb_waiter(&file_id, window.current_view());
            return;
        }
    }
    let Some(fetcher) = fetcher_for_url(&url, cx) else {
        return;
    };
    let owner_view = window.current_view();
    let gen_id = {
        let cache = cx.default_global::<PdfRenderCache>();
        cache.register_thumb_waiter(&file_id, owner_view);
        cache.thumb_in_flight.insert(file_id.clone());
        cache.generation
    };
    let win = window.window_handle();
    let fid = file_id.clone();
    cx.spawn(async move |cx| {
        let bg = cx.background_executor().clone();
        let path_res =
            fetch_cached_media(fetcher, fid.clone(), url, "pdf".into(), bg.clone()).await;
        let rendered = match path_res {
            Ok(path) => {
                bg.spawn(async move {
                    let doc = PdfDoc::open(&path).map_err(|e| e.to_string())?;
                    let count = doc.page_count();
                    let bgra = doc
                        .render_page_bgra(0, INLINE_PDF_THUMB_W, INLINE_PDF_THUMB_H)
                        .map_err(|e| e.to_string())?;
                    let page = bgra_to_cached_pdf_page(bgra)?;
                    Ok::<_, String>((count, page))
                })
                .await
            }
            Err(err) => Err(err),
        };
        cx.update(|cx| {
            let (evicted, waiters) = {
                let cache = cx.default_global::<PdfRenderCache>();
                if cache.generation != gen_id {
                    return;
                }
                cache.thumb_in_flight.remove(&fid);
                let waiters = cache.thumb_waiters.remove(&fid).unwrap_or_default();
                let evicted = match rendered {
                    Ok((count, page)) => {
                        cache.page_counts.insert(fid.clone(), count);
                        cache.insert_page(key, page)
                    }
                    Err(_) => {
                        cache.thumb_failed.insert(fid);
                        Vec::new()
                    }
                };
                (evicted, waiters)
            };
            evict_pdf_pages_for_window(evicted, win, cx);
            for view_id in waiters {
                cx.notify(view_id);
            }
        });
    })
    .detach();
}

/// Fetch (or reuse local path / disk cache) and parse a PDF document once off the UI thread.
pub(crate) async fn fetch_open_pdf_doc(
    fetcher: Option<slackless_core::Fetcher>,
    file_id: String,
    url: String,
    local_path: Option<PathBuf>,
    bg: BackgroundExecutor,
) -> Result<PdfDoc, String> {
    let path = if let Some(local) = local_path {
        local
    } else {
        let fetcher =
            fetcher.ok_or_else(|| "PDF preview requires a signed-in workspace.".to_owned())?;
        fetch_cached_media(fetcher, file_id, url, "pdf".into(), bg.clone()).await?
    };

    bg.spawn(async move { PdfDoc::open(&path).map_err(|e| e.to_string()) })
        .await
}

/// Rasterize one page of an already-opened [`PdfDoc`] off the UI thread into a GPUI texture.
pub(crate) async fn render_pdf_doc_page(
    doc: PdfDoc,
    page_index: u32,
    max_dims: (u32, u32),
    bg: BackgroundExecutor,
) -> Result<CachedPdfPage, String> {
    let (max_w, max_h) = max_dims;
    bg.spawn(async move {
        let rendered = doc
            .render_page_bgra(page_index, max_w, max_h)
            .map_err(|e| e.to_string())?;
        bgra_to_cached_pdf_page(rendered)
    })
    .await
}

/// Extract selectable text and character bounding boxes for one page of an already-opened
/// [`PdfDoc`] off the UI thread.
pub(crate) async fn extract_pdf_doc_page_text(
    doc: PdfDoc,
    page_index: u32,
    bg: BackgroundExecutor,
) -> Result<Arc<PdfPageText>, String> {
    bg.spawn(async move {
        doc.extract_page_text(page_index)
            .map(Arc::new)
            .map_err(|e| e.to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_render_image(w: u32, h: u32) -> Arc<RenderImage> {
        let buf = image::RgbaImage::new(w.max(1), h.max(1));
        Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
            buf
        )]))
    }

    #[test]
    fn pdf_render_cache_evicts_oldest_entries_beyond_capacity() {
        let mut cache = PdfRenderCache::default();
        let dummy_img = dummy_render_image(2, 2);
        for i in 0..(MAX_CACHED_PDF_PAGES + 4) {
            let key = PdfPageKey {
                file_id: format!("F{i}"),
                page_index: 0,
                max_w: 800,
                max_h: 800,
            };
            let displaced = cache.insert_page(key, CachedPdfPage::new(dummy_img.clone(), 10, 10));
            if i >= MAX_CACHED_PDF_PAGES {
                assert_eq!(displaced.len(), 1);
            } else {
                assert!(displaced.is_empty());
            }
        }
        assert_eq!(cache.pages.len(), MAX_CACHED_PDF_PAGES);
        assert_eq!(cache.order.len(), MAX_CACHED_PDF_PAGES);
        assert!(
            cache
                .get_page(&PdfPageKey {
                    file_id: "F0".into(),
                    page_index: 0,
                    max_w: 800,
                    max_h: 800,
                })
                .is_none()
        );
        assert!(
            cache
                .get_page(&PdfPageKey {
                    file_id: format!("F{}", MAX_CACHED_PDF_PAGES + 3),
                    page_index: 0,
                    max_w: 800,
                    max_h: 800,
                })
                .is_some()
        );
    }

    fn key(id: &str, w: u32) -> PdfPageKey {
        PdfPageKey {
            file_id: id.to_owned(),
            page_index: 0,
            max_w: w,
            max_h: w,
        }
    }

    #[test]
    fn pdf_render_cache_enforces_decoded_byte_budget_lru() {
        let mut cache = PdfRenderCache::default();
        let img = dummy_render_image(2, 2);
        assert_eq!(decoded_bgra_bytes(1600, 1600), 1600 * 1600 * 4);
        let page = |w: u32| CachedPdfPage::new(img.clone(), w, w);

        let budget = 3 * decoded_bgra_bytes(100, 100);
        for id in ["A", "B", "C"] {
            assert!(
                cache
                    .insert_page_bounded(key(id, 100), page(100), 24, budget)
                    .is_empty()
            );
        }
        assert_eq!(cache.total_bytes, budget);
        assert!(cache.get_page(&key("A", 100)).is_some());
        let evicted = cache.insert_page_bounded(key("D", 100), page(100), 24, budget);
        assert_eq!(evicted.len(), 1);
        assert!(!cache.pages.contains_key(&key("B", 100)));
        assert!(cache.pages.contains_key(&key("A", 100)));
        assert_eq!(cache.total_bytes, budget);

        let evicted = cache.insert_page_bounded(key("HUGE", 400), page(400), 24, budget);
        assert_eq!(evicted.len(), 3);
        assert_eq!(cache.pages.len(), 1);
        assert_eq!(cache.order.len(), 1);
        assert_eq!(cache.total_bytes, decoded_bgra_bytes(400, 400));

        let replaced = cache.insert_page_bounded(key("HUGE", 400), page(10), 24, budget);
        assert_eq!(replaced.len(), 1);
        assert_eq!(cache.total_bytes, decoded_bgra_bytes(10, 10));

        cache.insert_page_bounded(key("V", 1600), page(50), 24, u64::MAX);
        let before = cache.total_bytes;
        let removed = cache.take_viewer_pages(&["V".to_owned()]);
        assert_eq!(removed.len(), 1);
        assert_eq!(cache.total_bytes, before - decoded_bgra_bytes(50, 50));
        cache.take_all();
        assert_eq!(cache.total_bytes, 0);
        assert!(cache.pages.is_empty());
    }

    #[test]
    fn default_pdf_cache_budget_caps_full_res_viewer_pages_below_count_cap() {
        let mut cache = PdfRenderCache::default();
        let img = dummy_render_image(2, 2);
        for i in 0..MAX_CACHED_PDF_PAGES {
            cache.insert_page(
                key(&format!("P{i}"), 1600),
                CachedPdfPage::new(img.clone(), 1600, 1600),
            );
        }
        // 1600x1600 BGRA = 10 MiB each -> 9 fit in 96 MiB despite the 32-page count cap.
        assert_eq!(cache.pages.len(), 9);
        assert!(cache.total_bytes <= MAX_CACHED_PDF_BYTES);
    }

    #[gpui::test]
    fn evict_viewer_pdf_pages_clears_full_res_and_retains_inline_thumbs(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_, cx) = cx.add_window_view(|_, _| gpui::Empty);
        let inline_img = dummy_render_image(4, 4);
        let viewer_img = dummy_render_image(4, 4);

        cx.update(|window, cx| {
            store_cached_pdf_page(
                "F_EVICT".into(),
                0,
                INLINE_PDF_THUMB_W,
                INLINE_PDF_THUMB_H,
                3,
                CachedPdfPage::new(inline_img.clone(), INLINE_PDF_THUMB_W, INLINE_PDF_THUMB_H),
                Some(window),
                cx,
            );
            store_cached_pdf_page(
                "F_EVICT".into(),
                0,
                1600,
                1600,
                3,
                CachedPdfPage::new(viewer_img.clone(), 1600, 1600),
                Some(window),
                cx,
            );
            assert!(
                cached_pdf_page("F_EVICT", 0, INLINE_PDF_THUMB_W, INLINE_PDF_THUMB_H, cx).is_some()
            );
            assert!(cached_pdf_page("F_EVICT", 0, 1600, 1600, cx).is_some());

            evict_viewer_pdf_pages(&["F_EVICT".to_owned()], window, cx);

            assert!(
                cached_pdf_page("F_EVICT", 0, 1600, 1600, cx).is_none(),
                "full-res viewer page must be evicted on viewer close"
            );
            assert!(
                cached_pdf_page("F_EVICT", 0, INLINE_PDF_THUMB_W, INLINE_PDF_THUMB_H, cx).is_some(),
                "inline thumbnail must stay cached after viewer close"
            );
            assert!(cached_pdf_inline_thumb("F_EVICT", cx).is_some());
            assert_eq!(cached_pdf_page_count("F_EVICT", cx), Some(3));
            let (pages_left, bytes_left) = pdf_cache_usage(cx);
            assert_eq!(pages_left, 1);
            assert!(bytes_left > 0);

            store_pdf_page_count("F_CNT".into(), 7, cx);
            store_pdf_page_count("F_ZERO".into(), 0, cx);
            assert_eq!(cached_pdf_page_count("F_CNT", cx), Some(7));
            assert_eq!(cached_pdf_page_count("F_ZERO", cx), None);

            cx.default_global::<PdfRenderCache>()
                .thumb_failed
                .insert("F_FAIL".into());
            assert_eq!(reset_failed_pdf_thumbs(cx), 1);
            assert_eq!(reset_failed_pdf_thumbs(cx), 0);

            request_pdf_inline_thumb("F_EMPTY".into(), String::new(), window, cx);
            request_pdf_inline_thumb(
                "F_NOFETCH".into(),
                "https://example.invalid/doc.pdf".into(),
                window,
                cx,
            );
            assert!(
                !cx.default_global::<PdfRenderCache>()
                    .thumb_in_flight
                    .contains("F_NOFETCH"),
                "missing fetcher must clear thumb_in_flight"
            );

            let gen_before = cx.default_global::<PdfRenderCache>().generation;
            clear_pdf_cache(window, cx);
            assert_eq!(
                cx.default_global::<PdfRenderCache>().generation,
                gen_before.wrapping_add(1),
                "clear_pdf_cache must bump generation so in-flight thumbs cannot repopulate"
            );
            assert!(
                cached_pdf_page("F_EVICT", 0, INLINE_PDF_THUMB_W, INLINE_PDF_THUMB_H, cx).is_none()
            );
            assert_eq!(pdf_cache_usage(cx), (0, 0));
        });
    }

    #[gpui::test]
    fn thumb_waiters_deduplicates_multiple_views_and_clears_on_workspace_switch(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{AppContext as _, Context, IntoElement, Render, div};

        struct PdfRequesterHost;
        impl Render for PdfRequesterHost {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                request_pdf_inline_thumb(
                    "F_MULTI".into(),
                    "https://example.invalid/multi.pdf".into(),
                    window,
                    cx,
                );
                div()
            }
        }

        let (root, vcx) = cx.add_window_view(|_, _| PdfRequesterHost);
        vcx.update(|window, cx| {
            let v1 = cx.new(|_| gpui::Empty).entity_id();
            let v2 = cx.new(|_| gpui::Empty).entity_id();
            let root_id = root.entity_id();

            {
                let cache = cx.default_global::<PdfRenderCache>();
                cache.thumb_in_flight.insert("F_MULTI".into());
                cache.register_thumb_waiter("F_MULTI", v1);
                cache.register_thumb_waiter("F_MULTI", v2);
                cache.register_thumb_waiter("F_MULTI", v1);
                assert_eq!(
                    cache.thumb_waiters.get("F_MULTI").map(Vec::as_slice),
                    Some(&[v1, v2][..]),
                    "register_thumb_waiter must keep multiple distinct EntityIds without duplicates"
                );
            }

            // Drawing the host twice while in-flight appends the host's view once without duplicates.
            root.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            root.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            assert_eq!(
                cx.default_global::<PdfRenderCache>()
                    .thumb_waiters
                    .get("F_MULTI")
                    .map(Vec::as_slice),
                Some(&[v1, v2, root_id][..]),
                "in-flight request_pdf_inline_thumb must append current_view without duplicates"
            );

            assert!(!pdf_inline_thumb_failed("F_MULTI", cx));
            cx.default_global::<PdfRenderCache>()
                .thumb_failed
                .insert("F_MULTI".into());
            assert!(pdf_inline_thumb_failed("F_MULTI", cx));

            clear_pdf_cache(window, cx);
            assert!(!pdf_inline_thumb_failed("F_MULTI", cx));
            assert!(
                cx.default_global::<PdfRenderCache>()
                    .thumb_waiters
                    .is_empty(),
                "clear_pdf_cache must clear thumb_waiters"
            );
        });
    }

    #[gpui::test]
    fn evict_pdf_image_drops_with_none_window_and_closed_originating_window(
        cx: &mut gpui::TestAppContext,
    ) {
        let win1 = cx.add_window(|_, _| gpui::Empty);
        let win2 = cx.add_window(|_, _| gpui::Empty);
        let win1_handle: AnyWindowHandle = win1.into();
        let _win2_handle: AnyWindowHandle = win2.into();

        // 1. Evicting via `store_cached_pdf_page(..., window: None, cx)` drops displaced textures
        //    across all open windows instead of skipping eviction when `window` is `None`.
        let oldest_weak = cx.update(|cx| {
            let oldest = dummy_render_image(4, 4);
            let oldest_weak = Arc::downgrade(&oldest);
            store_cached_pdf_page(
                "F_NONE_0".into(),
                0,
                1000,
                1000,
                1,
                CachedPdfPage::new(oldest, 1000, 1000),
                None,
                cx,
            );
            for i in 1..=MAX_CACHED_PDF_PAGES {
                store_cached_pdf_page(
                    format!("F_NONE_{i}"),
                    0,
                    1000,
                    1000,
                    1,
                    CachedPdfPage::new(dummy_render_image(4, 4), 1000, 1000),
                    None,
                    cx,
                );
            }
            assert!(
                cached_pdf_page("F_NONE_0", 0, 1000, 1000, cx).is_none(),
                "oldest entry must be evicted from LRU"
            );
            oldest_weak
        });
        assert!(
            oldest_weak.upgrade().is_none(),
            "displaced PDF texture must be dropped even when window is None"
        );

        // 2. When the originating window has already closed, `evict_pdf_pages_for_window` falls
        //    back to `evict_pdf_image(..., None, cx)` and still releases the evicted textures.
        let closed_weak = cx.update(|cx| {
            let _ = win1_handle.update(cx, |_, window, _| window.remove_window());
            let img = dummy_render_image(4, 4);
            let weak = Arc::downgrade(&img);
            evict_pdf_pages_for_window(vec![CachedPdfPage::new(img, 100, 100)], win1_handle, cx);
            weak
        });
        assert!(
            closed_weak.upgrade().is_none(),
            "closed originating window fallback must still drop evicted PDF textures"
        );
    }
}
