//! Shared-clock animated image element ([`Picture`]) for GIF attachments and custom emoji,
//! plus instant `thumb_tiny` base64 blur placeholders while remote images load.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, Corners, EntityId, Global, Image, ImageSource, ImgResourceLoader, IntoElement,
    ObjectFit, ParentElement as _, Pixels, RenderImage, RenderOnce, Styled as _, StyledImage as _,
    Window, canvas, div, img, px,
};

/// Decode a standard or URL-safe Base64 string (ignoring ASCII whitespace, tolerant of optional
/// missing `=` padding). Returns `None` on invalid bytes or impossible 1-char trailing groups.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for &b in input.as_bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    if bits == 6 {
        return None;
    }
    Some(out)
}

fn thumb_tiny_hash(raw: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in raw.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Decode Slack's inline `thumb_tiny` Base64 blur placeholder into a GPUI [`ImageSource`],
/// cached in a bounded thread-local LRU so repeated renders never re-decode Base64.
/// Accepts raw Base64 or a `data:image/...;base64,...` URI and sniffs JPEG/PNG/WebP/GIF magic
/// bytes via [`super::clipboard::detect_image_format`].
pub fn thumb_tiny_source(raw: Option<&str>) -> Option<ImageSource> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    struct Entry {
        hash: u64,
        raw: String,
        image: Option<Arc<Image>>,
    }
    thread_local! {
        static CACHE: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    }
    const MAX_ENTRIES: usize = 64;
    // Cap decoded placeholder payload at 64 KiB (Slack's `thumb_tiny` is typically <2 KiB).
    const MAX_RAW_LEN: usize = 96 * 1024;
    if raw.len() > MAX_RAW_LEN {
        return None;
    }

    let hash = thumb_tiny_hash(raw);
    let image = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(pos) = cache.iter().position(|e| e.hash == hash && e.raw == raw) {
            let entry = cache.remove(pos);
            let img = entry.image.clone();
            cache.push(entry);
            return img;
        }
        let payload = raw
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,").map(|(_, data)| data))
            .unwrap_or(raw);
        let decoded = decode_base64(payload).and_then(|bytes| {
            let format = super::clipboard::detect_image_format(&bytes)?;
            Some(Arc::new(Image::from_bytes(format, bytes)))
        });
        if cache.len() >= MAX_ENTRIES {
            cache.remove(0);
        }
        cache.push(Entry {
            hash,
            raw: raw.to_owned(),
            image: decoded.clone(),
        });
        decoded
    });
    image.map(ImageSource::Image)
}

/// An image filling its parent; an animated one (a GIF, an animated custom emoji) plays at
/// its own frame delays. GPUI's animated `img` asks for a frame every vsync, redrawing the
/// window about 120 times a second while one shows (68% CPU for one GIF, against 0.6% idle).
/// A `Picture` paints the frame itself from the same cached decode, picks it from a clock
/// every animation shares, and asks for a redraw only when its frame changes, of only the
/// view it is painted in. All animations share one tick grid, so however many play, they
/// cost at most 20 redraws a second. A picture that is not painted (scrolled away, or in a
/// covered or minimized window, which macOS does not draw) asks for nothing until it is.
#[derive(IntoElement)]
pub struct Picture {
    source: ImageSource,
    fit: ObjectFit,
    corners: Corners<Pixels>,
    placeholder: Option<ImageSource>,
    fallback: Option<Box<dyn Fn() -> AnyElement>>,
}

/// Animation redraw grid for full GIF attachments (20 fps — silky smooth, 33% lighter than 30 fps).
const TICK_GIF: Duration = Duration::from_nanos(1_000_000_000 / 20);
/// Animation redraw grid for tiny inline custom emoji (<= 48px: 10 fps matches GIF's standard
/// 100ms frame delay and cuts full-window relayout CPU by 3x while staying crisp at 20x20 px).
const TICK_EMOJI: Duration = Duration::from_nanos(1_000_000_000 / 10);

/// The clock animated [`Picture`]s pick their frame from, and the next redraw: when it lands
/// and the views it notifies.
struct Clock {
    epoch: Instant,
    next: Option<(Instant, Vec<EntityId>)>,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            next: None,
        }
    }
}

impl Global for Clock {}

impl Picture {
    pub fn new(source: impl Into<ImageSource>) -> Self {
        Self {
            source: source.into(),
            fit: ObjectFit::Contain,
            corners: Corners::all(px(0.)),
            placeholder: None,
            fallback: None,
        }
    }

    pub fn fit(mut self, fit: ObjectFit) -> Self {
        self.fit = fit;
        self
    }

    pub fn radius(mut self, radius: Pixels) -> Self {
        self.corners = Corners::all(radius);
        self
    }

    /// Round only the top-left and top-right corners (e.g. card header previews whose bottom edge
    /// sits flush against a divider).
    pub fn top_radius(mut self, radius: Pixels) -> Self {
        self.corners = Corners {
            top_left: radius,
            top_right: radius,
            bottom_left: px(0.),
            bottom_right: px(0.),
        };
        self
    }

    /// Low-resolution inline preview (e.g. Slack's `thumb_tiny`) painted on frame 0 while a
    /// remote `ImageSource::Resource` is still downloading/decoding.
    pub fn placeholder(mut self, placeholder: Option<ImageSource>) -> Self {
        self.placeholder = placeholder;
        self
    }

    /// What shows when the image fails to load.
    pub fn fallback(mut self, fallback: impl Fn() -> AnyElement + 'static) -> Self {
        self.fallback = Some(Box::new(fallback));
        self
    }
}

impl RenderOnce for Picture {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let resource_state = match &self.source {
            ImageSource::Resource(resource) => {
                Some(window.use_asset::<ImgResourceLoader>(resource, cx))
            }
            _ => None,
        };
        let is_loading = matches!(resource_state, Some(None));
        let loaded = match &self.source {
            ImageSource::Resource(_) => resource_state.and_then(|s| s.and_then(Result::ok)),
            ImageSource::Render(data) => Some(data.clone()),
            _ => None,
        };
        // Still images, and any image while it loads or fails, stay GPUI's own img.
        let corners = self.corners;
        let Some(data) = loaded.filter(|data| data.frame_count() > 1) else {
            if is_loading && let Some(placeholder) = self.placeholder {
                let placeholder_fit = match &self.fit {
                    ObjectFit::Fill => ObjectFit::Fill,
                    ObjectFit::Contain => ObjectFit::Contain,
                    ObjectFit::Cover => ObjectFit::Cover,
                    ObjectFit::ScaleDown => ObjectFit::ScaleDown,
                    ObjectFit::None => ObjectFit::None,
                };
                return div()
                    .relative()
                    .size_full()
                    .child(
                        img(placeholder)
                            .size_full()
                            .object_fit(placeholder_fit)
                            .rounded_tl(corners.top_left)
                            .rounded_tr(corners.top_right)
                            .rounded_bl(corners.bottom_left)
                            .rounded_br(corners.bottom_right),
                    )
                    .child(
                        img(self.source)
                            .absolute()
                            .inset_0()
                            .size_full()
                            .object_fit(self.fit)
                            .rounded_tl(corners.top_left)
                            .rounded_tr(corners.top_right)
                            .rounded_bl(corners.bottom_left)
                            .rounded_br(corners.bottom_right)
                            .when_some(self.fallback, |image, fallback| {
                                image.with_fallback(fallback)
                            }),
                    )
                    .into_any_element();
            }
            return img(self.source)
                .size_full()
                .object_fit(self.fit)
                .rounded_tl(corners.top_left)
                .rounded_tr(corners.top_right)
                .rounded_bl(corners.bottom_left)
                .rounded_br(corners.bottom_right)
                .when_some(self.fallback, |image, fallback| {
                    image.with_fallback(fallback)
                })
                .into_any_element();
        };
        let fit = self.fit;
        canvas(
            |_, _, _| {},
            move |bounds, (), window, cx| {
                // Pause animated GIFs/emojis whenever the window is unfocused (0% background CPU;
                // GPUI repaints automatically on window activation, resuming animations seamlessly).
                let is_small_emoji = bounds.size.width <= px(48.) && bounds.size.height <= px(48.);
                let tick = if is_small_emoji { TICK_EMOJI } else { TICK_GIF };
                let epoch = cx.default_global::<Clock>().epoch;
                let ticks = epoch.elapsed().as_nanos() / tick.as_nanos();
                let at = Duration::from_nanos((ticks * tick.as_nanos()) as u64);
                let (frame, shows_for) = frame_at(&data, at);
                let display = crate::preferences::display_prefs(cx);
                let window_active = window.is_window_active();
                let frozen = !display.animate_emoji
                    || display.reduce_motion
                    || cx.reduce_motion()
                    || !window_active;
                let frame = if frozen { 0 } else { frame };
                let image_bounds = fit.get_bounds(bounds, data.size(frame));
                if let Err(e) =
                    window.paint_image(bounds, image_bounds, corners, data, frame, false)
                {
                    tracing::warn!("could not paint an animated image: {e}");
                }
                // Only an active, visible picture schedules its next frame.
                if !frozen && window.content_mask().bounds.intersects(&bounds) {
                    schedule(
                        epoch + at + shows_for.max(tick),
                        tick,
                        window.current_view(),
                        cx,
                    );
                }
            },
        )
        .size_full()
        .into_any_element()
    }
}

/// The frame showing `elapsed` into `data`'s loop, and how much longer it shows.
fn frame_at(data: &RenderImage, elapsed: Duration) -> (usize, Duration) {
    // Browsers play a delay of 10ms or less as 100ms; so does Slack.
    let delay = |frame| match Duration::from(data.delay(frame)) {
        delay if delay <= Duration::from_millis(10) => Duration::from_millis(100),
        delay => delay,
    };
    let frames = data.frame_count();
    let total: Duration = (0..frames).map(delay).sum();
    let mut left = Duration::from_nanos((elapsed.as_nanos() % total.as_nanos()) as u64);
    for frame in 0..frames {
        let shows = delay(frame);
        if left < shows {
            return (frame, shows - left);
        }
        left -= shows;
    }
    (0, delay(0))
}

/// Redraw `view` at `due`, rounded up to `tick`. A redraw already scheduled no
/// later takes the view along; a later one moves up, keeping the views it had.
fn schedule(due: Instant, tick: Duration, view: EntityId, cx: &mut App) {
    let clock = cx.default_global::<Clock>();
    let ticks = due
        .duration_since(clock.epoch)
        .as_nanos()
        .div_ceil(tick.as_nanos());
    let at = clock.epoch + Duration::from_nanos((ticks * tick.as_nanos()) as u64);
    let views = match &mut clock.next {
        Some((next, views)) if *next <= at => {
            if !views.contains(&view) {
                views.push(view);
            }
            return;
        }
        next => {
            let mut views = next.take().map(|(_, views)| views).unwrap_or_default();
            if !views.contains(&view) {
                views.push(view);
            }
            views
        }
    };
    clock.next = Some((at, views));
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(at.saturating_duration_since(Instant::now()))
            .await;
        cx.update(|cx| {
            let clock = cx.global_mut::<Clock>();
            // A redraw moved up meanwhile took this one's views along.
            if clock.next.as_ref().is_some_and(|(next, _)| *next == at) {
                let views = clock
                    .next
                    .take()
                    .map(|(_, views)| views)
                    .unwrap_or_default();
                for view in views {
                    cx.notify(view);
                }
            }
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, Frame, RgbaImage};

    #[test]
    fn frame_at_clamps_short_delays_and_loops() {
        let img = RenderImage::new(vec![
            // <=10ms delay is clamped to 100ms (browser/Slack behavior).
            Frame::from_parts(RgbaImage::new(1, 1), 0, 0, Delay::from_numer_denom_ms(5, 1)),
            Frame::from_parts(
                RgbaImage::new(1, 1),
                0,
                0,
                Delay::from_numer_denom_ms(200, 1),
            ),
        ]);
        assert_eq!(
            frame_at(&img, Duration::from_millis(0)),
            (0, Duration::from_millis(100))
        );
        assert_eq!(
            frame_at(&img, Duration::from_millis(40)),
            (0, Duration::from_millis(60))
        );
        assert_eq!(
            frame_at(&img, Duration::from_millis(100)),
            (1, Duration::from_millis(200))
        );
        assert_eq!(
            frame_at(&img, Duration::from_millis(250)),
            (1, Duration::from_millis(50))
        );
        // Wraps modulo 300ms total loop duration.
        assert_eq!(
            frame_at(&img, Duration::from_millis(310)),
            (0, Duration::from_millis(90))
        );
    }

    #[test]
    fn decode_base64_and_thumb_tiny_source_decode_sniff_and_cache() {
        // Standard, URL-safe, unpadded, and whitespace-tolerant Base64.
        assert_eq!(
            decode_base64("aGVsbG8=").as_deref(),
            Some(b"hello".as_slice())
        );
        assert_eq!(
            decode_base64("aGVs bG8\n").as_deref(),
            Some(b"hello".as_slice())
        );
        assert_eq!(decode_base64("-_8").as_deref(), Some(&[0xfb, 0xff][..]));
        // Invalid characters or impossible 1-char trailing group return None.
        assert_eq!(decode_base64("!!!"), None);
        assert_eq!(decode_base64("A"), None);

        // Raw JPEG bytes (`FF D8 FF E0 ...`) -> ImageFormat::Jpeg, cached by Arc identity.
        let jpeg_b64 = "/9j/4AAQSkZJRg==";
        let first = thumb_tiny_source(Some(jpeg_b64)).expect("valid jpeg thumb_tiny");
        let second = thumb_tiny_source(Some(jpeg_b64)).expect("cached jpeg thumb_tiny");
        match (&first, &second) {
            (ImageSource::Image(a), ImageSource::Image(b)) => {
                assert_eq!(a.format, gpui_kit::gpui::ImageFormat::Jpeg);
                assert!(
                    Arc::ptr_eq(a, b),
                    "thumb_tiny LRU should reuse decoded Arc<Image>"
                );
            }
            _ => panic!("expected ImageSource::Image"),
        }

        // `data:image/png;base64,...` URI prefix -> ImageFormat::Png.
        let png_uri = "data:image/png;base64,iVBORw0KGgo=";
        match thumb_tiny_source(Some(png_uri)) {
            Some(ImageSource::Image(img)) => {
                assert_eq!(img.format, gpui_kit::gpui::ImageFormat::Png);
            }
            _ => panic!("expected Png ImageSource"),
        }

        // Empty, non-image bytes, or oversized strings safely return None.
        assert!(thumb_tiny_source(None).is_none());
        assert!(thumb_tiny_source(Some("   ")).is_none());
        assert!(thumb_tiny_source(Some("aGVsbG8=")).is_none());
        let huge = "A".repeat(100 * 1024);
        assert!(thumb_tiny_source(Some(&huge)).is_none());
    }

    #[gpui_kit::gpui::test]
    fn animated_picture_paints_and_coalesces_redraw_schedule_and_placeholder_renders(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use gpui_kit::{
            AppContext as _, Context, IntoElement, ObjectFit, ParentElement as _, Render, Resource,
            Styled as _, Window, div, px,
        };

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let f1 = Frame::from_parts(
            RgbaImage::from_raw(2, 2, vec![255; 16]).expect("f1"),
            0,
            0,
            Delay::from_numer_denom_ms(100, 1),
        );
        let f2 = Frame::from_parts(
            RgbaImage::from_raw(2, 2, vec![128; 16]).expect("f2"),
            0,
            0,
            Delay::from_numer_denom_ms(100, 1),
        );
        let anim = Arc::new(RenderImage::new(vec![f1, f2]));
        let placeholder_img = Arc::new(RenderImage::new(vec![Frame::new(
            RgbaImage::from_raw(1, 1, vec![0, 0, 0, 255]).unwrap(),
        )]));

        struct PicHost {
            anim: Arc<RenderImage>,
            placeholder: Arc<RenderImage>,
        }
        impl Render for PicHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div().size(px(32.)).child(
                            Picture::new(ImageSource::Render(self.anim.clone()))
                                .fit(ObjectFit::Contain)
                                .radius(px(4.)),
                        ),
                    )
                    .child(
                        div().size(px(120.)).child(
                            Picture::new(ImageSource::Render(self.anim.clone()))
                                .fit(ObjectFit::Cover)
                                .radius(px(8.)),
                        ),
                    )
                    .child(
                        div().size(px(80.)).child(
                            Picture::new(ImageSource::Resource(Resource::Uri(
                                "https://example.invalid/loading.png".into(),
                            )))
                            .placeholder(Some(ImageSource::Render(self.placeholder.clone())))
                            .fit(ObjectFit::ScaleDown)
                            .radius(px(6.)),
                        ),
                    )
            }
        }

        let (root, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| PicHost {
                anim,
                placeholder: placeholder_img,
            });
            Root::new(host, window, cx)
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // Verify schedule coalesces views onto an existing earlier deadline and moves up for an
        // earlier due time while preserving previously registered views.
        let v1 = root.entity_id();
        vcx.update(|_, cx| {
            let v2 = cx.new(|_| gpui_kit::Empty).entity_id();
            let epoch = cx.default_global::<Clock>().epoch;
            cx.global_mut::<Clock>().next = None;
            let later = epoch + Duration::from_millis(500);
            let earlier = epoch + Duration::from_millis(120);
            schedule(later, TICK_GIF, v1, cx);
            let (first_at, first_views) = cx
                .global::<Clock>()
                .next
                .clone()
                .expect("schedule must populate Clock::next");
            assert_eq!(first_views, vec![v1]);

            // Later deadline joins existing slot without replacing it.
            schedule(later + Duration::from_millis(200), TICK_GIF, v2, cx);
            let (same_at, both_views) = cx.global::<Clock>().next.clone().expect("coalesced slot");
            assert_eq!(same_at, first_at);
            assert_eq!(both_views, vec![v1, v2]);

            // Earlier deadline moves the timer up while keeping both views.
            schedule(earlier, TICK_EMOJI, v1, cx);
            let (moved_at, kept_views) = cx.global::<Clock>().next.clone().expect("moved slot");
            assert!(moved_at < first_at);
            assert_eq!(kept_views, vec![v1, v2]);
        });
    }
}
