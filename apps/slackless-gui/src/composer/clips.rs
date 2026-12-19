//! Native audio and video clip recording lifecycle inside [`Composer`] (`F-CORE-127`, `128`, `131`, `F-COLLAB-099`).

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::gpui::{Context, Image, ImageFormat, RenderImage};
use image::ImageEncoder as _;
use slackless_core::huddle::{
    AudioClipRecorder, ClipVideoSource, VideoClipRecorder, ensure_microphone_answered,
    ensure_microphone_granted, finish_audio_clip,
};

use super::{ActiveClipRecorder, ClipReview, Composer, PendingAttachment};

/// Encode frame 0 of a GPUI [`RenderImage`] (BGRA8) as PNG bytes for an attachment preview.
fn encode_render_image_png(render: &RenderImage) -> Option<Arc<Image>> {
    let bgra = render.as_bytes(0)?;
    let size = render.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))?;
    if bgra.len() != expected {
        return None;
    }
    let mut rgba = vec![0u8; expected];
    for (src, dst) in bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }
    let mut png = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png);
    encoder
        .write_image(&rgba, width, height, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(Arc::new(Image::from_bytes(ImageFormat::Png, png)))
}

impl Composer {
    fn clear_clip_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.clip_preview.take() {
            cx.drop_image(old, None);
        }
    }

    pub(super) fn clear_clip_review(&mut self, cx: &mut Context<Self>) -> Option<ClipReview> {
        let review = self.clip_review.take()?;
        for thumb in &review.thumbs {
            cx.drop_image(Arc::clone(thumb), None);
        }
        Some(review)
    }

    /// Start recording a native microphone audio clip (`F-CORE-127`, `F-CORE-131`).
    pub fn start_audio_clip(&mut self, cx: &mut Context<Self>) {
        self.start_clip(None, cx);
    }

    /// Start recording a native camera or screen video clip (`F-CORE-128`, `F-CORE-131`).
    pub fn start_video_clip(&mut self, source: ClipVideoSource, cx: &mut Context<Self>) {
        self.start_clip(Some(source), cx);
    }

    /// Start recording a clip: audio alone, or `video` with its audio. Every clip records the
    /// microphone, and opening it while the permission prompt is up blocks until the user
    /// answers, so the prompt is answered off the UI thread first. A start the user moved on
    /// from (another draft, or another clip) is dropped.
    fn start_clip(&mut self, video: Option<ClipVideoSource>, cx: &mut Context<Self>) {
        if self.clip_stopping || self.clip_starting {
            return;
        }
        if self.clip_recorder.is_some() {
            self.stop_and_attach_clip(cx);
            return;
        }
        self.upload_warning = None;
        self.clip_starting = true;
        cx.notify();
        let draft_gen = self.draft_gen;
        // An audio clip is useless silent; a video clip records without sound.
        let audio_only = video.is_none();
        cx.spawn(async move |this, cx| {
            let answered = cx
                .background_executor()
                .spawn(async move {
                    if audio_only {
                        ensure_microphone_granted()
                    } else {
                        ensure_microphone_answered()
                    }
                })
                .await;
            let _ = this.update(cx, |composer, cx| {
                if composer.draft_gen != draft_gen {
                    return;
                }
                composer.clip_starting = false;
                if composer.edit_mode || composer.clip_stopping || composer.clip_recorder.is_some()
                {
                    cx.notify();
                    return;
                }
                let kind = if video.is_some() { "Video" } else { "Audio" };
                let started = answered.and_then(|()| match video {
                    None => AudioClipRecorder::start().map(ActiveClipRecorder::Audio),
                    Some(source) => {
                        let is_screen = matches!(source, ClipVideoSource::Screen(_));
                        VideoClipRecorder::start(source).map(|recorder| ActiveClipRecorder::Video {
                            recorder,
                            is_screen,
                        })
                    }
                });
                match started {
                    Ok(recorder) => {
                        composer.clip_recorder = Some(recorder);
                        composer.clear_clip_preview(cx);
                        composer.spawn_clip_ticker(cx);
                    }
                    Err(err) => {
                        composer.upload_warning = Some(format!("{kind} clip error: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Discard an active clip recording without attaching it.
    pub fn cancel_clip(&mut self, cx: &mut Context<Self>) {
        self.draft_gen = self.draft_gen.wrapping_add(1);
        self.clip_starting = false;
        self.clip_ticker = None;
        self.clear_clip_preview(cx);
        self.clip_stopping = false;
        if let Some(active) = self.clip_recorder.take() {
            // Stopping OS audio/video streams and joining worker threads can block: offload it.
            let _ = std::thread::Builder::new()
                .name("slackless-clip-cancel".to_owned())
                .spawn(move || match active {
                    ActiveClipRecorder::Audio(r) => r.cancel(),
                    ActiveClipRecorder::Video { recorder, .. } => recorder.cancel(),
                });
        }
        cx.notify();
    }

    /// Stop the active clip recorder, encode off the UI thread, and stage as a composer attachment.
    pub fn stop_and_attach_clip(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.clip_recorder.take() else {
            return;
        };
        let draft_gen = self.draft_gen;
        self.clip_ticker = None;
        self.clear_clip_preview(cx);
        self.clip_stopping = true;
        cx.notify();

        match active {
            ActiveClipRecorder::Audio(recorder) => {
                cx.spawn(async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            let (pcm, elapsed_ms) = recorder.stop_to_pcm()?;
                            finish_audio_clip(pcm, elapsed_ms)
                        })
                        .await;
                    let _ = this.update(cx, |composer, cx| {
                        if composer.draft_gen != draft_gen || composer.edit_mode {
                            return;
                        }
                        composer.clip_stopping = false;
                        match res {
                            Ok(clip) => {
                                composer.attachments.push(PendingAttachment::new(
                                    clip.filename,
                                    clip.bytes,
                                    None,
                                ));
                            }
                            Err(err) => {
                                composer.upload_warning =
                                    Some(format!("Audio clip encoding failed: {err}"));
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            ActiveClipRecorder::Video { recorder, .. } => {
                cx.spawn(async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move { recorder.stop() })
                        .await;
                    let _ = this.update(cx, |composer, cx| {
                        if composer.draft_gen != draft_gen || composer.edit_mode {
                            return;
                        }
                        composer.clip_stopping = false;
                        match res {
                            Ok(clip) => {
                                let thumbs = clip
                                    .thumbnail_frames
                                    .iter()
                                    .filter_map(crate::huddle_video::frame_to_render_image)
                                    .collect::<Vec<_>>();
                                if thumbs.is_empty() {
                                    composer.attachments.push(PendingAttachment::new(
                                        clip.filename,
                                        clip.bytes,
                                        None,
                                    ));
                                } else {
                                    let _ = composer.clear_clip_review(cx);
                                    composer.clip_review = Some(ClipReview {
                                        filename: clip.filename,
                                        bytes: clip.bytes,
                                        duration_ms: clip.duration_ms,
                                        thumbs,
                                        selected_thumb: 0,
                                    });
                                }
                            }
                            Err(err) => {
                                composer.upload_warning =
                                    Some(format!("Video clip encoding failed: {err}"));
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    /// Confirm the reviewed video clip (keeping the chosen thumbnail) and attach it (`F-COLLAB-099`).
    pub fn confirm_clip_review(&mut self, cx: &mut Context<Self>) {
        let preview = self.clip_review.as_ref().and_then(|review| {
            review
                .thumbs
                .get(review.selected_thumb)
                .or_else(|| review.thumbs.first())
                .and_then(|thumb| encode_render_image_png(thumb))
        });
        if let Some(review) = self.clear_clip_review(cx) {
            self.attachments.push(PendingAttachment::new(
                review.filename,
                review.bytes,
                preview,
            ));
            self.invalidate_layout_measure();
            cx.notify();
        }
    }

    /// Discard the pending video clip review without attaching.
    pub fn discard_clip_review(&mut self, cx: &mut Context<Self>) {
        let _ = self.clear_clip_review(cx);
        cx.notify();
    }

    fn spawn_clip_ticker(&mut self, cx: &mut Context<Self>) {
        self.clip_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let keep_going = this
                    .update(cx, |composer, cx| {
                        let Some(active) = composer.clip_recorder.as_ref() else {
                            return false;
                        };
                        let elapsed = match active {
                            ActiveClipRecorder::Audio(rec) => rec.elapsed_ms(),
                            ActiveClipRecorder::Video { recorder, .. } => recorder.elapsed_ms(),
                        };
                        // Enforce Slack's 5-minute clip cap (`F-COLLAB-107`).
                        if elapsed >= slackless_core::huddle::MAX_CLIP_DURATION_MS {
                            composer.stop_and_attach_clip(cx);
                            return false;
                        }
                        if let ActiveClipRecorder::Video { recorder, .. } = active
                            && let Some(vf) = recorder.latest_preview()
                            && let Some(img) = crate::huddle_video::frame_into_render_image(vf)
                            && let Some(old) = composer.clip_preview.replace(img)
                        {
                            cx.drop_image(old, None);
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui_kit::gpui::{ImageFormat, RenderImage};

    use super::super::{ClipReview, Composer};

    fn solid_bgra_thumb(bgra: [u8; 4]) -> Arc<RenderImage> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(bgra));
        Arc::new(RenderImage::new(vec![image::Frame::new(img)]))
    }

    #[::gpui::test]
    fn confirm_clip_review_preserves_selected_thumbnail_as_png_preview(
        cx: &mut ::gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let slot: Rc<RefCell<Option<::gpui::Entity<Composer>>>> = Rc::new(RefCell::new(None));
        let slot_in = slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let composer = Composer::new("Message #general".into(), fx, window, &mut *cx);
            *slot_in.borrow_mut() = Some(composer.clone());
            gpui_kit::base::Root::new(composer, window, cx)
        });
        let composer = slot.borrow_mut().take().expect("mounted Composer");

        // Thumb 0: BGRA red (B=0, G=0, R=255, A=255); Thumb 1: BGRA green (B=0, G=255, R=0, A=255).
        let thumb0 = solid_bgra_thumb([0, 0, 255, 255]);
        let thumb1 = solid_bgra_thumb([0, 255, 0, 255]);
        let expected_thumb1 = super::encode_render_image_png(&thumb1).expect("encode thumb 1");

        vcx.update(|_, cx| {
            composer.update(cx, |c, cx| {
                c.clip_review = Some(ClipReview {
                    filename: "clip.mp4".into(),
                    bytes: vec![1, 2, 3, 4],
                    duration_ms: 5_000,
                    thumbs: vec![thumb0, thumb1],
                    selected_thumb: 1,
                });
                c.confirm_clip_review(cx);
            });
            let c = composer.read(cx);
            assert!(c.clip_review.is_none());
            assert_eq!(c.attachments.len(), 1);
            let preview = c.attachments[0]
                .preview
                .as_ref()
                .expect("selected clip thumbnail must populate PendingAttachment.preview");
            assert_eq!(preview.format, ImageFormat::Png);
            assert_eq!(preview.bytes, expected_thumb1.bytes);

            let decoded =
                image::load_from_memory_with_format(&preview.bytes, image::ImageFormat::Png)
                    .expect("decode preview PNG")
                    .to_rgba8();
            assert_eq!(decoded.dimensions(), (2, 2));
            assert_eq!(decoded.get_pixel(0, 0).0, [0, 255, 0, 255]);
        });
    }
}
