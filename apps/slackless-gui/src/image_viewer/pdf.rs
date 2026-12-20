//! Scrollable multi-page PDF display inside the viewer: the document is parsed once via `hayro`
//! to learn every page's exact dimensions, then visible pages (plus immediate neighbors) and left
//! minimap thumbnails are lazily rasterized on background threads into GPUI `RenderImage` textures
//! backed by the media cache's bounded LRU.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::gpui::{
    Bounds, ClipboardItem, Context, Pixels, Point, RenderImage, ScrollHandle, Window, point, px,
};

use super::playback::{PdfPlayback, PdfTextPos, PdfTextSelection, Playback};
use super::{ARROW_GUTTER, ImageViewer, ViewerMedia, ZOOM_STEPS};

/// Vertical dark gap between separate PDF page sheets (matches official Slack's document viewer).
pub(super) const PDF_PAGE_GAP: f32 = 20.0;
/// Top and bottom breathing room inside the scrollable PDF document stage.
pub(super) const PDF_STAGE_PAD_Y: f32 = 16.0;
/// Maximum logical width of a single PDF page card at 100% (`1.0x`) fit zoom.
pub(super) const PDF_BASE_MAX_W: f32 = 820.0;

/// Width of the left page-thumbnail minimap rail.
pub(super) const PDF_MINIMAP_WIDTH: f32 = 148.0;
/// Maximum logical dimensions of one thumbnail page sheet in the minimap rail.
const PDF_MINIMAP_THUMB_MAX_W: f32 = 104.0;
const PDF_MINIMAP_THUMB_MAX_H: f32 = 136.0;
/// Vertical padding, label row height, and inter-item spacing inside the minimap rail.
pub(super) const PDF_MINIMAP_PAD_Y: f32 = 12.0;
pub(super) const PDF_MINIMAP_ITEM_PAD_Y: f32 = 6.0;
pub(super) const PDF_MINIMAP_LABEL_H: f32 = 18.0;
pub(super) const PDF_MINIMAP_GAP: f32 = 8.0;
/// Compact 2x Retina pixel box for minimap page thumbnails (~240 KiB each).
const PDF_MINIMAP_RENDER_W: u32 = 220;
const PDF_MINIMAP_RENDER_H: u32 = 280;
/// Number of extra minimap thumbnails to prefetch above and below the visible minimap band.
const PDF_MINIMAP_PREFETCH_PAD: usize = 4;

/// Default full-resolution render tier dimensions at 100% Retina fit (exported for tests).
#[cfg(test)]
pub(super) const VIEWER_PDF_MAX_W: u32 = 1800;
#[cfg(test)]
pub(super) const VIEWER_PDF_MAX_H: u32 = 2400;
/// Keep full-resolution textures pinned within this many pages of the visible viewport.
const PDF_PIN_RADIUS: usize = 6;
/// Keep minimap thumbnail textures pinned within this many pages of the visible minimap band.
const PDF_MINIMAP_PIN_RADIUS: usize = 16;
/// Keep extracted page text and bounds cached within this many pages of the visible document band.
const PDF_TEXT_PIN_RADIUS: usize = 12;

/// One page sheet's laid-out rectangle inside the scrollable PDF stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PdfPageRect {
    pub(super) y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

/// One thumbnail entry's laid-out geometry inside the left PDF minimap rail.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PdfMinimapItem {
    pub(super) y: f32,
    pub(super) total_h: f32,
    pub(super) thumb_w: f32,
    pub(super) thumb_h: f32,
}

/// Available logical `(width, height)` of the viewer's stage between header, footer, arrows, and
/// optional left minimap rail.
pub(super) fn pdf_stage_viewport(window: &Window, multiple: bool, has_minimap: bool) -> (f32, f32) {
    let vp = window.viewport_size();
    let gutter = if multiple { ARROW_GUTTER * 2.0 } else { 48.0 };
    let minimap = if has_minimap { PDF_MINIMAP_WIDTH } else { 0.0 };
    let stage_w = (f32::from(vp.width) - gutter - minimap - 32.0).max(320.0);
    // Reserve ~132px for header + footer + vertical padding.
    let stage_h = (f32::from(vp.height) - 132.0).max(260.0);
    (stage_w, stage_h)
}

/// Logical display `(width, height)` for one PDF page of `(pt_w, pt_h)` points inside a stage of
/// `(stage_w, stage_h)` at `zoom`.
pub(super) fn pdf_page_card_size(
    pt_w: f32,
    pt_h: f32,
    stage_w: f32,
    stage_h: f32,
    zoom: f32,
) -> (f32, f32) {
    let pt_w = if pt_w.is_finite() && pt_w > 0.0 {
        pt_w
    } else {
        612.0
    };
    let pt_h = if pt_h.is_finite() && pt_h > 0.0 {
        pt_h
    } else {
        792.0
    };
    let fit_w = stage_w.clamp(240.0, PDF_BASE_MAX_W);
    let fit_h = (stage_h - PDF_STAGE_PAD_Y * 2.0).max(240.0);
    let base_scale = (fit_w / pt_w).min(fit_h / pt_h);
    let scale = if base_scale.is_finite() && base_scale > 0.0 {
        base_scale * zoom.max(0.1)
    } else {
        zoom.max(0.1)
    };
    (
        (pt_w * scale).round().max(48.0),
        (pt_h * scale).round().max(48.0),
    )
}

/// Discrete `(max_w, max_h)` rasterization tier for the active zoom and display DPI so scrolling
/// stays cache-friendly while zooming in automatically renders crisper textures.
pub(super) fn pdf_render_tier(zoom: f32, scale_factor: f32) -> (u32, u32) {
    let effective = zoom * scale_factor.clamp(1.0, 3.0);
    if effective <= 1.2 {
        (1200, 1600)
    } else if effective <= 2.4 {
        (1800, 2400)
    } else {
        (2800, 3600)
    }
}

/// Compute vertical positions and display sizes of all pages in the scrollable document column.
pub(super) fn pdf_page_layout(
    page_dims: &[(f32, f32)],
    stage_w: f32,
    stage_h: f32,
    zoom: f32,
) -> Vec<PdfPageRect> {
    let mut y = PDF_STAGE_PAD_Y;
    let mut out = Vec::with_capacity(page_dims.len());
    for &(pt_w, pt_h) in page_dims {
        let (w, h) = pdf_page_card_size(pt_w, pt_h, stage_w, stage_h, zoom);
        out.push(PdfPageRect { y, w, h });
        y += h + PDF_PAGE_GAP;
    }
    out
}

/// Fit one page's aspect ratio inside the minimap thumbnail box.
pub(super) fn pdf_minimap_thumb_size(pt_w: f32, pt_h: f32) -> (f32, f32) {
    let pt_w = if pt_w.is_finite() && pt_w > 0.0 {
        pt_w
    } else {
        612.0
    };
    let pt_h = if pt_h.is_finite() && pt_h > 0.0 {
        pt_h
    } else {
        792.0
    };
    let scale = (PDF_MINIMAP_THUMB_MAX_W / pt_w).min(PDF_MINIMAP_THUMB_MAX_H / pt_h);
    (
        (pt_w * scale).round().max(32.0),
        (pt_h * scale).round().max(32.0),
    )
}

/// Compute vertical positions and thumbnail sizes of every page in the left minimap rail.
pub(super) fn pdf_minimap_layout(page_dims: &[(f32, f32)]) -> Vec<PdfMinimapItem> {
    let mut y = PDF_MINIMAP_PAD_Y;
    let mut out = Vec::with_capacity(page_dims.len());
    for &(pt_w, pt_h) in page_dims {
        let (thumb_w, thumb_h) = pdf_minimap_thumb_size(pt_w, pt_h);
        // Card vertical padding (top+bottom) + thumbnail + gap(4) + page number label row.
        let total_h = PDF_MINIMAP_ITEM_PAD_Y * 2.0 + thumb_h + 4.0 + PDF_MINIMAP_LABEL_H;
        out.push(PdfMinimapItem {
            y,
            total_h,
            thumb_w,
            thumb_h,
        });
        y += total_h + PDF_MINIMAP_GAP;
    }
    out
}

/// Compute the minimap scroll offset needed to keep `active_page` comfortably centered/visible in
/// the minimap viewport when the main document scrolls to a new page. Returns `None` if already
/// well within the visible band.
pub(super) fn minimap_scroll_target_for_page(
    items: &[PdfMinimapItem],
    active_page: usize,
    current_scroll_top: f32,
    view_h: f32,
) -> Option<f32> {
    let item = items.get(active_page)?;
    let view_h = view_h.max(1.0);
    let last = items.last()?;
    let content_h = last.y + last.total_h + PDF_MINIMAP_PAD_Y;
    let max_scroll = (content_h - view_h).max(0.0);
    if max_scroll <= 0.0 {
        return None;
    }

    let current = current_scroll_top.clamp(0.0, max_scroll);
    let item_top = item.y;
    let item_bottom = item.y + item.total_h;
    // Keep a small margin so the active thumbnail never hugs the clip edge.
    let margin = (view_h * 0.15).min(48.0);
    if item_top >= current + margin && item_bottom <= current + view_h - margin {
        return None;
    }

    // Center the active thumbnail in the minimap viewport, clamped to valid scroll bounds.
    let centered = (item_top + item.total_h * 0.5 - view_h * 0.5).clamp(0.0, max_scroll);
    if (centered - current).abs() < 1.0 {
        None
    } else {
        Some(centered)
    }
}

/// Determine the inclusive range of minimap page thumbnails visible in `[scroll_top, scroll_top +
/// view_h]` plus prefetch neighbors.
pub(super) fn visible_minimap_pages(
    items: &[PdfMinimapItem],
    scroll_top: f32,
    view_h: f32,
) -> Option<RangeInclusive<usize>> {
    if items.is_empty() {
        return None;
    }
    let scroll_top = scroll_top.max(0.0);
    let view_bottom = scroll_top + view_h.max(1.0);
    let mut first: Option<usize> = None;
    let mut last: usize = 0;
    for (ix, item) in items.iter().enumerate() {
        if item.y + item.total_h >= scroll_top && item.y <= view_bottom {
            if first.is_none() {
                first = Some(ix);
            }
            last = ix;
        }
    }
    let (first, last) = match first {
        Some(f) => (f, last),
        None => (
            0,
            items.len().saturating_sub(1).min(PDF_MINIMAP_PREFETCH_PAD),
        ),
    };
    let start = first.saturating_sub(PDF_MINIMAP_PREFETCH_PAD);
    let end = (last + PDF_MINIMAP_PREFETCH_PAD).min(items.len().saturating_sub(1));
    Some(start..=end)
}

/// Determine the currently active page index (largest overlap with the viewport) and the inclusive
/// page range to render/prefetch (`visible +/- 1` neighbor).
pub(super) fn visible_pdf_pages(
    layout: &[PdfPageRect],
    scroll_top: f32,
    view_h: f32,
) -> Option<(u32, RangeInclusive<usize>)> {
    if layout.is_empty() {
        return None;
    }
    let scroll_top = scroll_top.max(0.0);
    let view_bottom = scroll_top + view_h.max(1.0);
    let mut first_vis: Option<usize> = None;
    let mut last_vis: usize = 0;
    let mut best_ix: usize = 0;
    let mut best_overlap: f32 = -1.0;

    for (ix, rect) in layout.iter().enumerate() {
        let top = rect.y;
        let bottom = rect.y + rect.h;
        let overlap = bottom.min(view_bottom) - top.max(scroll_top);
        if overlap > 0.0 {
            if first_vis.is_none() {
                first_vis = Some(ix);
            }
            last_vis = ix;
            if overlap > best_overlap {
                best_overlap = overlap;
                best_ix = ix;
            }
        }
    }

    let (active, first, last) = if let Some(first) = first_vis {
        (best_ix, first, last_vis)
    } else {
        let center = scroll_top + view_h * 0.5;
        let closest = layout
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let da = ((a.y + a.h * 0.5) - center).abs();
                let db = ((b.y + b.h * 0.5) - center).abs();
                da.total_cmp(&db)
            })
            .map_or(0, |(ix, _)| ix);
        (closest, closest, closest)
    };

    let prefetch_start = first.saturating_sub(1);
    let prefetch_end = (last + 1).min(layout.len().saturating_sub(1));
    Some((active as u32, prefetch_start..=prefetch_end))
}

impl ImageViewer {
    /// Whether the left PDF minimap rail should currently be displayed.
    pub(super) fn pdf_minimap_visible(&self) -> bool {
        self.is_pdf()
            && self.show_pdf_minimap
            && self
                .pdf_playback()
                .is_some_and(|pb| !pb.loading_doc && !pb.page_dims.is_empty() && pb.error.is_none())
    }

    /// Current zero-based page index in view when viewing a PDF document.
    pub fn pdf_page(&self) -> u32 {
        self.pdf_playback().map_or(0, |p| p.page_index)
    }

    /// Known total page count for the currently shown PDF document.
    pub fn pdf_page_count(&self) -> Option<u32> {
        self.pdf_playback().and_then(|p| p.page_count)
    }

    /// Step previous (`-1`) or next (`+1`) page inside the currently displayed PDF document,
    /// scrolling directly to the target page sheet. Returns `true` if the page changed.
    pub fn step_pdf_page(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_pdf() {
            return false;
        }
        let Some(total) = self.pdf_page_count() else {
            return false;
        };
        if total <= 1 {
            return false;
        }
        let cur = self.pdf_page() as isize;
        let next = (cur + delta).clamp(0, total.saturating_sub(1) as isize) as u32;
        if next == self.pdf_page() {
            return false;
        }
        self.jump_to_pdf_page(next, window, cx);
        true
    }

    /// Scroll the multi-page PDF stage directly to zero-based `page_index`, sync the left minimap
    /// highlight/scroll, and prioritize rasterizing the target page and its neighbors.
    pub fn jump_to_pdf_page(
        &mut self,
        page_index: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let zoom = ZOOM_STEPS[self.zoom_ix];
        let (stage_w, stage_h) =
            pdf_stage_viewport(window, self.images.len() > 1, self.pdf_minimap_visible());
        {
            let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
                return;
            };
            if pb.page_dims.is_empty() {
                return;
            }
            let clamped = page_index.min(pb.page_dims.len().saturating_sub(1) as u32);
            let layout = pb.page_layout(stage_w, stage_h, zoom);
            let y = layout
                .get(clamped as usize)
                .map_or(0.0, |rect| (rect.y - PDF_STAGE_PAD_Y).max(0.0));
            pb.page_index = clamped;
            pb.scroll.set_offset(point(pb.scroll.offset().x, px(-y)));
            // Force minimap to re-center on the newly jumped page on the next sync pass.
            pb.last_synced_minimap_page = None;
        }
        self.ensure_visible_pdf_pages(window, cx);
        cx.notify();
    }

    /// Fetch/parse the current PDF document once in the background, then lazily rasterize visible
    /// pages and minimap thumbnails as the user scrolls or zooms.
    pub(super) fn open_pdf_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ViewerMedia::Pdf(pdf) = self.current().media.clone() else {
            return;
        };
        self.media_gen = self.media_gen.wrapping_add(1);
        let generation = self.media_gen;
        let cached_count = crate::media::cached_pdf_page_count(&pdf.file_id, cx);

        let fetcher = if pdf.local_path.is_some() {
            None
        } else {
            let Some(fetcher) = crate::media::fetcher_for_url(&pdf.url, cx) else {
                self.playback = Some(Playback::Pdf(Box::new(PdfPlayback {
                    loading_doc: false,
                    doc: None,
                    page_dims: Vec::new(),
                    cached_page_layout: None,
                    cached_minimap_layout: None,
                    page_index: 0,
                    page_count: cached_count,
                    pages: HashMap::new(),
                    thumbs: HashMap::new(),
                    page_texts: HashMap::new(),
                    page_bounds: HashMap::new(),
                    selection: None,
                    #[cfg(test)]
                    rendering: HashSet::new(),
                    rendering_thumbs: HashSet::new(),
                    extracting_text: HashSet::new(),
                    failed_pages: HashSet::new(),
                    failed_thumbs: HashSet::new(),
                    failed_texts: HashSet::new(),
                    error: Some("PDF preview requires a signed-in workspace.".to_owned()),
                    scroll: ScrollHandle::new(),
                    minimap_scroll: ScrollHandle::new(),
                    last_synced_minimap_page: None,
                    _doc_task: None,
                    render_tasks: HashMap::new(),
                    thumb_tasks: HashMap::new(),
                    text_tasks: HashMap::new(),
                })));
                cx.notify();
                return;
            };
            Some(fetcher)
        };

        let file_id = pdf.file_id;
        let url = pdf.url;
        let local_path = pdf.local_path;
        let doc_task = cx.spawn_in(window, async move |weak, cx| {
            let bg = cx.background_executor().clone();
            let res =
                crate::media::fetch_open_pdf_doc(fetcher, file_id.clone(), url, local_path, bg)
                    .await;
            let _ = weak.update_in(cx, |viewer, window, cx| {
                if viewer.media_gen != generation {
                    return;
                }
                match res {
                    Ok(doc) => {
                        let page_count = doc.page_count();
                        let page_dims = doc.page_dimensions();
                        crate::media::store_pdf_page_count(file_id, page_count, cx);
                        if let Some(Playback::Pdf(pb)) = viewer.playback.as_mut() {
                            pb.loading_doc = false;
                            pb.doc = Some(doc);
                            pb.page_dims = page_dims;
                            pb.cached_page_layout = None;
                            pb.cached_minimap_layout = None;
                            pb.page_count = Some(page_count);
                            pb.error = None;
                        }
                        viewer.ensure_visible_pdf_pages(window, cx);
                    }
                    Err(err) => {
                        if let Some(Playback::Pdf(pb)) = viewer.playback.as_mut() {
                            pb.loading_doc = false;
                            pb.error = Some(err);
                        }
                    }
                }
                cx.notify();
            });
        });

        self.playback = Some(Playback::Pdf(Box::new(PdfPlayback {
            loading_doc: true,
            doc: None,
            page_dims: Vec::new(),
            cached_page_layout: None,
            cached_minimap_layout: None,
            page_index: 0,
            page_count: cached_count,
            pages: HashMap::new(),
            thumbs: HashMap::new(),
            page_texts: HashMap::new(),
            page_bounds: HashMap::new(),
            selection: None,
            #[cfg(test)]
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
            _doc_task: Some(doc_task),
            render_tasks: HashMap::new(),
            thumb_tasks: HashMap::new(),
            text_tasks: HashMap::new(),
        })));
        cx.notify();
    }

    /// Sync the active page index from the main document scroll offset, auto-scroll the left
    /// minimap rail to follow active-page changes, lazily rasterize visible main pages & minimap
    /// thumbnails, and unpin far-away full-res pages to keep GPU memory bounded.
    pub(super) fn ensure_visible_pdf_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ViewerMedia::Pdf(pdf) = self.current().media.clone() else {
            return;
        };
        let zoom = ZOOM_STEPS[self.zoom_ix];
        let has_minimap = self.pdf_minimap_visible();
        let (stage_w, stage_h) = pdf_stage_viewport(window, self.images.len() > 1, has_minimap);
        let (tier_w, tier_h) = pdf_render_tier(zoom, window.scale_factor());
        let generation = self.media_gen;

        let (doc, page_count, prefetch_range, minimap_range, images_to_evict) = {
            let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
                return;
            };
            let Some(doc) = pb.doc.clone() else {
                return;
            };
            if pb.page_dims.is_empty() {
                return;
            }
            let layout = pb.page_layout(stage_w, stage_h, zoom);
            let scroll_top = (-f32::from(pb.scroll.offset().y)).max(0.0);
            let Some((active, range)) = visible_pdf_pages(&layout, scroll_top, stage_h) else {
                return;
            };
            if pb.scroll.bounds().size.height > px(0.) {
                pb.page_index = active;
            }

            // Sync the left minimap rail scroll whenever the active page changes.
            let minimap_range = if has_minimap {
                let minimap_items = pb.minimap_layout();
                let minimap_view_h = {
                    let h = f32::from(pb.minimap_scroll.bounds().size.height);
                    if h > 1.0 { h } else { stage_h }
                };
                let mut minimap_scroll_top = (-f32::from(pb.minimap_scroll.offset().y)).max(0.0);
                if pb.last_synced_minimap_page != Some(pb.page_index) {
                    if let Some(target_y) = minimap_scroll_target_for_page(
                        &minimap_items,
                        pb.page_index as usize,
                        minimap_scroll_top,
                        minimap_view_h,
                    ) {
                        pb.minimap_scroll.set_offset(point(px(0.), px(-target_y)));
                        minimap_scroll_top = target_y;
                    }
                    pb.last_synced_minimap_page = Some(pb.page_index);
                }
                visible_minimap_pages(&minimap_items, minimap_scroll_top, minimap_view_h)
            } else {
                None
            };

            let mut images_to_evict: Vec<Arc<RenderImage>> = Vec::new();
            let keep_start = range.start().saturating_sub(PDF_PIN_RADIUS);
            let keep_end = range.end().saturating_add(PDF_PIN_RADIUS);
            pb.pages.retain(|&ix, (_, img)| {
                let ix = ix as usize;
                let keep = ix >= keep_start && ix <= keep_end;
                if !keep {
                    images_to_evict.push(img.clone());
                }
                keep
            });
            pb.render_tasks.retain(|&page_ix, _| {
                let ix = page_ix as usize;
                ix >= keep_start && ix <= keep_end
            });

            // Prune far-away minimap thumbnails around the visible minimap band (or main document
            // band when the minimap rail is hidden) so long PDFs never leak thumbnail GPU textures.
            let thumb_anchor = minimap_range.as_ref().unwrap_or(&range);
            let thumb_keep_start = thumb_anchor.start().saturating_sub(PDF_MINIMAP_PIN_RADIUS);
            let thumb_keep_end = thumb_anchor.end().saturating_add(PDF_MINIMAP_PIN_RADIUS);
            pb.thumbs.retain(|&ix, img| {
                let ix = ix as usize;
                let keep = ix >= thumb_keep_start && ix <= thumb_keep_end;
                if !keep {
                    images_to_evict.push(img.clone());
                }
                keep
            });
            pb.thumb_tasks.retain(|&page_ix, _| {
                let ix = page_ix as usize;
                let keep = ix >= thumb_keep_start && ix <= thumb_keep_end;
                if !keep {
                    pb.rendering_thumbs.remove(&page_ix);
                }
                keep
            });

            // Prune far-away extracted text and page bounds while preserving any pages covered by
            // an active or in-progress text selection.
            let text_keep_start = range.start().saturating_sub(PDF_TEXT_PIN_RADIUS);
            let text_keep_end = range.end().saturating_add(PDF_TEXT_PIN_RADIUS);
            let sel_range = pb
                .selection
                .filter(|sel| sel.active || sel.dragging)
                .map(|sel| {
                    let (start, end) = sel.ordered();
                    (start.page as usize, end.page as usize)
                });
            let keep_text_page = |ix: usize| {
                let in_window = ix >= text_keep_start && ix <= text_keep_end;
                let in_selection = sel_range.is_some_and(|(lo, hi)| ix >= lo && ix <= hi);
                in_window || in_selection
            };
            pb.page_texts.retain(|&ix, _| keep_text_page(ix as usize));
            pb.page_bounds.retain(|&ix, _| keep_text_page(ix as usize));
            pb.text_tasks.retain(|&page_ix, _| {
                let keep = keep_text_page(page_ix as usize);
                if !keep {
                    pb.extracting_text.remove(&page_ix);
                }
                keep
            });
            pb.extracting_text
                .retain(|&page_ix| keep_text_page(page_ix as usize));

            let total = pb.page_count.unwrap_or(pb.page_dims.len() as u32);
            (doc, total, range, minimap_range, images_to_evict)
        };
        for img in images_to_evict {
            // Only drop the Metal texture when nothing else (such as `PdfRenderCache`) holds it.
            if Arc::strong_count(&img) == 1 {
                crate::media::evict_pdf_image(img, Some(window), cx);
            }
        }

        // 1. Ensure visible main-stage pages are cached or rendering at the active zoom tier,
        //    and lazily extract selectable text for each visible/neighbor page.
        let mut to_spawn: Vec<u32> = Vec::new();
        let mut text_to_spawn: Vec<u32> = Vec::new();
        for ix_usize in prefetch_range {
            let page_ix = ix_usize as u32;
            let need_text = self.pdf_playback().is_some_and(|pb| {
                !pb.page_texts.contains_key(&page_ix)
                    && !pb.extracting_text.contains(&page_ix)
                    && !pb.failed_texts.contains(&page_ix)
            });
            if need_text {
                text_to_spawn.push(page_ix);
            }
            let already_sharp = self
                .pdf_playback()
                .and_then(|pb| pb.pages.get(&page_ix))
                .is_some_and(|&(cached_tier, _)| cached_tier >= tier_w);
            if already_sharp {
                continue;
            }
            if let Some(cached) =
                crate::media::cached_pdf_page(&pdf.file_id, page_ix, tier_w, tier_h, cx)
            {
                let displaced = self.playback.as_mut().and_then(|pb| match pb {
                    Playback::Pdf(pb) => pb.pages.insert(page_ix, (tier_w, cached.image)),
                    Playback::Video(_) => None,
                });
                if let Some((_, old_img)) = displaced
                    && Arc::strong_count(&old_img) == 1
                {
                    crate::media::evict_pdf_image(old_img, Some(window), cx);
                }
                continue;
            }
            let in_flight_or_failed = self.pdf_playback().is_some_and(|pb| {
                pb.is_rendering_page_at_tier(page_ix, tier_w)
                    || pb.failed_pages.contains(&(page_ix, tier_w))
            });
            if !in_flight_or_failed {
                to_spawn.push(page_ix);
            }
        }

        for page_ix in text_to_spawn {
            let doc_bg = doc.clone();
            let task = cx.spawn_in(window, async move |weak, cx| {
                let bg = cx.background_executor().clone();
                let res = crate::media::extract_pdf_doc_page_text(doc_bg, page_ix, bg).await;
                let _ = weak.update_in(cx, |viewer, _, cx| {
                    if viewer.media_gen != generation {
                        return;
                    }
                    if let Some(Playback::Pdf(pb)) = viewer.playback.as_mut() {
                        pb.extracting_text.remove(&page_ix);
                        pb.text_tasks.remove(&page_ix);
                        match res {
                            Ok(page_text) => {
                                pb.page_texts.insert(page_ix, page_text);
                            }
                            Err(_) => {
                                pb.failed_texts.insert(page_ix);
                            }
                        }
                    }
                    cx.notify();
                });
            });
            if let Some(Playback::Pdf(pb)) = self.playback.as_mut() {
                pb.extracting_text.insert(page_ix);
                pb.text_tasks.insert(page_ix, task);
            }
        }

        for page_ix in to_spawn {
            let doc_bg = doc.clone();
            let fid = pdf.file_id.clone();
            let task = cx.spawn_in(window, async move |weak, cx| {
                let bg = cx.background_executor().clone();
                let res =
                    crate::media::render_pdf_doc_page(doc_bg, page_ix, (tier_w, tier_h), bg).await;
                let _ = weak.update_in(cx, |viewer, window, cx| {
                    if viewer.media_gen != generation {
                        return;
                    }
                    if let Some(Playback::Pdf(pb)) = viewer.playback.as_mut() {
                        if pb.is_rendering_page_at_tier(page_ix, tier_w) {
                            pb.render_tasks.remove(&page_ix);
                        }
                        match res {
                            Ok(rendered) => {
                                crate::media::store_cached_pdf_page(
                                    fid,
                                    page_ix,
                                    tier_w,
                                    tier_h,
                                    page_count,
                                    rendered.clone(),
                                    Some(window),
                                    cx,
                                );
                                let keep_existing = pb
                                    .pages
                                    .get(&page_ix)
                                    .is_some_and(|&(existing_tier, _)| existing_tier > tier_w);
                                if !keep_existing
                                    && let Some((_, old_img)) =
                                        pb.pages.insert(page_ix, (tier_w, rendered.image))
                                    && Arc::strong_count(&old_img) == 1
                                {
                                    crate::media::evict_pdf_image(old_img, Some(window), cx);
                                }
                            }
                            Err(_) => {
                                pb.failed_pages.insert((page_ix, tier_w));
                            }
                        }
                    }
                    cx.notify();
                });
            });
            if let Some(Playback::Pdf(pb)) = self.playback.as_mut() {
                pb.render_tasks.insert(page_ix, (tier_w, task));
            }
        }

        // 2. Lazily rasterize compact thumbnails for pages visible in the left minimap rail.
        if let Some(thumb_range) = minimap_range {
            let mut thumbs_to_spawn: Vec<u32> = Vec::new();
            for ix_usize in thumb_range {
                let page_ix = ix_usize as u32;
                let have_or_inflight_or_failed = self.pdf_playback().is_some_and(|pb| {
                    pb.thumbs.contains_key(&page_ix)
                        || pb.rendering_thumbs.contains(&page_ix)
                        || pb.failed_thumbs.contains(&page_ix)
                });
                if !have_or_inflight_or_failed {
                    thumbs_to_spawn.push(page_ix);
                }
            }
            for page_ix in thumbs_to_spawn {
                let doc_bg = doc.clone();
                let task = cx.spawn_in(window, async move |weak, cx| {
                    let bg = cx.background_executor().clone();
                    let res = crate::media::render_pdf_doc_page(
                        doc_bg,
                        page_ix,
                        (PDF_MINIMAP_RENDER_W, PDF_MINIMAP_RENDER_H),
                        bg,
                    )
                    .await;
                    let _ = weak.update_in(cx, |viewer, window, cx| {
                        if viewer.media_gen != generation {
                            return;
                        }
                        if let Some(Playback::Pdf(pb)) = viewer.playback.as_mut() {
                            pb.rendering_thumbs.remove(&page_ix);
                            pb.thumb_tasks.remove(&page_ix);
                            match res {
                                Ok(rendered) => {
                                    if let Some(old_thumb) =
                                        pb.thumbs.insert(page_ix, rendered.image)
                                        && Arc::strong_count(&old_thumb) == 1
                                    {
                                        crate::media::evict_pdf_image(old_thumb, Some(window), cx);
                                    }
                                }
                                Err(_) => {
                                    pb.failed_thumbs.insert(page_ix);
                                }
                            }
                        }
                        cx.notify();
                    });
                });
                if let Some(Playback::Pdf(pb)) = self.playback.as_mut() {
                    pb.rendering_thumbs.insert(page_ix);
                    pb.thumb_tasks.insert(page_ix, task);
                }
            }
        }
    }
}

/// Convert a window-space pointer position into PDF page-point coordinates for `bounds`.
fn window_pos_to_pdf_points(
    pos: Point<Pixels>,
    bounds: Bounds<Pixels>,
    page_w: f32,
    page_h: f32,
) -> Option<(f32, f32)> {
    let bw = f32::from(bounds.size.width);
    let bh = f32::from(bounds.size.height);
    if bw <= 1.0 || bh <= 1.0 || page_w <= 0.0 || page_h <= 0.0 {
        return None;
    }
    let lx = f32::from(pos.x - bounds.origin.x);
    let ly = f32::from(pos.y - bounds.origin.y);
    Some((
        (lx / bw).clamp(0.0, 1.0) * page_w,
        (ly / bh).clamp(0.0, 1.0) * page_h,
    ))
}

impl ImageViewer {
    /// Get or create the painted-bounds cell for `page_ix` (reused across frames).
    pub(super) fn pdf_page_bounds_cell(
        &mut self,
        page_ix: u32,
    ) -> Option<Rc<Cell<Bounds<Pixels>>>> {
        let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
            return None;
        };
        Some(
            pb.page_bounds
                .entry(page_ix)
                .or_insert_with(|| Rc::new(Cell::new(Bounds::default())))
                .clone(),
        )
    }

    /// Whether there is an active non-empty text selection in the shown PDF.
    pub fn has_pdf_selection(&self) -> bool {
        self.pdf_playback()
            .and_then(|pb| pb.selection)
            .is_some_and(|sel| sel.active)
    }

    /// Whether the user is currently drag-selecting PDF text.
    pub(super) fn is_dragging_pdf_selection(&self) -> bool {
        self.pdf_playback()
            .and_then(|pb| pb.selection)
            .is_some_and(|sel| sel.dragging)
    }

    /// Selected UTF-8 text across one or more pages of the shown PDF, if any.
    pub fn selected_pdf_text(&self) -> Option<String> {
        let pb = self.pdf_playback()?;
        let sel = pb.selection?;
        if !sel.active {
            return None;
        }
        let (start, end) = sel.ordered();
        let mut parts = Vec::new();
        for page_ix in start.page..=end.page {
            let Some(page_text) = pb.page_texts.get(&page_ix) else {
                continue;
            };
            if let Some((lo, hi)) = sel.page_range(page_ix, page_text.chars.len()) {
                let slice = page_text.extract_range(lo, hi);
                if !slice.is_empty() {
                    parts.push(slice);
                }
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    /// Copy the active PDF text selection to the OS clipboard. Returns `true` if text was copied.
    pub fn copy_pdf_selection(&self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selected_pdf_text() else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    /// Select all extracted text on the currently active PDF page (`Cmd+A`).
    pub fn select_all_pdf_page(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
            return false;
        };
        let page = pb.page_index;
        let Some(page_text) = pb.page_texts.get(&page) else {
            return false;
        };
        if page_text.chars.is_empty() {
            return false;
        }
        pb.selection = Some(PdfTextSelection {
            anchor: PdfTextPos { page, char_ix: 0 },
            focus: PdfTextPos {
                page,
                char_ix: page_text.chars.len() - 1,
            },
            dragging: false,
            active: true,
        });
        cx.notify();
        true
    }

    /// Start or extend a PDF text selection on mouse-down inside `page_ix`.
    pub(super) fn pdf_mouse_down(
        &mut self,
        page_ix: u32,
        pos: Point<Pixels>,
        click_count: usize,
        shift: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
            return;
        };
        let Some(page_text) = pb.page_texts.get(&page_ix) else {
            if pb.selection.take().is_some() {
                cx.notify();
            }
            return;
        };
        let Some(bounds) = pb.page_bounds.get(&page_ix).map(|cell| cell.get()) else {
            return;
        };
        let Some((pt_x, pt_y)) =
            window_pos_to_pdf_points(pos, bounds, page_text.page_width, page_text.page_height)
        else {
            return;
        };
        let Some(char_ix) = page_text.hit_test(pt_x, pt_y) else {
            if pb.selection.take().is_some() {
                cx.notify();
            }
            return;
        };

        if click_count >= 3 {
            if let Some((lo, hi)) = page_text.line_range_at(char_ix) {
                pb.selection = Some(PdfTextSelection {
                    anchor: PdfTextPos {
                        page: page_ix,
                        char_ix: lo,
                    },
                    focus: PdfTextPos {
                        page: page_ix,
                        char_ix: hi,
                    },
                    dragging: false,
                    active: true,
                });
                cx.notify();
            }
            return;
        }
        if click_count == 2 {
            if let Some((lo, hi)) = page_text.word_range_at(char_ix) {
                pb.selection = Some(PdfTextSelection {
                    anchor: PdfTextPos {
                        page: page_ix,
                        char_ix: lo,
                    },
                    focus: PdfTextPos {
                        page: page_ix,
                        char_ix: hi,
                    },
                    dragging: false,
                    active: true,
                });
                cx.notify();
            }
            return;
        }

        let target = PdfTextPos {
            page: page_ix,
            char_ix,
        };
        if shift && let Some(existing) = pb.selection {
            pb.selection = Some(PdfTextSelection {
                anchor: existing.anchor,
                focus: target,
                dragging: true,
                active: true,
            });
        } else {
            pb.selection = Some(PdfTextSelection {
                anchor: target,
                focus: target,
                dragging: true,
                active: false,
            });
        }
        cx.notify();
    }

    /// Extend an active PDF text drag selection to the page & character under `pos`.
    pub(super) fn pdf_mouse_move(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
            return;
        };
        let Some(mut sel) = pb.selection.filter(|s| s.dragging) else {
            return;
        };

        // Pick the page sheet whose vertical bounds contain `pos.y`, falling back to the nearest
        // painted page so dragging smoothly across page gaps works without jitter.
        let mut target_page: Option<(u32, Bounds<Pixels>)> = None;
        let mut best_dist = f32::INFINITY;
        for (&page_ix, cell) in &pb.page_bounds {
            let bounds = cell.get();
            if f32::from(bounds.size.width) <= 1.0 || f32::from(bounds.size.height) <= 1.0 {
                continue;
            }
            if !pb.page_texts.contains_key(&page_ix) {
                continue;
            }
            let top = f32::from(bounds.origin.y);
            let bottom = top + f32::from(bounds.size.height);
            let py = f32::from(pos.y);
            let dist = if py < top {
                top - py
            } else if py > bottom {
                py - bottom
            } else {
                0.0
            };
            if dist < best_dist {
                best_dist = dist;
                target_page = Some((page_ix, bounds));
            }
        }

        let Some((page_ix, bounds)) = target_page else {
            return;
        };
        let Some(page_text) = pb.page_texts.get(&page_ix) else {
            return;
        };
        let Some((pt_x, pt_y)) =
            window_pos_to_pdf_points(pos, bounds, page_text.page_width, page_text.page_height)
        else {
            return;
        };
        let Some(char_ix) = page_text.hit_test(pt_x, pt_y) else {
            return;
        };
        let next = PdfTextPos {
            page: page_ix,
            char_ix,
        };
        if sel.focus != next || !sel.active {
            sel.focus = next;
            sel.active = true;
            pb.selection = Some(sel);
            cx.notify();
        }
    }

    /// Finish an active PDF text drag selection on mouse-up.
    pub(super) fn pdf_mouse_up(&mut self, cx: &mut Context<Self>) {
        let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
            return;
        };
        let Some(mut sel) = pb.selection else {
            return;
        };
        if !sel.dragging {
            return;
        }
        sel.dragging = false;
        if !sel.active {
            pb.selection = None;
        } else {
            pb.selection = Some(sel);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gpui::{Entity, IntoElement, Render};
    use slackless_core::huddle::PdfPageText;

    use super::*;
    use crate::image_viewer::item::{ViewerPdf, empty_placeholder_source};
    use crate::image_viewer::{ViewerImage, ViewerMedia};

    fn write_synthetic_pdf(tag: &str, pages: u32) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "slackless-pdf-reg-{tag}-{}.pdf",
            std::process::id()
        ));
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offs = Vec::new();
        offs.push(out.len());
        out.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        offs.push(out.len());
        let kids: String = (0..pages)
            .map(|i| format!("{} 0 R", i + 3))
            .collect::<Vec<_>>()
            .join(" ");
        out.extend_from_slice(
            format!("2 0 obj\n<< /Type /Pages /Kids [{kids}] /Count {pages} >>\nendobj\n")
                .as_bytes(),
        );
        for i in 0..pages {
            offs.push(out.len());
            out.extend_from_slice(
                format!(
                    "{} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
                    i + 3
                )
                .as_bytes(),
            );
        }
        let xref = out.len();
        let total_objs = pages + 3;
        out.extend_from_slice(format!("xref\n0 {total_objs}\n0000000000 65535 f \n").as_bytes());
        for o in offs {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {total_objs} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );
        std::fs::write(&path, out).expect("write synthetic PDF");
        path
    }

    fn mount_pdf_viewer(
        file_id: &str,
        path: PathBuf,
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<ImageViewer>, gpui::VisualTestContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let items = Rc::new(vec![ViewerImage {
            source: empty_placeholder_source(),
            name: "doc.pdf".into(),
            user: None,
            taken_at: None,
            download: None,
            media: ViewerMedia::Pdf(ViewerPdf {
                file_id: file_id.to_owned(),
                url: String::new(),
                local_path: Some(path),
            }),
        }]);
        let mut slot: Option<Entity<ImageViewer>> = None;
        let win = cx.add_window(|window, cx| {
            let entity = ImageViewer::new(
                Arc::new(crate::fixtures::load()),
                "#eng".into(),
                items,
                0,
                window,
                cx,
            );
            slot = Some(entity.clone());
            struct Host(Entity<ImageViewer>);
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    self.0.clone()
                }
            }
            Host(entity)
        });
        let iv = slot.expect("mounted ImageViewer");
        let vcx = gpui::VisualTestContext::from_window(win.into(), cx);
        (iv, vcx)
    }

    #[gpui::test]
    fn pdf_zoom_mid_render_does_not_wedge_previous_tier(cx: &mut gpui::TestAppContext) {
        let path = write_synthetic_pdf("wedge", 1);
        let (iv, mut vcx) = mount_pdf_viewer("F_PDF_WEDGE", path.clone(), cx);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let sf = window.scale_factor();
            let tier_1800_ix = (0..ZOOM_STEPS.len())
                .find(|&ix| pdf_render_tier(ZOOM_STEPS[ix], sf).0 == 1800)
                .expect("a zoom step maps to tier 1800");
            let tier_2800_ix = (0..ZOOM_STEPS.len())
                .find(|&ix| pdf_render_tier(ZOOM_STEPS[ix], sf).0 == 2800)
                .expect("a zoom step maps to tier 2800");

            // Drop any previously cached page 0 textures so every tier triggers a fresh render.
            crate::media::evict_viewer_pdf_pages(&["F_PDF_WEDGE".to_owned()], window, cx);
            iv.update(cx, |v, _| {
                if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                    pb.pages.clear();
                    pb.render_tasks.clear();
                }
            });

            // 1. Start tier-1800 render (do NOT park yet).
            iv.update(cx, |v, cx| {
                v.zoom_to(tier_1800_ix, window, cx);
                v.ensure_visible_pdf_pages(window, cx);
                let pb = v.pdf_playback().expect("pdf playback");
                assert_eq!(
                    pb.render_tasks.get(&0).map(|(tier, _)| *tier),
                    Some(1800),
                    "tier-1800 render must be in flight"
                );
            });

            // 2. Zoom to tier 2800 mid-render: supersedes and cancels tier-1800 task cleanly.
            iv.update(cx, |v, cx| {
                v.zoom_to(tier_2800_ix, window, cx);
                let pb = v.pdf_playback().expect("pdf playback");
                assert_eq!(
                    pb.render_tasks.get(&0).map(|(tier, _)| *tier),
                    Some(2800),
                    "tier-2800 render must replace tier-1800 task"
                );
            });

            // 3. Zoom back to tier 1800 before tier 2800 completes: a fresh tier-1800 render MUST
            //    spawn instead of wedging on a stale `(0, 1800)` marker.
            iv.update(cx, |v, cx| {
                v.zoom_to(tier_1800_ix, window, cx);
                let pb = v.pdf_playback().expect("pdf playback");
                assert_eq!(
                    pb.render_tasks.get(&0).map(|(tier, _)| *tier),
                    Some(1800),
                    "zooming back to tier 1800 must spawn a fresh tier-1800 render"
                );
            });
        });

        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let pb = iv.read(cx).pdf_playback().expect("pdf playback");
            assert!(
                !pb.is_rendering_page(0),
                "page 0 must finish rendering and clear render_tasks"
            );
            assert_eq!(
                pb.pages.get(&0).map(|(tier, _)| *tier),
                Some(1800),
                "fresh tier-1800 render must complete and populate page 0"
            );
            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn pdf_slider_zoom_preserves_current_page(cx: &mut gpui::TestAppContext) {
        let path = write_synthetic_pdf("slider-zoom", 6);
        let (iv, mut vcx) = mount_pdf_viewer("F_PDF_SLIDER", path.clone(), cx);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            iv.update(cx, |v, cx| v.jump_to_pdf_page(3, window, cx));
            let _ = window.draw(cx);
            assert_eq!(iv.read(cx).pdf_page(), 3);

            // Drag the zoom slider directly to 2.0x (`index 7`) and verify page 3 stays anchored.
            let slider = iv.read(cx).slider.clone();
            slider.update(cx, |s, cx| {
                s.set_value(7.0, window, cx);
                cx.emit(gpui_kit::component::slider::SliderEvent::Change(
                    gpui_kit::component::slider::SliderValue::Single(7.0),
                ));
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(iv.read(cx).zoom_index(), 7);
            assert_eq!(
                iv.read(cx).pdf_page(),
                3,
                "dragging zoom slider up on a multi-page PDF must preserve pdf_page()"
            );

            // Drag the zoom slider down to 0.5x (`index 3`) and verify page 3 stays anchored.
            let slider = iv.read(cx).slider.clone();
            slider.update(cx, |s, cx| {
                s.set_value(3.0, window, cx);
                cx.emit(gpui_kit::component::slider::SliderEvent::Change(
                    gpui_kit::component::slider::SliderValue::Single(3.0),
                ));
            });
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert_eq!(iv.read(cx).zoom_index(), 3);
            assert_eq!(
                iv.read(cx).pdf_page(),
                3,
                "dragging zoom slider down on a multi-page PDF must preserve pdf_page()"
            );

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });
        vcx.run_until_parked();
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn pdf_bounded_caches_prune_far_thumbs_and_texts_and_reuse_cached_layouts(
        cx: &mut gpui::TestAppContext,
    ) {
        let path = write_synthetic_pdf("bounded-40", 40);
        let (iv, mut vcx) = mount_pdf_viewer("F_PDF_BOUNDED", path.clone(), cx);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let dummy_tex = || {
                let buf = image::RgbaImage::new(2, 2);
                Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
                    buf
                )]))
            };

            // Seed thumbnails and extracted text across all 40 pages, plus an active text
            // selection on page 1 so we verify selected pages are protected from pruning.
            iv.update(cx, |v, _| {
                if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                    for p in 0..40u32 {
                        pb.thumbs.insert(p, dummy_tex());
                        pb.page_texts.insert(
                            p,
                            Arc::new(PdfPageText {
                                page_width: 612.0,
                                page_height: 792.0,
                                chars: Vec::new(),
                            }),
                        );
                    }
                    pb.selection = Some(PdfTextSelection {
                        anchor: PdfTextPos {
                            page: 1,
                            char_ix: 0,
                        },
                        focus: PdfTextPos {
                            page: 1,
                            char_ix: 4,
                        },
                        dragging: false,
                        active: true,
                    });
                }
            });

            // Jump to page 35: far-away page 0 thumbs/texts must be pruned while page 1's active
            // selection text is preserved and cached layouts are reused without recomputation.
            iv.update(cx, |v, cx| {
                v.jump_to_pdf_page(35, window, cx);
                let pb = match v.playback.as_mut() {
                    Some(Playback::Pdf(pb)) => pb,
                    _ => panic!("expected Pdf playback"),
                };
                assert!(
                    !pb.thumbs.contains_key(&0),
                    "far-away minimap thumbnail for page 0 must be pruned"
                );
                assert!(
                    pb.thumbs.contains_key(&35),
                    "active minimap thumbnail for page 35 must stay cached"
                );
                assert!(
                    !pb.page_texts.contains_key(&0),
                    "far-away unselected page 0 text must be pruned"
                );
                assert!(
                    pb.page_texts.contains_key(&1),
                    "selected page 1 text must be preserved while selection is active"
                );
                assert!(
                    pb.page_texts.contains_key(&35),
                    "visible page 35 text must stay cached"
                );

                let l1 = pb.page_layout(800.0, 600.0, 1.0);
                let l2 = pb.page_layout(800.0, 600.0, 1.0);
                assert!(
                    Rc::ptr_eq(&l1, &l2),
                    "page_layout must reuse cached Vec for identical (stage_w, stage_h, zoom)"
                );
                let l3 = pb.page_layout(800.0, 600.0, 2.0);
                assert!(
                    !Rc::ptr_eq(&l1, &l3),
                    "changing zoom must invalidate cached page_layout"
                );

                let m1 = pb.minimap_layout();
                let m2 = pb.minimap_layout();
                assert!(
                    Rc::ptr_eq(&m1, &m2),
                    "minimap_layout must reuse cached Vec across scroll ticks"
                );
            });

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });
        vcx.run_until_parked();
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn pdf_failed_page_thumb_and_text_tasks_record_failure_and_never_spin(
        cx: &mut gpui::TestAppContext,
    ) {
        let path = write_synthetic_pdf("fail-no-spin", 1);
        let (iv, mut vcx) = mount_pdf_viewer("F_PDF_FAIL_SPIN", path.clone(), cx);
        vcx.run_until_parked();

        let tier_w = vcx.update(|window, cx| {
            let tier_w = pdf_render_tier(ZOOM_STEPS[iv.read(cx).zoom_ix], window.scale_factor()).0;
            // Append an out-of-range page entry so hayro returns `Err` for page 1's full render,
            // minimap thumbnail, and text extraction.
            iv.update(cx, |v, cx| {
                if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                    pb.page_dims.push((612.0, 792.0));
                    pb.page_count = Some(2);
                    pb.cached_page_layout = None;
                    pb.cached_minimap_layout = None;
                }
                v.jump_to_pdf_page(1, window, cx);
            });
            let _ = window.draw(cx);
            tier_w
        });

        // Must settle cleanly instead of respawning failing tasks in an infinite loop.
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let pb = iv.read(cx).pdf_playback().expect("pdf playback");
            assert!(
                pb.failed_pages.contains(&(1, tier_w)),
                "failed page render must be recorded in failed_pages"
            );
            assert!(
                pb.failed_thumbs.contains(&1),
                "failed minimap thumb must be recorded in failed_thumbs"
            );
            assert!(
                pb.failed_texts.contains(&1),
                "failed page text extraction must be recorded in failed_texts"
            );
            assert!(pb.render_tasks.is_empty());
            assert!(pb.thumb_tasks.is_empty());
            assert!(pb.text_tasks.is_empty());

            // Calling ensure_visible_pdf_pages again must NOT respawn any failed task.
            iv.update(cx, |v, cx| v.ensure_visible_pdf_pages(window, cx));
            let pb = iv.read(cx).pdf_playback().expect("pdf playback");
            assert!(
                !pb.render_tasks.contains_key(&1),
                "failed page must not respawn render_tasks"
            );
            assert!(
                !pb.thumb_tasks.contains_key(&1),
                "failed thumb must not respawn thumb_tasks"
            );
            assert!(
                !pb.text_tasks.contains_key(&1) && !pb.extracting_text.contains(&1),
                "failed text extraction must not respawn text_tasks"
            );

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });
        vcx.run_until_parked();
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn pdf_jumping_far_away_prunes_offscreen_render_and_text_tasks(cx: &mut gpui::TestAppContext) {
        let path = write_synthetic_pdf("prune-tasks-40", 40);
        let (iv, mut vcx) = mount_pdf_viewer("F_PDF_PRUNE_TASKS", path.clone(), cx);
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            // Seed pending tasks for far-away page 0, plus a selected page 1 text task.
            iv.update(cx, |v, cx| {
                let pending_render = cx.spawn(async move |_, _| {
                    std::future::pending::<()>().await;
                });
                let pending_text_0 = cx.spawn(async move |_, _| {
                    std::future::pending::<()>().await;
                });
                let pending_text_1 = cx.spawn(async move |_, _| {
                    std::future::pending::<()>().await;
                });
                if let Some(Playback::Pdf(pb)) = v.playback.as_mut() {
                    pb.render_tasks.insert(0, (1800, pending_render));
                    pb.text_tasks.insert(0, pending_text_0);
                    pb.extracting_text.insert(0);
                    pb.text_tasks.insert(1, pending_text_1);
                    pb.extracting_text.insert(1);
                    pb.selection = Some(PdfTextSelection {
                        anchor: PdfTextPos {
                            page: 1,
                            char_ix: 0,
                        },
                        focus: PdfTextPos {
                            page: 1,
                            char_ix: 3,
                        },
                        dragging: false,
                        active: true,
                    });
                }

                // Jump far away to page 35: page 0's out-of-window render & text tasks must be
                // dropped/cancelled while selected page 1's text task is preserved.
                v.jump_to_pdf_page(35, window, cx);
                let pb = v.pdf_playback().expect("pdf playback");
                assert!(
                    !pb.render_tasks.contains_key(&0),
                    "out-of-window render_tasks entry for page 0 must be pruned"
                );
                assert!(
                    !pb.text_tasks.contains_key(&0),
                    "out-of-window text_tasks entry for page 0 must be pruned"
                );
                assert!(
                    !pb.extracting_text.contains(&0),
                    "out-of-window extracting_text marker for page 0 must be pruned"
                );
                assert!(
                    pb.text_tasks.contains_key(&1) && pb.extracting_text.contains(&1),
                    "active selection page 1 text task must be preserved"
                );
            });
            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });
        vcx.run_until_parked();
        let _ = std::fs::remove_file(&path);
    }

    #[gpui::test]
    fn viewer_pdf_routes_private_url_to_owning_workspace_while_offline(
        cx: &mut gpui::TestAppContext,
    ) {
        let team_a = "T0PDFROUTEA";
        let session = slackless_core::auth::Session {
            team_id: slackless_core::types::TeamId::from(team_a),
            user_id: slackless_core::types::UserId::from("U0PDF"),
            workspace_url: "https://acme.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: "xoxd-pdf-a".into(),
        };
        let store = slackless_core::store::Store::open_in_memory().expect("store");
        let handle = slackless_core::Client::start_with_endpoints(
            session,
            store,
            "http://127.0.0.1:1/api/",
            "ws://127.0.0.1:1/",
        )
        .expect("start core");
        let fetcher_a = handle.fetcher();
        let _ = handle.shutdown();

        let url_a = format!("https://files.slack.com/files-pri/{team_a}-FPDF1/spec.pdf");
        let url_other = "https://files.slack.com/files-pri/T0PDFOTHER-FPDF2/other.pdf".to_owned();
        let tok_a =
            crate::media::CoreHttp::register_workspace_fetcher(team_a.to_owned(), fetcher_a);

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            crate::media::disable_downloads(cx);
        });

        let items = Rc::new(vec![
            ViewerImage {
                source: empty_placeholder_source(),
                name: "spec.pdf".into(),
                user: None,
                taken_at: None,
                download: None,
                media: ViewerMedia::Pdf(ViewerPdf {
                    file_id: "FPDF_ROUTE_A".into(),
                    url: url_a,
                    local_path: None,
                }),
            },
            ViewerImage {
                source: empty_placeholder_source(),
                name: "other.pdf".into(),
                user: None,
                taken_at: None,
                download: None,
                media: ViewerMedia::Pdf(ViewerPdf {
                    file_id: "FPDF_ROUTE_OTHER".into(),
                    url: url_other,
                    local_path: None,
                }),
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
            {
                let pb = iv.read(cx).pdf_playback().expect("pdf playback for team A");
                assert!(
                    pb.loading_doc && pb.error.is_none(),
                    "team A private PDF must route through team A's fetcher even when active workspace is offline"
                );
            }

            // Stepping to the unregistered team's PDF cancels item 0's pending load task and
            // immediately reports offline because no registered workspace owns that URL.
            iv.update(cx, |v, cx| v.step(1, window, cx));
            {
                let pb = iv
                    .read(cx)
                    .pdf_playback()
                    .expect("pdf playback for unregistered team");
                assert!(
                    !pb.loading_doc && pb.error.is_some(),
                    "unregistered team private PDF must not borrow another workspace's fetcher"
                );
            }

            iv.update(cx, |v, cx| v.evict_assets(window, cx));
        });

        crate::media::CoreHttp::unregister_workspace_fetcher(team_a, Some(tok_a));
    }
}
