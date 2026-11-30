//! Scrollable multi-page PDF display inside the viewer: the document is parsed once via `hayro`
//! to learn every page's exact dimensions, then visible pages (plus immediate neighbors) and left
//! minimap thumbnails are lazily rasterized on background threads into GPUI `RenderImage` textures
//! backed by the media cache's bounded LRU.

use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;

use gpui_kit::gpui::{Context, ScrollHandle, Window, point, px};

use super::playback::{PdfPlayback, Playback};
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
            let layout = pdf_page_layout(&pb.page_dims, stage_w, stage_h, zoom);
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
            let Some(fetcher) = crate::media::active_fetcher(cx) else {
                self.playback = Some(Playback::Pdf(Box::new(PdfPlayback {
                    loading_doc: false,
                    doc: None,
                    page_dims: Vec::new(),
                    page_index: 0,
                    page_count: cached_count,
                    pages: HashMap::new(),
                    thumbs: HashMap::new(),
                    rendering: HashSet::new(),
                    rendering_thumbs: HashSet::new(),
                    error: Some("PDF preview requires a signed-in workspace.".to_owned()),
                    scroll: ScrollHandle::new(),
                    minimap_scroll: ScrollHandle::new(),
                    last_synced_minimap_page: None,
                    _doc_task: None,
                    render_tasks: HashMap::new(),
                    thumb_tasks: HashMap::new(),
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
            page_index: 0,
            page_count: cached_count,
            pages: HashMap::new(),
            thumbs: HashMap::new(),
            rendering: HashSet::new(),
            rendering_thumbs: HashSet::new(),
            error: None,
            scroll: ScrollHandle::new(),
            minimap_scroll: ScrollHandle::new(),
            last_synced_minimap_page: None,
            _doc_task: Some(doc_task),
            render_tasks: HashMap::new(),
            thumb_tasks: HashMap::new(),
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

        let (doc, page_count, prefetch_range, minimap_range) = {
            let Some(Playback::Pdf(pb)) = self.playback.as_mut() else {
                return;
            };
            let Some(doc) = pb.doc.clone() else {
                return;
            };
            if pb.page_dims.is_empty() {
                return;
            }
            let layout = pdf_page_layout(&pb.page_dims, stage_w, stage_h, zoom);
            let scroll_top = (-f32::from(pb.scroll.offset().y)).max(0.0);
            let Some((active, range)) = visible_pdf_pages(&layout, scroll_top, stage_h) else {
                return;
            };
            if pb.scroll.bounds().size.height > px(0.) {
                pb.page_index = active;
            }

            // Sync the left minimap rail scroll whenever the active page changes.
            let minimap_range = if has_minimap {
                let minimap_items = pdf_minimap_layout(&pb.page_dims);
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

            let keep_start = range.start().saturating_sub(PDF_PIN_RADIUS);
            let keep_end = range.end().saturating_add(PDF_PIN_RADIUS);
            pb.pages.retain(|&ix, _| {
                let ix = ix as usize;
                ix >= keep_start && ix <= keep_end
            });
            let total = pb.page_count.unwrap_or(pb.page_dims.len() as u32);
            (doc, total, range, minimap_range)
        };

        // 1. Ensure visible main-stage pages are cached or rendering at the active zoom tier.
        let mut to_spawn: Vec<u32> = Vec::new();
        for ix_usize in prefetch_range {
            let page_ix = ix_usize as u32;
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
                if let Some(Playback::Pdf(pb)) = self.playback.as_mut() {
                    pb.pages.insert(page_ix, (tier_w, cached.image));
                }
                continue;
            }
            let in_flight = self
                .pdf_playback()
                .is_some_and(|pb| pb.rendering.contains(&(page_ix, tier_w)));
            if !in_flight {
                to_spawn.push(page_ix);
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
                        pb.rendering.remove(&(page_ix, tier_w));
                        pb.render_tasks.remove(&page_ix);
                        if let Ok(rendered) = res {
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
                            pb.pages.insert(page_ix, (tier_w, rendered.image));
                        }
                    }
                    cx.notify();
                });
            });
            if let Some(Playback::Pdf(pb)) = self.playback.as_mut() {
                pb.rendering.insert((page_ix, tier_w));
                pb.render_tasks.insert(page_ix, task);
            }
        }

        // 2. Lazily rasterize compact thumbnails for pages visible in the left minimap rail.
        if let Some(thumb_range) = minimap_range {
            let mut thumbs_to_spawn: Vec<u32> = Vec::new();
            for ix_usize in thumb_range {
                let page_ix = ix_usize as u32;
                let have_or_inflight = self.pdf_playback().is_some_and(|pb| {
                    pb.thumbs.contains_key(&page_ix) || pb.rendering_thumbs.contains(&page_ix)
                });
                if !have_or_inflight {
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
                    let _ = weak.update_in(cx, |viewer, _, cx| {
                        if viewer.media_gen != generation {
                            return;
                        }
                        if let Some(Playback::Pdf(pb)) = viewer.playback.as_mut() {
                            pb.rendering_thumbs.remove(&page_ix);
                            pb.thumb_tasks.remove(&page_ix);
                            if let Ok(rendered) = res {
                                pb.thumbs.insert(page_ix, rendered.image);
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
