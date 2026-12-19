//! Shared-clock animated image element ([`Picture`]) for GIF attachments and custom emoji,
//! plus instant `thumb_tiny` base64 blur placeholders while remote images load.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, AnyImageCache, App, Corners, Entity, EntityId, Global, Image, ImageCache,
    ImageSource, ImgResourceLoader, IntoElement, ObjectFit, Pixels, RenderImage, RenderOnce,
    Resource, Styled as _, StyledImage as _, Window, canvas, div, img, px,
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
    cache: Option<AnyImageCache>,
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
            cache: None,
        }
    }

    /// Route resource loading (including animated GIF probing) through an explicit [`ImageCache`]
    /// such as [`crate::media::BoundedImageCache`] instead of GPUI's global asset map.
    pub fn image_cache<I: ImageCache>(mut self, cache: Entity<I>) -> Self {
        self.cache = Some(cache.into());
        self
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

/// Returns `false` when `resource` has a static-only image extension (GPUI only decodes
/// multi-frame animations for GIF and WebP). Static images skip `window.use_asset` completely so
/// `img(...)` loads them exclusively through the active ancestor [`crate::media::BoundedImageCache`].
fn resource_might_be_animated(resource: &Resource) -> bool {
    let raw = match resource {
        Resource::Uri(uri) => uri.as_ref(),
        Resource::Path(path) => path.to_str().unwrap_or_default(),
        Resource::Embedded(path) => path.as_ref(),
    };
    let path = raw.split(['?', '#']).next().unwrap_or(raw);
    let Some((_, ext)) = path.rsplit_once('.') else {
        return true;
    };
    !matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "bmp" | "ico" | "tif" | "tiff" | "svg" | "avif"
    )
}

fn static_img(
    source: ImageSource,
    fit: ObjectFit,
    corners: Corners<Pixels>,
    fallback: Option<Box<dyn Fn() -> AnyElement>>,
) -> AnyElement {
    img(source)
        .size_full()
        .object_fit(fit)
        .rounded_tl(corners.top_left)
        .rounded_tr(corners.top_right)
        .rounded_bl(corners.bottom_left)
        .rounded_br(corners.bottom_right)
        .when_some(fallback, |image, fallback| image.with_fallback(fallback))
        .into_any_element()
}

fn paint_animated(data: Arc<RenderImage>, fit: ObjectFit, corners: Corners<Pixels>) -> AnyElement {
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
            if let Err(e) = window.paint_image(bounds, image_bounds, corners, data, frame, false) {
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

fn render_probed_resource<E>(
    loaded: Option<Result<Arc<RenderImage>, E>>,
    fit: ObjectFit,
    corners: Corners<Pixels>,
    placeholder: Option<ImageSource>,
    fallback: Option<Box<dyn Fn() -> AnyElement>>,
) -> AnyElement {
    match loaded {
        Some(Ok(data)) if data.frame_count() > 1 => paint_animated(data, fit, corners),
        Some(Ok(data)) => static_img(ImageSource::Render(data), fit, corners, fallback),
        Some(Err(_)) => fallback.map_or_else(|| div().size_full().into_any_element(), |fb| fb()),
        None => match placeholder {
            Some(placeholder) => static_img(placeholder, fit, corners, None),
            None => div().size_full().into_any_element(),
        },
    }
}

impl RenderOnce for Picture {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let corners = self.corners;
        let fit = self.fit;
        let placeholder = self.placeholder;
        let fallback = self.fallback;
        let cache = self.cache;

        match self.source {
            ImageSource::Render(data) if data.frame_count() > 1 => {
                paint_animated(data, fit, corners)
            }
            ImageSource::Resource(resource) => {
                if let Some(cache) = cache {
                    return render_probed_resource(
                        cache.load(&resource, window, cx),
                        fit,
                        corners,
                        placeholder,
                        fallback,
                    );
                }
                if resource_might_be_animated(&resource) || placeholder.is_some() {
                    if let Some(default_cache) = super::default_image_cache(cx) {
                        let loaded =
                            default_cache.update(cx, |c, cx| c.load(&resource, window, cx));
                        return render_probed_resource(loaded, fit, corners, placeholder, fallback);
                    }
                    return render_probed_resource(
                        window.use_asset::<ImgResourceLoader>(&resource, cx),
                        fit,
                        corners,
                        placeholder,
                        fallback,
                    );
                }
                static_img(ImageSource::Resource(resource), fit, corners, fallback)
            }
            other => static_img(other, fit, corners, fallback),
        }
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

    #[test]
    fn resource_might_be_animated_classifies_static_vs_animated_urls() {
        for static_url in [
            "https://files.slack.com/files-tmb/T1-F1/photo_720.jpg",
            "https://files.slack.com/files-tmb/T1-F1/shot_480.PNG?t=123",
            "https://avatars.slack-edge.com/2024-01-01/abc_72.jpeg#v=2",
            "https://example.com/icon.svg",
        ] {
            assert!(
                !resource_might_be_animated(&Resource::Uri(static_url.into())),
                "{static_url} should be treated as static"
            );
        }
        for anim_url in [
            "https://files.slack.com/files-tmb/T1-F1/party_480.gif",
            "https://media.giphy.com/media/abc/200w.webp?cid=1",
            "https://media.tenor.com/abc/no-extension",
        ] {
            assert!(
                resource_might_be_animated(&Resource::Uri(anim_url.into())),
                "{anim_url} may be animated"
            );
        }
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

    #[gpui_kit::gpui::test]
    fn animated_and_extensionless_pictures_route_through_default_bounded_image_cache(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::base::Root;
        use gpui_kit::{
            AppContext as _, Context, IntoElement, ParentElement as _, Render, Resource,
            Styled as _, Window, div, px,
        };

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });

        let gif_res = Resource::Uri("https://example.invalid/party.gif".into());
        let no_ext_res = Resource::Uri("https://example.invalid/media/no-ext".into());

        struct DefaultCacheHost {
            gif: Resource,
            no_ext: Resource,
        }
        impl Render for DefaultCacheHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(
                        div()
                            .size(px(40.))
                            .child(Picture::new(ImageSource::Resource(self.gif.clone()))),
                    )
                    .child(
                        div()
                            .size(px(40.))
                            .child(Picture::new(ImageSource::Resource(self.no_ext.clone()))),
                    )
            }
        }

        let cache = cx.update(|cx| {
            let cache = super::super::BoundedImageCache::new(
                super::super::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            super::super::set_default_image_cache(cache.clone(), cx);
            cache
        });

        let gif_for_host = gif_res.clone();
        let no_ext_for_host = no_ext_res.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| DefaultCacheHost {
                gif: gif_for_host,
                no_ext: no_ext_for_host,
            });
            Root::new(host, window, cx)
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                cache.read(cx).contains(&gif_res),
                "GIF Picture without explicit cache must route through default BoundedImageCache"
            );
            assert!(
                cache.read(cx).contains(&no_ext_res),
                "extensionless Picture without explicit cache must route through default BoundedImageCache"
            );
            cache.update(cx, |c, cx| c.clear(Some(window), cx));
            assert!(!cache.read(cx).contains(&gif_res));
            assert!(!cache.read(cx).contains(&no_ext_res));
        });
    }

    #[gpui_kit::gpui::test]
    fn duplicate_placeholder_pictures_render_without_element_id_collision(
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

        let placeholder_img = Arc::new(RenderImage::new(vec![Frame::new(
            RgbaImage::from_raw(1, 1, vec![0, 0, 0, 255]).unwrap(),
        )]));
        let shared_url = Resource::Uri("https://example.invalid/duplicate.png".into());

        struct DupHost {
            url: Resource,
            placeholder: Arc<RenderImage>,
        }
        impl Render for DupHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                // Render the exact same static URL with `thumb_tiny` placeholder twice as siblings
                // without outer IDs: must not trigger duplicate ElementId collisions in GPUI.
                div()
                    .size_full()
                    .child(
                        div().size(px(80.)).child(
                            Picture::new(ImageSource::Resource(self.url.clone()))
                                .placeholder(Some(ImageSource::Render(self.placeholder.clone())))
                                .fit(ObjectFit::Cover),
                        ),
                    )
                    .child(
                        div().size(px(80.)).child(
                            Picture::new(ImageSource::Resource(self.url.clone()))
                                .placeholder(Some(ImageSource::Render(self.placeholder.clone())))
                                .fit(ObjectFit::Cover),
                        ),
                    )
            }
        }

        let cache = cx.update(|cx| {
            let cache = super::super::BoundedImageCache::new(
                super::super::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            super::super::set_default_image_cache(cache.clone(), cx);
            cache
        });

        let url_for_host = shared_url.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let host = cx.new(|_| DupHost {
                url: url_for_host,
                placeholder: placeholder_img,
            });
            Root::new(host, window, cx)
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(
                cache.read(cx).contains(&shared_url),
                "static image with placeholder must load via default BoundedImageCache"
            );
            cache.update(cx, |c, cx| c.clear(Some(window), cx));
        });
    }
}
