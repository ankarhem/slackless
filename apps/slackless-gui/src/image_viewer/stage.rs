//! The stage between the arrows: the shown item's rendition - a still image at the zoom, the
//! video surface under the overlay its player's state calls for, or the rendered PDF page at the
//! zoom under its rendering or error overlay.

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{Icon, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, Bounds, Context, CursorStyle, FontWeight, ImageSource, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, ObjectFit, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, Window, canvas, div, fill, img,
    point, px, relative, size, white,
};

use crate::theme::{self, ViewerChrome};

use super::item::poster_source_if_present;
use super::pdf::{
    PDF_MINIMAP_GAP, PDF_MINIMAP_ITEM_PAD_Y, PDF_MINIMAP_LABEL_H, PDF_MINIMAP_PAD_Y,
    PDF_MINIMAP_WIDTH, PDF_PAGE_GAP, PDF_STAGE_PAD_Y, pdf_stage_viewport,
};
use super::playback::Playback;
use super::video::VideoState;
use super::{ImageViewer, ViewerMedia, ZOOM_STEPS};

impl ImageViewer {
    /// The shown item's rendition, by media kind; a still image scales to the zoom, a video
    /// renders its player surface, and a PDF renders a Slack-style scrollable multi-page stack.
    pub(super) fn render_stage(
        &mut self,
        chrome: ViewerChrome,
        video: &VideoState,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zoom = ZOOM_STEPS[self.zoom_ix];
        match &self.current().media {
            ViewerMedia::Image => self.image_stage(zoom, cx),
            ViewerMedia::Video(_) => self.video_stage(chrome, video, cx),
            ViewerMedia::Pdf(_) => self.pdf_stage(chrome, zoom, window, cx),
        }
    }

    /// A still image scaled to the zoom; when zoomed past `1.0x`, left-button drag pans within
    /// clamped overflow bounds.
    fn image_stage(&self, zoom: f32, cx: &mut Context<Self>) -> AnyElement {
        let current = self.current();
        let source = current.source.clone();
        let download = current.download.clone();
        let name = current.name.clone();
        let zoomed = zoom > 1.0;
        let panning = self.is_panning_image();
        let pan = self.pan;
        div()
            .id("viewer-image-stage")
            .flex_none()
            .w(relative(zoom))
            .h(relative(zoom))
            .when(zoomed, |el| el.relative().left(pan.x).top(pan.y))
            .when(zoomed && !panning, |el| el.cursor_grab())
            .when(zoomed && panning, |el| el.cursor_grabbing())
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|viewer, event: &MouseDownEvent, _, cx| {
                    if ZOOM_STEPS[viewer.zoom_ix] > 1.0 {
                        cx.stop_propagation();
                        viewer.begin_image_pan(event.position, cx);
                    }
                }),
            )
            .child(
                crate::media::Picture::new(source.clone())
                    .image_cache(self.image_cache.clone())
                    .fit(ObjectFit::Contain)
                    .radius(px(8.)),
            )
            .context_menu(move |menu, _, _| {
                crate::media::image_context_menu(
                    menu,
                    source.clone(),
                    download.clone(),
                    None,
                    name.clone(),
                )
            })
            .into_any_element()
    }

    /// The video surface (its poster until the first frame) under the overlay the player's state
    /// calls for - loading, the error, or a play button while paused or ended; a click toggles
    /// play.
    fn video_stage(
        &self,
        chrome: ViewerChrome,
        video: &VideoState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let poster = poster_source_if_present(&self.current().source);
        let fg = theme::media_overlay_foreground();
        let overlay = if video.loading {
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .px_3()
                            .py_1p5()
                            .rounded_full()
                            .bg(theme::media_overlay_scrim_strong())
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child("Loading video\u{2026}"),
                    ),
            )
        } else if let Some(err) = video.error.clone() {
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(theme::media_overlay_scrim_strong())
                            .border_1()
                            .border_color(chrome.border)
                            .text_xs()
                            .text_color(fg)
                            .child(err),
                    ),
            )
        } else if !video.playing || video.ended {
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(56.))
                            .rounded_full()
                            .bg(theme::media_overlay_scrim())
                            .border_1()
                            .border_color(theme::media_overlay_border())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Play).size(px(26.)).text_color(fg)),
                    ),
            )
        } else {
            None
        };
        let stage_surface = if video.surface.is_some() {
            crate::media::render_video_surface(video.surface.clone(), None, px(8.))
        } else {
            let image_cache = self.image_cache.clone();
            div()
                .relative()
                .size_full()
                .rounded(px(8.))
                .overflow_hidden()
                .bg(theme::media_backdrop_bg())
                .when_some(poster, move |el, poster| {
                    el.child(
                        crate::media::Picture::new(poster)
                            .image_cache(image_cache)
                            .fit(ObjectFit::Contain)
                            .radius(px(8.)),
                    )
                })
                .into_any_element()
        };
        div()
            .id("viewer-video-stage")
            .relative()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_click(cx.listener(|viewer, _, window, cx| {
                viewer.toggle_video_play(window, cx);
            }))
            .child(stage_surface)
            .children(overlay)
            .into_any_element()
    }

    /// Slack-style scrollable multi-page PDF document stage: separate white page sheets stacked
    /// vertically with dark gaps, lazily rasterized via `hayro` with selectable text overlays.
    fn pdf_stage(
        &mut self,
        chrome: ViewerChrome,
        zoom: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fg = theme::media_overlay_foreground();
        let image_cache = self.image_cache.clone();
        let poster = poster_source_if_present(&self.current().source);
        let (loading_doc, page_dims, error) = match self.pdf_playback() {
            Some(pb) => (pb.loading_doc, pb.page_dims.clone(), pb.error.clone()),
            None => return div().id("viewer-pdf-stage").size_full().into_any_element(),
        };

        if let Some(err) = error {
            return div()
                .id("viewer-pdf-stage")
                .relative()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .when_some(poster, |el, src| {
                    el.child(
                        crate::media::Picture::new(src)
                            .image_cache(image_cache.clone())
                            .fit(ObjectFit::Contain)
                            .radius(px(6.)),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .bg(theme::media_overlay_scrim_strong())
                                .border_1()
                                .border_color(chrome.border)
                                .text_xs()
                                .text_color(fg)
                                .child(err),
                        ),
                )
                .into_any_element();
        }

        if loading_doc || page_dims.is_empty() {
            return div()
                .id("viewer-pdf-stage")
                .relative()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .when_some(poster, |el, src| {
                    el.child(
                        crate::media::Picture::new(src)
                            .image_cache(image_cache.clone())
                            .fit(ObjectFit::Contain)
                            .radius(px(6.)),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .px_3()
                                .py_1p5()
                                .rounded_full()
                                .bg(theme::media_overlay_scrim_strong())
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .child("Loading PDF\u{2026}"),
                        ),
                )
                .into_any_element();
        }

        let (stage_w, stage_h) =
            pdf_stage_viewport(window, self.images.len() > 1, self.pdf_minimap_visible());
        let layout = match self.playback.as_mut() {
            Some(Playback::Pdf(pb)) => pb.page_layout(stage_w, stage_h, zoom),
            _ => return div().id("viewer-pdf-stage").size_full().into_any_element(),
        };
        let page_count = layout.len();

        let mut bounds_cells = Vec::with_capacity(page_count);
        for ix in 0..page_count {
            bounds_cells.push(self.pdf_page_bounds_cell(ix as u32));
        }

        let Some(pb) = self.pdf_playback() else {
            return div().id("viewer-pdf-stage").size_full().into_any_element();
        };
        let scroll = pb.scroll.clone();
        let selection = pb.selection;
        let selected_text_for_menu = self.selected_pdf_text();
        let highlight_color = chrome.accent.opacity(0.32);

        let mut column = v_flex()
            .min_w_full()
            .items_center()
            .py(px(PDF_STAGE_PAD_Y))
            .px(px(16.))
            .gap(px(PDF_PAGE_GAP));

        for (ix, rect) in layout.iter().copied().enumerate() {
            let page_ix = ix as u32;
            let rendered = pb.pages.get(&page_ix).map(|(_, tex)| tex.clone());
            let is_rendering = pb.is_rendering_page(page_ix);
            let page_text = pb.page_texts.get(&page_ix).cloned();
            let has_text = page_text.as_ref().is_some_and(|t| !t.chars.is_empty());
            let bounds_cell = bounds_cells[ix].clone();
            let page_poster = if ix == 0 && rendered.is_none() {
                poster.clone()
            } else {
                None
            };

            let highlight_rects: Vec<(f32, f32, f32, f32)> = match (&page_text, selection) {
                (Some(pt), Some(sel)) => sel
                    .page_range(page_ix, pt.chars.len())
                    .map(|(lo, hi)| pt.selection_rects(lo, hi))
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            let pt_dims = page_text
                .as_ref()
                .map(|t| (t.page_width, t.page_height))
                .unwrap_or_else(|| page_dims[ix]);

            let text_overlay = div()
                .id(SharedString::from(format!("viewer-pdf-text-{ix}")))
                .absolute()
                .inset_0()
                .when(has_text, |el| el.cursor(CursorStyle::IBeam))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |viewer, event: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        viewer.pdf_mouse_down(
                            page_ix,
                            event.position,
                            event.click_count,
                            event.modifiers.shift,
                            cx,
                        );
                    }),
                )
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, _| {
                            if let Some(cell) = &bounds_cell {
                                cell.set(bounds);
                            }
                            if highlight_rects.is_empty() || pt_dims.0 <= 0.0 || pt_dims.1 <= 0.0 {
                                return;
                            }
                            let sx = f32::from(bounds.size.width) / pt_dims.0;
                            let sy = f32::from(bounds.size.height) / pt_dims.1;
                            for &(x0, y0, x1, y1) in &highlight_rects {
                                let q = Bounds::new(
                                    point(
                                        bounds.origin.x + px(x0 * sx),
                                        bounds.origin.y + px(y0 * sy),
                                    ),
                                    size(
                                        px(((x1 - x0) * sx).max(2.0)),
                                        px(((y1 - y0) * sy).max(2.0)),
                                    ),
                                );
                                window.paint_quad(fill(q, highlight_color));
                            }
                        },
                    )
                    .size_full(),
                );
            let text_overlay = match selected_text_for_menu.clone() {
                Some(copy_text) => text_overlay
                    .context_menu(move |menu, _, _| {
                        let text = copy_text.clone();
                        menu.item(
                            gpui_kit::component::menu::PopupMenuItem::new("Copy").on_click(
                                move |_, _, cx| {
                                    cx.write_to_clipboard(
                                        gpui_kit::gpui::ClipboardItem::new_string(text.clone()),
                                    );
                                },
                            ),
                        )
                    })
                    .into_any_element(),
                None => text_overlay.into_any_element(),
            };

            let sheet = div()
                .id(SharedString::from(format!("viewer-pdf-page-{ix}")))
                .flex_none()
                .relative()
                .w(px(rect.w))
                .h(px(rect.h))
                .rounded(px(6.))
                .bg(white())
                .border_1()
                .border_color(chrome.border)
                .shadow_lg()
                .overflow_hidden()
                .map(|card| {
                    if let Some(tex) = rendered {
                        card.child(
                            img(ImageSource::Render(tex))
                                .size_full()
                                .object_fit(ObjectFit::Fill)
                                .rounded(px(5.)),
                        )
                    } else if let Some(src) = page_poster {
                        card.child(
                            crate::media::Picture::new(src)
                                .image_cache(image_cache.clone())
                                .fit(ObjectFit::Contain)
                                .radius(px(5.)),
                        )
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .px_3()
                                        .py_1p5()
                                        .rounded_full()
                                        .bg(theme::media_overlay_scrim_strong())
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(fg)
                                        .child("Rendering PDF\u{2026}"),
                                ),
                        )
                    } else {
                        let label = if is_rendering {
                            format!("Rendering page {}\u{2026}", ix + 1)
                        } else if page_count > 1 {
                            format!("Page {} of {page_count}", ix + 1)
                        } else {
                            "Rendering PDF\u{2026}".to_owned()
                        };
                        card.flex().items_center().justify_center().child(
                            div()
                                .px_3()
                                .py_1p5()
                                .rounded_full()
                                .bg(theme::media_overlay_scrim())
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .child(label),
                        )
                    }
                })
                .child(text_overlay);
            column = column.child(sheet);
        }

        div()
            .id("viewer-pdf-stage")
            .size_full()
            .overflow_scroll()
            .track_scroll(&scroll)
            .child(column)
            .into_any_element()
    }

    /// Left-side PDF page minimap / thumbnail rail: scrolls automatically to keep the active
    /// page highlighted and centered as the main document scrolls, and jumps to any page on click.
    pub(super) fn render_pdf_minimap(
        &mut self,
        chrome: ViewerChrome,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.pdf_minimap_visible() {
            return None;
        }
        let items = match self.playback.as_mut() {
            Some(Playback::Pdf(pb)) => pb.minimap_layout(),
            _ => return None,
        };
        let pb = self.pdf_playback()?;
        let active_page = pb.page_index;

        let mut list = v_flex()
            .w_full()
            .items_center()
            .py(px(PDF_MINIMAP_PAD_Y))
            .px(px(10.))
            .gap(px(PDF_MINIMAP_GAP));

        for (ix, item) in items.iter().copied().enumerate() {
            let page_ix = ix as u32;
            let is_active = page_ix == active_page;
            let thumb_tex = pb
                .thumbs
                .get(&page_ix)
                .cloned()
                .or_else(|| pb.pages.get(&page_ix).map(|(_, tex)| tex.clone()));

            let sheet = div()
                .flex_none()
                .w(px(item.thumb_w))
                .h(px(item.thumb_h))
                .rounded(px(4.))
                .bg(white())
                .when(is_active, |el| el.border_2().border_color(chrome.accent))
                .when(!is_active, |el| el.border_1().border_color(chrome.border))
                .shadow_sm()
                .overflow_hidden()
                .when_some(thumb_tex, |el, tex| {
                    el.child(
                        img(ImageSource::Render(tex))
                            .size_full()
                            .object_fit(ObjectFit::Fill)
                            .rounded(px(2.)),
                    )
                });

            let row = v_flex()
                .id(SharedString::from(format!("viewer-pdf-minimap-{ix}")))
                .flex_none()
                .w_full()
                .items_center()
                .py(px(PDF_MINIMAP_ITEM_PAD_Y))
                .px(px(6.))
                .gap(px(4.))
                .rounded_lg()
                .cursor_pointer()
                .when(is_active, |el| el.bg(chrome.accent_bg))
                .when(!is_active, |el| {
                    el.hover(move |h| h.bg(chrome.button_hover))
                })
                .child(sheet)
                .child(
                    div()
                        .h(px(PDF_MINIMAP_LABEL_H))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .font_weight(if is_active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if is_active {
                            chrome.text
                        } else {
                            chrome.text_muted
                        })
                        .child(format!("{}", ix + 1)),
                )
                .on_click(cx.listener(move |viewer, _, window, cx| {
                    viewer.jump_to_pdf_page(page_ix, window, cx);
                }));

            list = list.child(row);
        }

        Some(
            div()
                .id("viewer-pdf-minimap")
                .flex_none()
                .w(px(PDF_MINIMAP_WIDTH))
                .h_full()
                .ml(px(12.))
                .rounded_lg()
                .bg(chrome.glass)
                .border_1()
                .border_color(chrome.border)
                .overflow_y_scroll()
                .track_scroll(&pb.minimap_scroll)
                .child(list)
                .into_any_element(),
        )
    }
}
