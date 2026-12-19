//! The composer's frame: the formatting toolbar over the draft over Slack's action row
//! (both in `toolbar.rs`), with the completion menu or the link prompt floating above.

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::{ActiveTheme as _, Icon, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, BorderStyle, Bounds, ContentMask, Context, Corners, Div, Edges, ExternalPaths,
    Focusable as _, FontWeight, HighlightStyle, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, PaintQuad, ParentElement as _, Pixels, Point, Render, Resource, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, StyledImage as _, StyledText, Window,
    canvas, div, point, px, relative, rems,
};

use super::tokens::{self, Palette};
use super::{BAR_TUCK, Composer, Placeholder};

impl Composer {
    /// Inline native clip recording bar shown inside the composer while recording or encoding
    /// an audio/video clip (`F-CORE-127`, `F-CORE-128`, `F-CORE-131`).
    fn clip_recording_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.clip_recorder.is_none() && !self.clip_stopping && self.clip_review.is_none() {
            return None;
        }
        let theme = cx.theme();
        let (danger, fg, muted, border, surface, primary, primary_fg) = (
            theme.danger,
            theme.foreground,
            theme.muted_foreground,
            theme.border,
            theme.secondary.opacity(0.65),
            theme.primary,
            theme.primary_foreground,
        );
        if let Some(review) = &self.clip_review {
            let secs = review.duration_ms / 1000;
            let kb = (review.bytes.len() / 1024).max(1);
            let sel = review.selected_thumb;
            return Some(
                h_flex()
                    .mx_2()
                    .mt_1p5()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(surface)
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(fg)
                                    .child(format!(
                                        "Pick clip thumbnail ({:02}:{:02} · {kb} KB)",
                                        secs / 60,
                                        secs % 60
                                    )),
                            )
                            .child(h_flex().items_center().gap_1p5().children(
                                review.thumbs.iter().enumerate().map(|(ix, frame)| {
                                    let active = ix == sel;
                                    div()
                                        .id(("clip-thumb", ix))
                                        .debug_selector(move || format!("clip-thumb-{ix}"))
                                        .cursor_pointer()
                                        .rounded(px(4.))
                                        .overflow_hidden()
                                        .border_2()
                                        .border_color(if active { primary } else { border })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(rev) = this.clip_review.as_mut() {
                                                rev.selected_thumb = ix;
                                                cx.notify();
                                            }
                                        }))
                                        .child(
                                            gpui_kit::gpui::img(frame.clone())
                                                .w(px(56.))
                                                .h(px(32.))
                                                .object_fit(gpui_kit::gpui::ObjectFit::Cover),
                                        )
                                }),
                            )),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("clip-review-discard")
                                    .debug_selector(|| "clip-review-discard".to_owned())
                                    .px_2()
                                    .py_1()
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(border)
                                    .text_xs()
                                    .text_color(muted)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.discard_clip_review(cx);
                                    }))
                                    .child("Discard"),
                            )
                            .child(
                                div()
                                    .id("clip-review-attach")
                                    .debug_selector(|| "clip-review-attach".to_owned())
                                    .px_2p5()
                                    .py_1()
                                    .rounded(px(5.))
                                    .bg(primary)
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(primary_fg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_clip_review(cx);
                                    }))
                                    .child("Attach clip"),
                            ),
                    ),
            );
        }
        if self.clip_stopping {
            return Some(
                h_flex()
                    .mx_2()
                    .mt_1p5()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(surface)
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::LoaderCircle)
                            .size(px(14.))
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child("Encoding clip\u{2026}"),
                    ),
            );
        }
        let active = self.clip_recorder.as_ref()?;
        let (label, elapsed_ms, bars, preview) = match active {
            super::ActiveClipRecorder::Audio(rec) => (
                "Recording audio clip",
                rec.elapsed_ms(),
                Some(rec.live_bars()),
                None,
            ),
            super::ActiveClipRecorder::Video {
                recorder,
                is_screen,
            } => (
                if *is_screen {
                    "Recording screen clip"
                } else {
                    "Recording video clip"
                },
                recorder.elapsed_ms(),
                None,
                self.clip_preview.clone(),
            ),
        };
        let secs = elapsed_ms / 1000;
        let timer = format!("{:02}:{:02} / 05:00", secs / 60, secs % 60);
        Some(
            h_flex()
                .mx_2()
                .mt_1p5()
                .px_3()
                .py_1p5()
                .rounded_md()
                .border_1()
                .border_color(danger.opacity(0.45))
                .bg(danger.opacity(0.08))
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(div().size(px(8.)).rounded_full().bg(danger).flex_none())
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .child(label),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(danger)
                                .child(timer),
                        )
                        .when_some(bars, |row, bars| {
                            row.child(h_flex().items_center().gap(px(2.)).h(px(20.)).children(
                                bars.into_iter().map(|level| {
                                    let h = (4. + level * 14.).clamp(4., 18.);
                                    div()
                                        .w(px(2.5))
                                        .h(px(h))
                                        .rounded_full()
                                        .bg(danger.opacity(0.75))
                                }),
                            ))
                        })
                        .when_some(preview, |row, img_frame| {
                            row.child(
                                gpui_kit::gpui::img(img_frame)
                                    .w(px(56.))
                                    .h(px(32.))
                                    .rounded(px(4.))
                                    .object_fit(gpui_kit::gpui::ObjectFit::Cover),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1p5()
                        .flex_none()
                        .child(
                            div()
                                .id("clip-discard")
                                .cursor_pointer()
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .text_xs()
                                .text_color(muted)
                                .hover(|el| el.bg(theme.secondary_hover).text_color(fg))
                                .child("Discard")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_clip(cx))),
                        )
                        .child(
                            div()
                                .id("clip-stop-attach")
                                .cursor_pointer()
                                .px_2p5()
                                .py_1()
                                .rounded_sm()
                                .bg(primary)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(primary_fg)
                                .hover(|el| el.bg(theme.primary_hover))
                                .child("Stop & attach")
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.stop_and_attach_clip(cx)),
                                ),
                        ),
                ),
        )
    }

    /// The link prompt floating above the frame: Text and Link fields with Cancel / Save actions.
    fn link_panel(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (fg, muted, primary, primary_fg) = (
            theme.foreground,
            theme.muted_foreground,
            theme.primary,
            theme.primary_foreground,
        );
        let has_url = !self.link_input.read(cx).value().trim().is_empty();
        v_flex()
            .id("composer-link")
            .occlude()
            .absolute()
            .left(px(16.))
            .right(px(16.))
            .bottom(relative(1.))
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_lg()
            .text_sm()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child("Text"),
                    )
                    .child(Input::new(&self.link_text_input)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child("Link"),
                    )
                    .child(Input::new(&self.link_input)),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_0p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("tab to switch \u{b7} enter to save \u{b7} esc to cancel"),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("composer-link-cancel")
                                    .cursor_pointer()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(muted)
                                    .hover(|el| el.bg(theme.secondary_hover).text_color(fg))
                                    .child("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_link(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("composer-link-save")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(has_url, |el| {
                                        el.cursor_pointer()
                                            .bg(primary)
                                            .text_color(primary_fg)
                                            .hover(|el| el.bg(theme.primary_hover))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.apply_link(window, cx);
                                            }))
                                    })
                                    .when(!has_url, |el| el.bg(theme.secondary).text_color(muted))
                                    .child("Save"),
                            ),
                    ),
            )
    }
}

/// Evict a removed or replaced staged GIF preview from both GPUI's global asset map and all
/// live [`crate::media::BoundedImageCache`] instances (including `default_image_cache`) so its
/// multi-frame Metal textures release immediately.
fn evict_staged_gif_asset(url: &str, window: &mut Window, cx: &mut App) {
    crate::emoji::evict_gif_asset(url, window, cx);
    let resource = Resource::Uri(url.to_owned().into());
    crate::media::evict_resource_from_caches(&resource, cx);
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.render_count.set(self.render_count.get() + 1);
        for stale in self.stale_gif_urls.drain(..) {
            evict_staged_gif_asset(&stale, window, cx);
        }
        let had_pending_placeholder = self.pending_placeholder.is_some();
        if let Some(placeholder) = self.pending_placeholder.take() {
            let placeholder = match placeholder {
                Placeholder::Text(text) => {
                    self.private_placeholder = None;
                    text
                }
                Placeholder::Private(name) => {
                    self.private_placeholder = Some(name);
                    SharedString::default()
                }
            };
            let input = self.input.clone();
            window.defer(cx, move |window, cx| {
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx);
                });
            });
        }
        // Both need the window or an update of the textarea, which a render cannot make.
        let editor_focused = self.input.focus_handle(cx).is_focused(window);
        let focused = editor_focused && window.is_window_active();
        let this = cx.entity();
        if self.is_stale {
            self.was_focused = editor_focused;
            window.defer(cx, move |window, cx| {
                this.update(cx, |composer, cx| composer.reset(window, cx));
            });
        } else if editor_focused != self.was_focused
            || self.palette.is_some_and(|drawn| drawn != Palette::of(cx))
        {
            window.defer(cx, move |_, cx| {
                this.update(cx, |composer, cx| composer.sync_focus(editor_focused, cx));
            });
        }

        // Slack's formatting bar across the top of the box: a shaded band on light themes, the
        // box's own raised surface on dark ones.
        let (surface, band) = crate::theme::composer_surfaces(cx);
        // A context bar takes the frame's top edge, and the formatting bar squares off under it.
        let context_bar = self.context_bar.clone().map(|bar| bar(window, cx));
        let has_bar = context_bar.is_some();
        let toolbar = self
            .show_toolbar
            .then(|| self.formatting_toolbar(focused, band, cx));
        let clip_bar = self.clip_recording_bar(cx);
        let attachments = self.attachments_strip(cx);
        let external_file_cue = (!self.attachments.is_empty())
            .then(|| self.external_file_notice.clone())
            .flatten()
            .map(|notice| {
                let theme = cx.theme();
                h_flex()
                    .mx_2()
                    .mb_1()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(crate::theme::connect_bar(cx))
                    .items_center()
                    .gap_1p5()
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(
                        Icon::new(IconName::Building2)
                            .flex_none()
                            .size(px(13.))
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().flex_1().min_w_0().child(notice))
            });
        let upload_warning = self.upload_warning.clone().map(|msg| {
            let danger = cx.theme().danger;
            h_flex()
                .px_3()
                .py_1()
                .items_center()
                .justify_between()
                .gap_2()
                .text_xs()
                .text_color(danger)
                .child(msg)
                .child(
                    div()
                        .id("composer-upload-warn-close")
                        .debug_selector(|| "composer-upload-warn-close".to_owned())
                        .cursor_pointer()
                        .child("\u{2715}")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.upload_warning = None;
                            this.invalidate_layout_measure();
                            cx.notify();
                        })),
                )
        });
        // Render spelling suggestions as a floating popover above the composer so triggering
        // spellcheck never changes the composer's layout height or jumps the transcript above.
        let spell_overlay =
            self.spell_guesses
                .clone()
                .filter(|_| focused)
                .map(|(range, word, guesses)| {
                    let theme = cx.theme();
                    let (muted, border, hover, fg, popover) = (
                        theme.muted_foreground,
                        theme.border,
                        theme.accent,
                        theme.foreground,
                        theme.popover,
                    );
                    h_flex()
                        .id("composer-spell")
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                        .absolute()
                        .left(if self.edit_mode { px(0.) } else { px(16.) })
                        .right(if self.edit_mode { px(0.) } else { px(16.) })
                        .bottom(relative(1.))
                        .mb_1()
                        .px_3()
                        .py_1p5()
                        .items_center()
                        .flex_wrap()
                        .gap_1p5()
                        .rounded_lg()
                        .border_1()
                        .border_color(border)
                        .bg(popover)
                        .shadow_lg()
                        .text_xs()
                        .child(div().text_color(muted).child("Spelling:"))
                        .children(guesses.into_iter().enumerate().map(|(ix, guess)| {
                            let range_c = range.clone();
                            let guess_c = guess.clone();
                            div()
                                .id(("spell-fix", ix))
                                .debug_selector(move || format!("spell-fix-{ix}"))
                                .px_1p5()
                                .py(px(1.))
                                .rounded_sm()
                                .border_1()
                                .border_color(border)
                                .text_color(fg)
                                .cursor_pointer()
                                .hover(|el| el.bg(hover))
                                .child(guess)
                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                    window.prevent_default()
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_spelling_fix(range_c.clone(), &guess_c, window, cx);
                                }))
                        }))
                        .child(
                            div()
                                .id("spell-learn")
                                .debug_selector(|| "spell-learn".to_owned())
                                .px_1p5()
                                .py(px(1.))
                                .rounded_sm()
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(|el| el.bg(hover).text_color(fg))
                                .child(format!("Learn \u{201C}{word}\u{201D}"))
                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                    window.prevent_default()
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.learn_spelling_word(&word, window, cx);
                                })),
                        )
                        .into_any_element()
                });
        let also_send = self.also_send_row(cx);
        let actions = self.action_row(cx);
        let overlay: Option<AnyElement> = if self.link_open {
            Some(self.link_panel(cx).into_any_element())
        } else if let Some(menu) = self.menu.as_ref() {
            Some(self.menu_panel(menu, cx).into_any_element())
        } else {
            spell_overlay
        };

        let fixtures = self.fixtures.clone();
        let weak = cx.entity().downgrade();
        let draft = Textarea::new(&self.input)
            .appearance(false)
            .bordered(false)
            .token(move |context, _, cx| tokens::render(context, &fixtures, cx))
            .on_paste(move |item, window, cx| {
                weak.update(cx, |composer, cx| composer.on_paste(item, window, cx))
                    .unwrap_or(false)
            });
        // Slack's private-channel prompt, "Message 🔒 name", over the empty draft exactly where
        // the textarea's own (plain-text) placeholder would sit: past the frame's padding and
        // the editor's own (the kit's medium input padding), in the editor's text size and
        // line height.
        let muted = cx.theme().muted_foreground;
        let private_prompt = self
            .private_placeholder
            .clone()
            .filter(|_| self.editor.doc().is_empty())
            .map(|name| {
                h_flex()
                    .absolute()
                    .top(px(4.) + Size::Medium.input_py())
                    .left(px(8.) + Size::Medium.input_px())
                    .items_center()
                    .gap_1()
                    .text_sm()
                    .line_height(rems(1.25))
                    .text_color(muted)
                    .child("Message")
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(3.))
                            .child(Icon::new(IconName::Lock).size(px(12.)).text_color(muted))
                            .child(name),
                    )
            });
        let code_backdrop = self.code_block_backdrop(editor_focused, cx);
        let known_width = self.box_width;
        let width_entity = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, _, cx| {
                let laid_out = f32::from(bounds.size.width);
                if laid_out > 0. && known_width.is_none_or(|prev| (prev - laid_out).abs() >= 1.0) {
                    let entity = width_entity.clone();
                    cx.defer(move |cx| {
                        let _ = entity.update(cx, |composer, cx| {
                            composer.box_width = Some(laid_out);
                            composer.invalidate_layout_measure();
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .w_full()
        .h(px(0.));
        let can_cache_this_frame = !self.is_stale
            && !had_pending_placeholder
            && editor_focused == self.was_focused
            && !self.has_dynamic_overlay();
        let height_entity = cx.entity().downgrade();
        let layout_fingerprint = self.layout_fingerprint();
        let height_measure = canvas(
            move |bounds, window, cx| {
                if !can_cache_this_frame {
                    return;
                }
                let height = bounds.size.height;
                if height > px(0.)
                    && let Some(entity) = height_entity.upgrade()
                {
                    let composer = entity.read(cx);
                    composer.cached_measure.set(Some((
                        window.viewport_size().width,
                        window.rem_size(),
                        height,
                    )));
                    composer.cached_fingerprint.set(Some(layout_fingerprint));
                    if let Some(mounted_h) = composer.mounted_cached_height.get()
                        && (mounted_h - height).abs() >= px(0.5)
                    {
                        composer.needs_measure.set(true);
                        let notify_entity = entity.downgrade();
                        cx.defer(move |cx| {
                            let _ = notify_entity.update(cx, |_, cx| cx.notify());
                        });
                    } else {
                        composer.needs_measure.set(false);
                    }
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0();
        let theme = cx.theme();
        div()
            .key_context("Composer")
            .relative()
            .w_full()
            .child(height_measure)
            .when(!self.edit_mode, |el| el.px_4().pt_2())
            .capture_action(cx.listener(Self::on_enter))
            .capture_action(cx.listener(Self::on_up))
            .capture_action(cx.listener(Self::on_down))
            .capture_action(cx.listener(Self::on_tab))
            .capture_action(cx.listener(Self::on_escape))
            .capture_action(cx.listener(Self::on_undo))
            .capture_action(cx.listener(Self::on_redo))
            .capture_action(cx.listener(Self::on_select_all))
            .capture_key_down(cx.listener(Self::on_key))
            .children(overlay)
            // The context bar sits on the box, outside its outline.
            .children(context_bar)
            .child(
                v_flex()
                    .relative()
                    .w_full()
                    .rounded_lg()
                    .child(measure)
                    // Slack's box sits over the context bar's lower edge: the bar runs on
                    // under the box, showing behind its rounded top corners.
                    .when(has_bar, |frame| frame.mt(px(-BAR_TUCK)))
                    .border_1()
                    // Slack's outline: a faint 10% foreground (#eaeaea on white) that darkens
                    // while the box has focus (#afafb0).
                    .border_color(theme.foreground.opacity(if focused { 0.35 } else { 0.1 }))
                    .bg(surface)
                    .when(!self.edit_mode, |frame| {
                        frame
                            .on_drop::<ExternalPaths>(cx.listener(
                                |this, paths: &ExternalPaths, _, cx| {
                                    this.attach_paths(paths.paths().to_vec(), cx);
                                },
                            ))
                            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                                style.border_color(cx.theme().link)
                            })
                    })
                    .children(toolbar)
                    .children(clip_bar)
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .capture_any_mouse_down(cx.listener(Self::on_draft_mouse_down_capture))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::on_draft_mouse_down_bubble),
                            )
                            .children(code_backdrop)
                            .child(draft)
                            .children(private_prompt),
                    )
                    .children(attachments)
                    .children(external_file_cue)
                    .children(upload_warning)
                    .children(also_send)
                    .child(actions),
            )
            .when(!self.edit_mode, |el| el.child(self.notification_bar(cx)))
    }
}

impl Composer {
    /// Capture phase before `Textarea::on_mouse_down`: remember if a triple-click landed
    /// inside an inline-code pill before `Textarea::select_line` replaces the selection with
    /// the whole line.
    fn on_draft_mouse_down_capture(
        &mut self,
        event: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_code_click = None;
        if event.button != MouseButton::Left || event.click_count < 3 {
            return;
        }
        let doc = self.editor.doc();
        let state = self.input.read(cx);
        if *state.text() != doc.text() {
            return;
        }
        let hit = inline_code_inner_at_position(doc, state, event.position).or_else(|| {
            // Fallback when the previous click's word selection already sat inside an inline
            // code span on the clicked visual line.
            let prev = state.selected_range();
            if prev.is_empty() {
                return None;
            }
            tokens::inline_code_constructs(doc)
                .into_iter()
                .find(|(outer, _)| prev.start >= outer.start && prev.end <= outer.end)
                .filter(|(_, inner)| {
                    state.range_to_bounds(inner).is_some_and(|b| {
                        event.position.y >= b.top() - px(2.)
                            && event.position.y <= b.bottom() + px(2.)
                    })
                })
                .map(|(_, inner)| inner)
        });
        self.pending_code_click = hit;
    }

    /// Bubble phase immediately after `Textarea::on_mouse_down`: apply bounded selection for
    /// inline code pills and fenced code blocks (triple-click selects the entire inline code
    /// span or entire fenced code block body; double-click stays clamped inside inline code).
    fn on_draft_mouse_down_bubble(
        &mut self,
        event: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pending = self.pending_code_click.take();
        if event.click_count < 2 {
            return;
        }
        let doc = self.editor.doc();
        let (matches_doc, sel, inline_hit) = {
            let state = self.input.read(cx);
            let matches_doc = *state.text() == doc.text();
            let sel = state.selected_range();
            let inline_hit = if matches_doc && event.click_count == 2 {
                inline_code_inner_at_position(doc, state, event.position)
            } else {
                None
            };
            (matches_doc, sel, inline_hit)
        };
        if !matches_doc {
            return;
        }
        let target = if event.click_count >= 3 {
            pending.or_else(|| tokens::fenced_code_block_body_at(doc, sel.start))
        } else {
            inline_hit.and_then(|inner| tokens::clamp_selection_to_inner(sel, &inner))
        };
        if let Some(range) = target {
            self.input.update(cx, |state, cx| {
                state.set_selected_range(range.clone(), cx);
            });
            self.editor.select(range);
            self.sync_presentation(cx);
            self.changed(cx);
        }
    }

    /// Paint rounded Slack code-block containers and inline-code pills behind the transparent
    /// `Textarea`. Because GPUI runs `prepaint` across the whole tree before any `paint`, the
    /// sibling textarea has already stored this frame's `last_layout`/`last_bounds` by the time
    /// this canvas paints underneath the text, selection, and caret.
    fn code_block_backdrop(&self, editor_focused: bool, cx: &App) -> Option<AnyElement> {
        let doc = self.editor.doc();
        let selection = self.editor.selection();
        let (blocks, inline_spans) =
            tokens::code_backdrop_spans(doc, &selection, editor_focused, self.format_markup);
        if blocks.is_empty() && inline_spans.is_empty() {
            return None;
        }
        let text = doc.text().to_owned();
        let input = self.input.clone();
        let code_bg = crate::theme::code_block_background(cx);
        let code_border = cx.theme().foreground.opacity(0.16);
        Some(
            canvas(
                |_, _, _| {},
                move |canvas_bounds, _, window, cx| {
                    let state = input.read(cx);
                    let Some(text_bounds) = state.text_bounds() else {
                        return;
                    };
                    let input_bounds = state.input_bounds();
                    // Outset 8px into the textarea's 20px side padding so code text sits
                    // cleanly 8px inside the rounded border (matching sent `pre` blocks).
                    let outset_x = px(8.);
                    let box_left =
                        (text_bounds.left() - outset_x).max(canvas_bounds.left() + px(4.));
                    let box_right =
                        (text_bounds.right() + outset_x).min(canvas_bounds.right() - px(4.));
                    if box_right <= box_left {
                        return;
                    }
                    let clip_top = input_bounds.top().max(canvas_bounds.top());
                    let clip_bottom = input_bounds.bottom().min(canvas_bounds.bottom());
                    if clip_bottom <= clip_top {
                        return;
                    }
                    let clip = Bounds::from_corners(
                        point(box_left - px(1.), clip_top),
                        point(box_right + px(1.), clip_bottom),
                    );
                    let pad_y = px(8.);
                    let active_pad_y = px(2.);

                    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                        for block in &blocks {
                            let open_b = state.range_to_bounds(&block.open_line);
                            let close_b = block
                                .close_line
                                .as_ref()
                                .and_then(|r| state.range_to_bounds(r));
                            let first_body_b = block
                                .body_lines
                                .iter()
                                .find_map(|r| state.range_to_bounds(r));
                            let last_body_b = block
                                .body_lines
                                .iter()
                                .rev()
                                .find_map(|r| state.range_to_bounds(r));

                            if open_b.is_none() && close_b.is_none() && first_body_b.is_none() {
                                continue;
                            }

                            let top_y = match open_b {
                                Some(b) if block.open_collapsed_empty => {
                                    (b.bottom() - pad_y).max(b.top())
                                }
                                Some(b) => b.top() - active_pad_y,
                                None => clip.top() - pad_y,
                            };

                            let bottom_y = if block.close_line.is_some() {
                                match close_b {
                                    Some(b) if block.close_collapsed => {
                                        (b.top() + pad_y).min(b.bottom())
                                    }
                                    Some(b) => b.bottom() + active_pad_y,
                                    None => clip.bottom() + pad_y,
                                }
                            } else {
                                match last_body_b.or(open_b) {
                                    Some(b) => b.bottom() + pad_y,
                                    None => clip.bottom() + pad_y,
                                }
                            };

                            let bottom_y = bottom_y.max(top_y + px(16.));
                            window.paint_quad(PaintQuad {
                                bounds: Bounds::from_corners(
                                    point(box_left, top_y),
                                    point(box_right, bottom_y),
                                ),
                                corner_radii: Corners::all(px(4.)),
                                background: code_bg.into(),
                                border_widths: Edges::all(px(1.)),
                                border_color: code_border,
                                border_style: BorderStyle::default(),
                            });
                        }

                        // Inline `` `code` `` pills: rounded 1px bordered boxes matching sent
                        // `.c-mrkdwn__code` spans, split per visual line if a span wraps.
                        for span in &inline_spans {
                            for quad in inline_code_quads(state, &text, span) {
                                let pill = Bounds::from_corners(
                                    point(quad.left() - px(2.), quad.top() + px(1.)),
                                    point(quad.right() + px(2.), quad.bottom() - px(1.)),
                                );
                                window.paint_quad(PaintQuad {
                                    bounds: pill,
                                    corner_radii: Corners::all(px(3.)),
                                    background: code_bg.into(),
                                    border_widths: Edges::all(px(1.)),
                                    border_color: code_border,
                                    border_style: BorderStyle::default(),
                                });
                            }
                        }
                    });
                },
            )
            .absolute()
            .inset_0()
            .into_any_element(),
        )
    }

    /// Slack's notification bar under the box (`.p-notification_bar`): a 24px strip that
    /// says who is typing, in 0.7em muted text with the names in bold.
    fn notification_bar(&self, cx: &App) -> Div {
        let bar = h_flex()
            .h(px(24.))
            .pl(px(12.))
            .pr(px(8.))
            .items_center()
            .overflow_hidden();
        let Some(typing) = &self.typing else {
            return bar;
        };
        let (text, names) = typing.line();
        let bold = HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        };
        bar.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(10.5))
                .line_height(px(16.))
                .text_color(cx.theme().muted_foreground)
                .child(StyledText::new(text).with_highlights(names.into_iter().map(|r| (r, bold)))),
        )
    }
}

/// Visual-line bounding boxes for an inline code range inside `TextareaState`. Fast-paths
/// single-line spans; splits wrapped spans per visual line so pills never stretch backwards.
fn inline_code_quads(
    state: &gpui_kit::component::input::TextareaState,
    text: &str,
    range: &std::ops::Range<usize>,
) -> Vec<Bounds<Pixels>> {
    let Some(start_b) = state.range_to_bounds(&(range.start..range.start)) else {
        return Vec::new();
    };
    let Some(end_b) = state.range_to_bounds(&(range.end..range.end)) else {
        return Vec::new();
    };
    if start_b.top() == end_b.top() {
        if end_b.left() > start_b.left() {
            return vec![Bounds::from_corners(
                start_b.origin,
                point(end_b.left(), start_b.bottom()),
            )];
        }
        return Vec::new();
    }
    let mut quads: Vec<Bounds<Pixels>> = Vec::new();
    let mut current: Option<Bounds<Pixels>> = None;
    let slice = match text.get(range.clone()) {
        Some(s) => s,
        None => return Vec::new(),
    };
    for (rel, ch) in slice.char_indices() {
        let start = range.start + rel;
        let end = start + ch.len_utf8();
        let Some(b) = state.range_to_bounds(&(start..end)) else {
            continue;
        };
        if b.size.width <= px(0.) {
            continue;
        }
        match &mut current {
            Some(acc) if (acc.top() - b.top()).abs() < px(1.) => {
                let left = acc.left().min(b.left());
                let right = acc.right().max(b.right());
                *acc = Bounds::from_corners(point(left, acc.top()), point(right, acc.bottom()));
            }
            _ => {
                if let Some(prev) = current.replace(b) {
                    quads.push(prev);
                }
            }
        }
    }
    if let Some(last) = current {
        quads.push(last);
    }
    quads
}

/// If `pos` falls inside any painted inline-code pill in `state`, return that construct's
/// `inner` byte range (excluding backticks).
fn inline_code_inner_at_position(
    doc: &crate::editor::Doc,
    state: &gpui_kit::component::input::TextareaState,
    pos: Point<Pixels>,
) -> Option<std::ops::Range<usize>> {
    let text = doc.text();
    for (outer, inner) in tokens::inline_code_constructs(doc) {
        let hit_quads = |range: &std::ops::Range<usize>| {
            inline_code_quads(state, text, range).into_iter().any(|q| {
                let pill = Bounds::from_corners(
                    point(q.left() - px(2.), q.top()),
                    point(q.right() + px(2.), q.bottom()),
                );
                pill.contains(&pos)
            })
        };
        if hit_quads(&outer) || hit_quads(&inner) {
            return Some(inner);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::gpui::Entity;
    use slackless_core::api::GifItem;

    use super::*;

    #[gpui_kit::gpui::test]
    fn removing_staged_gif_evicts_resource_from_default_image_cache(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let default_cache = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
            cx.set_http_client(Arc::new(crate::media::OfflineHttp));
            let cache = crate::media::BoundedImageCache::new(
                crate::media::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            crate::media::set_default_image_cache(cache.clone(), cx);
            cache
        });

        let preview_url = "https://media.example.invalid/staged-composer-preview.gif".to_owned();
        let preview_res = Resource::Uri(preview_url.clone().into());
        let gif = GifItem {
            id: "gif-evict-test".into(),
            title: "Party parrot".into(),
            still_url: "https://media.example.invalid/staged-composer-still.gif".into(),
            preview_url: preview_url.clone(),
            url: "https://media.example.invalid/staged-composer-full.gif".into(),
        };

        struct Host(Entity<Composer>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.0.clone())
            }
        }

        let (host, vcx) = cx.add_window_view(|window, cx| {
            let composer = Composer::new(
                "Message #general".into(),
                Arc::new(crate::fixtures::load()),
                window,
                cx,
            );
            Host(composer)
        });

        vcx.update(|window, cx| {
            let composer = host.read(cx).0.clone();
            composer.update(cx, |c, cx| c.stage_gif(gif, window, cx));
            let _ = window.draw(cx);
            assert!(
                default_cache.read(cx).contains(&preview_res),
                "staged GIF preview rendered via Picture must populate default_image_cache"
            );

            composer.update(cx, |c, cx| c.remove_gif(cx));
            let _ = window.draw(cx);
            assert!(
                !default_cache.read(cx).contains(&preview_res),
                "removing staged GIF must evict its Resource::Uri from default_image_cache"
            );
        });
    }
}
