//! Byte-budgeted LRU [`gpui_kit::gpui::ImageCache`] for remote and local images.
//!
//! GPUI's default global `App::loading_assets` cache never evicts decoded `RenderImage` bitmaps or
//! Metal GPU sprite-atlas tiles. Wrapping scroll panes and viewers in a [`BoundedImageCache`]
//! caps decoded BGRA memory, calls `cx.drop_image(...)` when evicting least-recently-used entries,
//! and provides non-fetching eviction/removal (unlike `window.get_asset`, which starts a new HTTP
//! download for any unloaded URL).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use futures::AsyncReadExt as _;
use gpui_kit::gpui::http_client::{AsyncBody, HttpClient, http::header::CONTENT_LENGTH};
use gpui_kit::gpui::{
    App, AppContext as _, Entity, EntityId, Global, ImageCache, ImageCacheError, ImageCacheItem,
    RenderImage, Resource, SharedUri, SvgRenderer, Task, WeakEntity, Window,
};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, Rgba};
use smallvec::SmallVec;

/// Default decoded BGRA byte budget for transcript/media panes (128 MiB).
pub const DEFAULT_MEDIA_IMAGE_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Default decoded BGRA byte budget for transient viewers / GIF pickers (48 MiB).
pub const TRANSIENT_IMAGE_CACHE_BYTES: usize = 48 * 1024 * 1024;
/// Maximum width or height (in pixels) for bounded static-image decoding: keeps 2x Retina
/// crispness for unfurls and 720px Slack thumbnails while cutting 4000x3000 OG images from
/// 48 MiB down to ~3 MiB BGRA.
pub const DEFAULT_MAX_DECODE_DIM: u32 = 1280;
/// Maximum remote image payload read into memory before decoding (matches GPUI's 32 MiB cap).
const MAX_REMOTE_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum error response body captured in [`ImageCacheError::BadStatus`] (matches GPUI's 1 KiB).
const MAX_ERROR_BODY_BYTES: u64 = 1024;
/// Maximum tracked entries even if images are tiny (avatars/custom emoji) or still loading.
const MAX_ENTRIES: usize = 1024;
/// Entries touched within this window of the current `load()` belong to the active viewport
/// paint burst and are protected from byte-budget eviction so an oversized decoded image
/// (> `max_bytes`) cannot infinitely thrash sibling entries on every frame.
const ACTIVE_BURST_WINDOW: Duration = Duration::from_millis(50);

async fn fetch_remote_image_bytes(
    client: Arc<dyn HttpClient>,
    uri: &SharedUri,
) -> Result<Vec<u8>, ImageCacheError> {
    let too_large = || {
        ImageCacheError::from(anyhow::anyhow!(
            "image at {uri} exceeds the limit of {MAX_REMOTE_IMAGE_BYTES} bytes"
        ))
    };

    let mut response = client
        .get(uri.as_ref(), AsyncBody::empty(), true)
        .await
        .with_context(|| format!("loading image asset from {uri:?}"))?;

    if !response.status().is_success() {
        let mut body = Vec::new();
        response
            .body_mut()
            .take(MAX_ERROR_BODY_BYTES)
            .read_to_end(&mut body)
            .await?;
        let mut body = String::from_utf8_lossy(&body).into_owned();
        let first_line = body.lines().next().unwrap_or("").trim_end();
        body.truncate(first_line.len());
        return Err(ImageCacheError::BadStatus {
            uri: uri.clone(),
            status: response.status(),
            body,
        });
    }

    let content_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if content_length.is_some_and(|length| length > MAX_REMOTE_IMAGE_BYTES) {
        return Err(too_large());
    }

    let mut body = Vec::new();
    response
        .body_mut()
        .take(MAX_REMOTE_IMAGE_BYTES + 1)
        .read_to_end(&mut body)
        .await?;
    if body.len() as u64 > MAX_REMOTE_IMAGE_BYTES {
        return Err(too_large());
    }
    Ok(body)
}

fn decode_static_from_decoder(
    mut decoder: impl ImageDecoder,
    max_decode_dim: Option<u32>,
) -> Result<SmallVec<[image::Frame; 1]>, ImageCacheError> {
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);

    if let Some(max_dim) = max_decode_dim
        && max_dim > 0
        && img.width().max(img.height()) > max_dim
    {
        img = img.resize(max_dim, max_dim, FilterType::Triangle);
    }

    let mut rgba = img.into_rgba8();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Ok(SmallVec::from_elem(image::Frame::new(rgba), 1))
}

fn decode_static_frames(
    bytes: &[u8],
    format: ImageFormat,
    max_decode_dim: Option<u32>,
) -> Result<SmallVec<[image::Frame; 1]>, ImageCacheError> {
    let decoder = image::ImageReader::with_format(Cursor::new(bytes), format).into_decoder()?;
    decode_static_from_decoder(decoder, max_decode_dim)
}

fn decode_animated_frames<'a>(
    decoder: impl AnimationDecoder<'a>,
    format_name: &str,
) -> Result<SmallVec<[image::Frame; 1]>, ImageCacheError> {
    let mut frames = SmallVec::new();
    for frame in decoder.into_frames() {
        match frame {
            Ok(mut frame) => {
                for px in frame.buffer_mut().as_chunks_mut::<4>().0 {
                    px.swap(0, 2);
                }
                frames.push(frame);
            }
            Err(err) => {
                tracing::debug!(format = format_name, error = %err, "skipping animation frame");
            }
        }
    }
    if frames.is_empty() {
        return Err(ImageCacheError::from(anyhow::anyhow!(
            "{format_name} could not be decoded: all frames failed"
        )));
    }
    Ok(frames)
}

fn decode_gif_frames(bytes: &[u8]) -> Result<SmallVec<[image::Frame; 1]>, ImageCacheError> {
    let decoder = GifDecoder::new(Cursor::new(bytes))?;
    decode_animated_frames(decoder, "GIF")
}

fn decode_webp_frames(
    bytes: &[u8],
    max_decode_dim: Option<u32>,
) -> Result<SmallVec<[image::Frame; 1]>, ImageCacheError> {
    let mut decoder = WebPDecoder::new(Cursor::new(bytes))?;
    if decoder.has_animation() {
        let _ = decoder.set_background_color(Rgba([0, 0, 0, 0]));
        decode_animated_frames(decoder, "WebP")
    } else {
        decode_static_from_decoder(decoder, max_decode_dim)
    }
}

/// Decode raw image bytes into BGRA [`RenderImage`] frames, downscaling oversized static raster
/// images to fit within `max_decode_dim` while leaving animated GIFs/WebPs unresized.
fn decode_image_bytes(
    bytes: &[u8],
    max_decode_dim: Option<u32>,
    svg_renderer: Option<&SvgRenderer>,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    match image::guess_format(bytes) {
        Ok(format) => {
            let frames = match format {
                ImageFormat::Gif => decode_gif_frames(bytes)?,
                ImageFormat::WebP => decode_webp_frames(bytes, max_decode_dim)?,
                _ => decode_static_frames(bytes, format, max_decode_dim)?,
            };
            Ok(Arc::new(RenderImage::new(frames)))
        }
        Err(err) => {
            if let Some(svg_renderer) = svg_renderer {
                svg_renderer
                    .render_single_frame(bytes, 1.0)
                    .map_err(Into::into)
            } else {
                Err(err.into())
            }
        }
    }
}

async fn load_downscaled_remote_image(
    client: Arc<dyn HttpClient>,
    uri: SharedUri,
    max_dim: u32,
    svg_renderer: SvgRenderer,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    let result = async {
        let bytes = fetch_remote_image_bytes(client, &uri).await?;
        decode_image_bytes(&bytes, Some(max_dim), Some(&svg_renderer))
    }
    .await;
    if let Err(ref err) = result {
        tracing::debug!(uri = %uri, error = %err, "failed to load downscaled image");
    }
    result
}

enum DownscaledLoadState {
    Loading(HashSet<EntityId>),
    Loaded(Result<Arc<RenderImage>, ImageCacheError>),
}

/// Async remote image load mirroring GPUI's `ImageCacheItem` lifecycle (view notifications on
/// completion, cancellation on drop) while capping static raster decode dimensions.
struct DownscaledLoad {
    state: Rc<RefCell<DownscaledLoadState>>,
    // Keep the owner outside `state` so publishing a result cannot cancel its own task.
    _task: Task<()>,
}

impl DownscaledLoad {
    fn new(uri: SharedUri, max_dim: u32, cx: &App) -> Self {
        let state = Rc::new(RefCell::new(DownscaledLoadState::Loading(HashSet::new())));
        let client = cx.http_client();
        let svg_renderer = cx.svg_renderer();
        let bg_task = cx.background_executor().spawn(load_downscaled_remote_image(
            client,
            uri,
            max_dim,
            svg_renderer,
        ));
        let task = cx.spawn({
            let state = Rc::downgrade(&state);
            async move |cx| {
                let result = bg_task.await;
                let Some(state) = state.upgrade() else {
                    return;
                };
                let views = {
                    let previous = std::mem::replace(
                        &mut *state.borrow_mut(),
                        DownscaledLoadState::Loaded(result),
                    );
                    match previous {
                        DownscaledLoadState::Loading(views) => views,
                        DownscaledLoadState::Loaded(_) => HashSet::new(),
                    }
                };
                cx.update(|cx| {
                    for view in views {
                        cx.notify(view);
                    }
                });
            }
        });
        Self { state, _task: task }
    }

    fn get(&self) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match &*self.state.borrow() {
            DownscaledLoadState::Loading(_) => None,
            DownscaledLoadState::Loaded(result) => Some(result.clone()),
        }
    }

    fn use_image(&self, window: &Window) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match &mut *self.state.borrow_mut() {
            DownscaledLoadState::Loading(views) => {
                views.insert(window.current_view());
                None
            }
            DownscaledLoadState::Loaded(result) => Some(result.clone()),
        }
    }
}

enum CachedItem {
    Native(ImageCacheItem),
    Downscaled(DownscaledLoad),
}

impl CachedItem {
    fn new(resource: &Resource, max_decode_dim: Option<u32>, cx: &mut App) -> Self {
        if let (Some(max_dim), Resource::Uri(uri)) = (max_decode_dim, resource) {
            Self::Downscaled(DownscaledLoad::new(uri.clone(), max_dim, cx))
        } else {
            Self::Native(ImageCacheItem::new(resource, cx))
        }
    }

    fn get(&self) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            Self::Native(item) => item.get(),
            Self::Downscaled(load) => load.get(),
        }
    }

    fn use_image(&self, window: &Window) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        match self {
            Self::Native(item) => item.use_image(window),
            Self::Downscaled(load) => load.use_image(window),
        }
    }
}

fn hash_resource(resource: &Resource) -> u64 {
    let mut hasher = DefaultHasher::new();
    resource.hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn render_image_bytes(image: &RenderImage) -> usize {
    let frames = image.frame_count().max(1);
    let sz = image.size(0);
    let w = i32::from(sz.width).max(0) as usize;
    let h = i32::from(sz.height).max(0) as usize;
    w.saturating_mul(h).saturating_mul(4).saturating_mul(frames)
}

struct CacheEntry {
    item: CachedItem,
    bytes: usize,
    last_used: u64,
    last_used_at: Instant,
}

/// Byte-budgeted LRU implementation of [`ImageCache`] that releases evicted Metal textures.
pub struct BoundedImageCache {
    entries: HashMap<u64, CacheEntry>,
    max_bytes: usize,
    max_entries: usize,
    max_decode_dim: Option<u32>,
    total_bytes: usize,
    clock: u64,
}

impl BoundedImageCache {
    pub fn new(max_bytes: usize, cx: &mut App) -> Entity<Self> {
        Self::new_with_limits(max_bytes, MAX_ENTRIES, Some(DEFAULT_MAX_DECODE_DIM), cx)
    }

    /// Create a bounded cache that decodes every image at native full resolution (for lossless
    /// zoom viewers).
    pub fn new_unscaled(max_bytes: usize, cx: &mut App) -> Entity<Self> {
        Self::new_with_limits(max_bytes, MAX_ENTRIES, None, cx)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(max_bytes: usize, max_entries: usize, cx: &mut App) -> Entity<Self> {
        Self::new_with_limits(max_bytes, max_entries, Some(DEFAULT_MAX_DECODE_DIM), cx)
    }

    fn new_with_limits(
        max_bytes: usize,
        max_entries: usize,
        max_decode_dim: Option<u32>,
        cx: &mut App,
    ) -> Entity<Self> {
        let entity = cx.new(|_| Self {
            entries: HashMap::new(),
            max_bytes,
            max_entries,
            max_decode_dim,
            total_bytes: 0,
            clock: 0,
        });
        let entity_id = entity.entity_id();
        let weak = entity.downgrade();
        let active = cx.default_global::<ActiveImageCaches>();
        active.0.retain(|(_, w)| w.upgrade().is_some());
        active.0.push((entity_id, weak));
        cx.observe_release(&entity, move |cache, cx| {
            for (_, entry) in std::mem::take(&mut cache.entries) {
                if let Some(Ok(image)) = entry.item.get() {
                    cx.drop_image(image, None);
                }
            }
            cache.total_bytes = 0;
            if cx.has_global::<ActiveImageCaches>() {
                cx.global_mut::<ActiveImageCaches>()
                    .0
                    .retain(|(id, w)| *id != entity_id && w.upgrade().is_some());
            }
        })
        .detach();
        entity
    }

    /// Load or touch `resource`, accounting for decoded BGRA size once loaded and evicting LRU
    /// entries beyond `max_bytes` / `max_entries`.
    pub fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.load_at(resource, Instant::now(), window, cx)
    }

    fn load_at(
        &mut self,
        resource: &Resource,
        now: Instant,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = hash_resource(resource);
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;

        let max_decode_dim = self.max_decode_dim;
        let entry = self.entries.entry(key).or_insert_with(|| CacheEntry {
            item: CachedItem::new(resource, max_decode_dim, cx),
            bytes: 0,
            last_used: tick,
            last_used_at: now,
        });
        entry.last_used = tick;
        entry.last_used_at = now;
        let result = entry.item.use_image(window);
        if entry.bytes == 0
            && let Some(Ok(ref image)) = result
        {
            let bytes = render_image_bytes(image);
            entry.bytes = bytes;
            self.total_bytes = self.total_bytes.saturating_add(bytes);
        }
        self.evict_if_needed(key, now, window, cx);
        result
    }

    /// Check the cached result without starting a load or subscribing to completion.
    pub fn peek(&self, resource: &Resource) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        let key = hash_resource(resource);
        self.entries.get(&key).and_then(|entry| entry.item.get())
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, resource: &Resource) -> bool {
        let key = hash_resource(resource);
        self.entries.contains_key(&key)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Remove a single resource from this cache (whether loaded, loading, or failed) without
    /// triggering a fetch, releasing any decoded Metal texture when present.
    pub(crate) fn remove(
        &mut self,
        resource: &Resource,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        let key = hash_resource(resource);
        if let Some(entry) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image, window);
            }
        }
    }

    /// Remove a single resource ONLY if it is already in the cache (never triggers a fetch).
    #[allow(dead_code)]
    pub fn remove_if_loaded(&mut self, resource: &Resource, window: &mut Window, cx: &mut App) {
        self.remove(resource, Some(window), cx);
    }

    /// Drop every cached image and release its Metal GPU textures.
    pub fn clear(&mut self, window: Option<&mut Window>, cx: &mut App) {
        let entries = std::mem::take(&mut self.entries);
        self.total_bytes = 0;
        let mut win = window;
        for (_, entry) in entries {
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image, win.as_deref_mut());
            }
        }
    }

    fn evict_entry(&mut self, key: u64, window: &mut Window, cx: &mut App) {
        if let Some(entry) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            if let Some(Ok(image)) = entry.item.get() {
                cx.drop_image(image, Some(window));
            }
        }
    }

    fn evict_if_needed(&mut self, keep_key: u64, now: Instant, window: &mut Window, cx: &mut App) {
        // 1. Byte-budget eviction: only consider decoded entries with `bytes > 0` so 0-byte
        //    negative-cached errors (e.g. 404) and in-flight `Loading` tasks are never wiped out
        //    for zero byte savings.
        while self.total_bytes > self.max_bytes && self.entries.len() > 1 {
            // Prefer least-recently-used decoded entries outside the current viewport paint burst.
            let stale_victim = self
                .entries
                .iter()
                .filter(|&(&k, entry)| {
                    k != keep_key
                        && entry.bytes > 0
                        && now.saturating_duration_since(entry.last_used_at) >= ACTIVE_BURST_WINDOW
                })
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(&k, _)| k);

            let victim_key = if let Some(k) = stale_victim {
                k
            } else {
                // Every remaining byte-bearing candidate was touched in the same active viewport
                // burst. Avoid infinite thrashing when a single oversized entry (> max_bytes)
                // shares the viewport with sibling icons/avatars; only evict active-burst entries
                // as a hard-cap last resort when total bytes excluding the single largest entry
                // still exceed 2x `max_bytes`.
                let largest_bytes = self
                    .entries
                    .values()
                    .map(|entry| entry.bytes)
                    .max()
                    .unwrap_or(0);
                let hard_cap = self.max_bytes.saturating_mul(2);
                if self.total_bytes.saturating_sub(largest_bytes) <= hard_cap {
                    break;
                }
                let Some(k) = self
                    .entries
                    .iter()
                    .filter(|&(&k, entry)| k != keep_key && entry.bytes > 0)
                    .min_by_key(|(_, entry)| entry.last_used)
                    .map(|(&k, _)| k)
                else {
                    break;
                };
                k
            };
            self.evict_entry(victim_key, window, cx);
        }

        // 2. Count-budget eviction: prefer evicting settled decoded images (stale first, then
        //    recent), then settled `Err` entries, and cancel in-flight `Loading` tasks only if
        //    no settled entries remain.
        while self.entries.len() > self.max_entries && self.entries.len() > 1 {
            let victim = self
                .entries
                .iter()
                .filter(|&(&k, _)| k != keep_key)
                .min_by_key(|(_, entry)| {
                    let is_stale =
                        now.saturating_duration_since(entry.last_used_at) >= ACTIVE_BURST_WINDOW;
                    let tier: u8 = if entry.bytes > 0 {
                        if is_stale { 0 } else { 1 }
                    } else {
                        match entry.item.get() {
                            Some(Ok(_)) => {
                                if is_stale {
                                    0
                                } else {
                                    1
                                }
                            }
                            Some(Err(_)) => 2,
                            None => 3,
                        }
                    };
                    (tier, entry.last_used)
                })
                .map(|(&k, _)| k);
            let Some(victim_key) = victim else {
                break;
            };
            self.evict_entry(victim_key, window, cx);
        }
    }
}

impl ImageCache for BoundedImageCache {
    fn load(
        &mut self,
        resource: &Resource,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        BoundedImageCache::load(self, resource, window, cx)
    }
}

/// Weak registry of all live [`BoundedImageCache`] entities (workspace default + transient
/// viewer / GIF picker caches) so transient-failure eviction and non-fetching clipboard lookups
/// reach every active cache without keeping released caches alive.
#[derive(Default)]
struct ActiveImageCaches(Vec<(EntityId, WeakEntity<BoundedImageCache>)>);

impl Global for ActiveImageCaches {}

/// Process-wide workspace-scoped default [`BoundedImageCache`] registered by the main window so
/// animated/extensionless [`super::Picture`] elements and non-fetching poster dimension probes stay
/// within the bounded LRU budget and drop cleanly on workspace switch.
struct DefaultImageCache(Entity<BoundedImageCache>);

impl Global for DefaultImageCache {}

/// Register or replace the workspace-scoped default [`BoundedImageCache`].
pub(crate) fn set_default_image_cache(cache: Entity<BoundedImageCache>, cx: &mut App) {
    cx.set_global(DefaultImageCache(cache));
}

/// Return the registered workspace-scoped default [`BoundedImageCache`], if present.
pub(crate) fn default_image_cache(cx: &App) -> Option<Entity<BoundedImageCache>> {
    cx.try_global::<DefaultImageCache>()
        .map(|global| global.0.clone())
}

/// Evict `resource` from the default [`BoundedImageCache`] and any live transient caches (such as
/// an open [`crate::image_viewer::ImageViewer`]) without triggering a fetch.
pub(crate) fn evict_resource_from_caches(resource: &Resource, cx: &mut App) {
    let mut targets: Vec<Entity<BoundedImageCache>> = Vec::new();
    if let Some(default) = default_image_cache(cx) {
        targets.push(default);
    }
    if cx.has_global::<ActiveImageCaches>() {
        let active = cx.global_mut::<ActiveImageCaches>();
        active.0.retain(|(_, w)| {
            if let Some(entity) = w.upgrade() {
                if !targets.iter().any(|e| e.entity_id() == entity.entity_id()) {
                    targets.push(entity);
                }
                true
            } else {
                false
            }
        });
    }
    for cache in targets {
        cache.update(cx, |c, cx| c.remove(resource, None, cx));
    }
}

/// Non-fetching lookup of an already-decoded [`RenderImage`] across the default
/// [`BoundedImageCache`] and any live transient caches.
pub(crate) fn peek_any_image_cache(resource: &Resource, cx: &App) -> Option<Arc<RenderImage>> {
    if let Some(render) = default_image_cache(cx)
        .and_then(|c| c.read(cx).peek(resource))
        .and_then(Result::ok)
    {
        return Some(render);
    }
    let active = cx.try_global::<ActiveImageCaches>()?;
    for (_, weak) in &active.0 {
        if let Some(cache) = weak.upgrade()
            && let Some(Ok(render)) = cache.read(cx).peek(resource)
        {
            return Some(render);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use super::*;
    use gpui::http_client::http::HeaderValue;
    use gpui::http_client::{Request, Response, Url};
    use gpui::{Context, IntoElement, Render, Styled as _, canvas};

    #[derive(Clone)]
    enum MockOutcome {
        Png(Vec<u8>),
        Gif(Vec<u8>),
        NotFound,
        Pending(async_channel::Receiver<()>),
    }

    struct MockImageHttp {
        routes: HashMap<String, MockOutcome>,
    }

    impl HttpClient for MockImageHttp {
        fn user_agent(&self) -> Option<&HeaderValue> {
            None
        }

        fn proxy(&self) -> Option<&Url> {
            None
        }

        fn send(
            &self,
            request: Request<AsyncBody>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Response<AsyncBody>>> + Send>> {
            let url = request.uri().to_string();
            let outcome = self.routes.get(&url).cloned();
            Box::pin(async move {
                match outcome {
                    Some(MockOutcome::Png(bytes) | MockOutcome::Gif(bytes)) => {
                        Ok(Response::builder()
                            .status(200)
                            .body(AsyncBody::from(bytes))?)
                    }
                    Some(MockOutcome::NotFound) | None => {
                        Err(anyhow::anyhow!("http status 404: not found"))
                    }
                    Some(MockOutcome::Pending(rx)) => {
                        let _ = rx.recv().await;
                        Err(anyhow::anyhow!("pending test load cancelled"))
                    }
                }
            })
        }
    }

    type CacheOp = Box<dyn FnOnce(&mut BoundedImageCache, &mut Window, &mut App)>;

    /// Test view that runs cache operations during GPUI's real `prepaint` phase so
    /// `BoundedImageCache::load_at` exercises `window.current_view()` under real draw invariants.
    struct CacheHarness {
        cache: Entity<BoundedImageCache>,
        pending_op: Rc<RefCell<Option<CacheOp>>>,
    }

    impl Render for CacheHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let cache = self.cache.clone();
            let pending_op = self.pending_op.clone();
            canvas(
                move |_, window, cx| {
                    if let Some(op) = pending_op.borrow_mut().take() {
                        cache.update(cx, |c, cx| op(c, window, cx));
                    }
                },
                |_, (), _, _| {},
            )
            .size_full()
        }
    }

    struct TestCacheDriver<'a> {
        view: Entity<CacheHarness>,
        pending_op: Rc<RefCell<Option<CacheOp>>>,
        vcx: &'a mut gpui::VisualTestContext,
    }

    impl<'a> TestCacheDriver<'a> {
        fn new(cache: Entity<BoundedImageCache>, cx: &'a mut gpui::TestAppContext) -> Self {
            let pending_op: Rc<RefCell<Option<CacheOp>>> = Rc::new(RefCell::new(None));
            let op_slot = pending_op.clone();
            let (view, vcx) = cx.add_window_view(move |_, _| CacheHarness {
                cache,
                pending_op: op_slot,
            });
            Self {
                view,
                pending_op,
                vcx,
            }
        }

        fn in_draw(
            &mut self,
            op: impl FnOnce(&mut BoundedImageCache, &mut Window, &mut App) + 'static,
        ) {
            *self.pending_op.borrow_mut() = Some(Box::new(op));
            let view = self.view.clone();
            self.vcx.update(|window, cx| {
                view.update(cx, |_, cx| cx.notify());
                let _ = window.draw(cx);
            });
            assert!(
                self.pending_op.borrow().is_none(),
                "CacheHarness prepaint op must execute during window.draw"
            );
        }

        fn run_until_parked(&self) {
            self.vcx.run_until_parked();
        }
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let bgra = vec![255u8; (width as usize) * (height as usize) * 4];
        super::super::clipboard::encode_bgra_to_png(width, height, &bgra).expect("encode test png")
    }

    fn solid_rgba_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        // `encode_bgra_to_png` expects BGRA pixels and swizzles them to RGBA when writing PNG.
        let bgra_pixel = [rgba[2], rgba[1], rgba[0], rgba[3]];
        let mut bgra = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for _ in 0..(width as usize) * (height as usize) {
            bgra.extend_from_slice(&bgra_pixel);
        }
        super::super::clipboard::encode_bgra_to_png(width, height, &bgra).expect("encode test png")
    }

    fn animated_gif_bytes(width: u32, height: u32, delays_ms: &[u32]) -> Vec<u8> {
        use image::codecs::gif::GifEncoder;
        let mut out = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut out);
            for (i, &delay_ms) in delays_ms.iter().enumerate() {
                let r = ((i as u8).saturating_mul(80)).saturating_add(20);
                let img = image::RgbaImage::from_pixel(width, height, Rgba([r, 100, 200, 255]));
                let frame = image::Frame::from_parts(
                    img,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(delay_ms, 1),
                );
                encoder.encode_frame(frame).expect("encode test gif frame");
            }
        }
        out
    }

    #[test]
    fn hash_resource_is_deterministic() {
        let a = Resource::Uri(SharedUri::from("https://example.com/a.png"));
        let b = Resource::Uri(SharedUri::from("https://example.com/a.png"));
        let c = Resource::Uri(SharedUri::from("https://example.com/b.png"));
        assert_eq!(hash_resource(&a), hash_resource(&b));
        assert_ne!(hash_resource(&a), hash_resource(&c));
    }

    #[test]
    fn render_image_bytes_accounts_for_bgra_frames() {
        let buf = image::RgbaImage::new(10, 20);
        let frames = vec![image::Frame::new(buf.clone()), image::Frame::new(buf)];
        let img = RenderImage::new(frames);
        assert_eq!(render_image_bytes(&img), 10 * 20 * 4 * 2);
    }

    #[gpui::test]
    fn byte_eviction_preserves_zero_byte_errors_and_in_flight_loads(cx: &mut gpui::TestAppContext) {
        let (pending_tx, pending_rx) = async_channel::bounded::<()>(1);
        let url_404 = "https://example.invalid/missing-404.png";
        let url_loading = "https://example.invalid/in-flight.png";
        let url_a = "https://example.invalid/decoded-a.png";
        let url_b = "https://example.invalid/decoded-b.png";

        let mut routes = HashMap::new();
        routes.insert(url_404.to_owned(), MockOutcome::NotFound);
        routes.insert(url_loading.to_owned(), MockOutcome::Pending(pending_rx));
        routes.insert(url_a.to_owned(), MockOutcome::Png(png_bytes(10, 10)));
        routes.insert(url_b.to_owned(), MockOutcome::Png(png_bytes(10, 10)));

        // Budget fits one 10x10 BGRA image (400 bytes), not two (800 bytes).
        let cache = cx.update(|cx| {
            cx.set_http_client(Arc::new(MockImageHttp { routes }));
            BoundedImageCache::new_for_test(500, 16, cx)
        });
        let mut driver = TestCacheDriver::new(cache, cx);

        let res_404 = Resource::Uri(SharedUri::from(url_404));
        let res_loading = Resource::Uri(SharedUri::from(url_loading));
        let res_a = Resource::Uri(SharedUri::from(url_a));
        let res_b = Resource::Uri(SharedUri::from(url_b));

        let t0 = Instant::now();
        {
            let res_404 = res_404.clone();
            let res_loading = res_loading.clone();
            let res_a = res_a.clone();
            driver.in_draw(move |c, window, cx| {
                // Load 404 and pending first so their `last_used` ticks are strictly older than `a`.
                let _ = c.load_at(&res_404, t0, window, cx);
                let _ = c.load_at(&res_loading, t0, window, cx);
                let _ = c.load_at(&res_a, t0, window, cx);
            });
        }
        driver.run_until_parked();

        {
            let res_a = res_a.clone();
            driver.in_draw(move |c, window, cx| {
                assert!(matches!(c.load_at(&res_a, t0, window, cx), Some(Ok(_))));
                assert_eq!(c.total_bytes(), 400);
            });
        }

        let t1 = t0 + ACTIVE_BURST_WINDOW + Duration::from_millis(20);
        {
            let res_b = res_b.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_b, t1, window, cx);
            });
        }
        driver.run_until_parked();

        driver.in_draw(move |c, window, cx| {
            assert!(matches!(c.load_at(&res_b, t1, window, cx), Some(Ok(_))));
            assert!(
                !c.contains(&res_a),
                "stale decoded image must be evicted to satisfy byte budget"
            );
            assert!(c.contains(&res_b), "newly loaded image must stay cached");
            assert!(
                c.contains(&res_404) && matches!(c.peek(&res_404), Some(Err(_))),
                "0-byte 404 error entry must not be wiped by byte-budget eviction"
            );
            assert!(
                c.contains(&res_loading) && c.peek(&res_loading).is_none(),
                "in-flight Loading entry must not be cancelled by byte-budget eviction"
            );
            assert_eq!(c.total_bytes(), 400);
        });

        drop(pending_tx);
    }

    #[gpui::test]
    fn oversized_image_does_not_thrash_same_burst_siblings_and_evicts_when_stale(
        cx: &mut gpui::TestAppContext,
    ) {
        let url_old = "https://example.invalid/offscreen-old.png";
        let url_sib_a = "https://example.invalid/sibling-a.png";
        let url_sib_b = "https://example.invalid/sibling-b.png";
        let url_huge = "https://example.invalid/oversized.png";
        let url_after = "https://example.invalid/after-scroll.png";

        let mut routes = HashMap::new();
        routes.insert(url_old.to_owned(), MockOutcome::Png(png_bytes(10, 10))); // 400 B
        routes.insert(url_sib_a.to_owned(), MockOutcome::Png(png_bytes(5, 5))); // 100 B
        routes.insert(url_sib_b.to_owned(), MockOutcome::Png(png_bytes(5, 5))); // 100 B
        routes.insert(url_huge.to_owned(), MockOutcome::Png(png_bytes(20, 20))); // 1600 B (> 2x 500 B)
        routes.insert(url_after.to_owned(), MockOutcome::Png(png_bytes(5, 5))); // 100 B

        let cache = cx.update(|cx| {
            cx.set_http_client(Arc::new(MockImageHttp { routes }));
            BoundedImageCache::new_for_test(500, 16, cx)
        });
        let mut driver = TestCacheDriver::new(cache, cx);

        let res_old = Resource::Uri(SharedUri::from(url_old));
        let res_sib_a = Resource::Uri(SharedUri::from(url_sib_a));
        let res_sib_b = Resource::Uri(SharedUri::from(url_sib_b));
        let res_huge = Resource::Uri(SharedUri::from(url_huge));
        let res_after = Resource::Uri(SharedUri::from(url_after));

        let t0 = Instant::now();
        {
            let res_old = res_old.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_old, t0, window, cx);
            });
        }
        driver.run_until_parked();
        {
            let res_old = res_old.clone();
            driver.in_draw(move |c, window, cx| {
                assert!(matches!(c.load_at(&res_old, t0, window, cx), Some(Ok(_))));
            });
        }

        // Next viewport burst: two sibling avatars + one oversized image (> max_bytes).
        let t1 = t0 + ACTIVE_BURST_WINDOW + Duration::from_millis(20);
        {
            let res_sib_a = res_sib_a.clone();
            let res_sib_b = res_sib_b.clone();
            let res_huge = res_huge.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_sib_a, t1, window, cx);
                let _ = c.load_at(&res_sib_b, t1 + Duration::from_millis(1), window, cx);
                let _ = c.load_at(&res_huge, t1 + Duration::from_millis(2), window, cx);
            });
        }
        driver.run_until_parked();

        {
            let res_old = res_old.clone();
            let res_sib_a = res_sib_a.clone();
            let res_sib_b = res_sib_b.clone();
            let res_huge = res_huge.clone();
            driver.in_draw(move |c, window, cx| {
                assert!(matches!(c.load_at(&res_sib_a, t1, window, cx), Some(Ok(_))));
                assert!(matches!(
                    c.load_at(&res_sib_b, t1 + Duration::from_millis(1), window, cx),
                    Some(Ok(_))
                ));
                assert!(matches!(
                    c.load_at(&res_huge, t1 + Duration::from_millis(2), window, cx),
                    Some(Ok(_))
                ));
                assert!(
                    !c.contains(&res_old),
                    "stale offscreen image should still be evicted when oversized image loads"
                );
                assert!(
                    c.contains(&res_sib_a) && c.contains(&res_sib_b) && c.contains(&res_huge),
                    "same-burst siblings must not be evicted by an oversized image"
                );

                // Re-touching a sibling in the same frame burst must not evict the oversized entry either.
                assert!(matches!(
                    c.load_at(&res_sib_a, t1 + Duration::from_millis(3), window, cx),
                    Some(Ok(_))
                ));
                assert!(
                    c.contains(&res_sib_a) && c.contains(&res_sib_b) && c.contains(&res_huge),
                    "touching a sibling within the same burst must not thrash the oversized image"
                );
            });
        }

        // Once the user scrolls away (> ACTIVE_BURST_WINDOW later), the oversized entry ages out
        // and is reclaimed cleanly on the next load.
        let t2 = t1 + ACTIVE_BURST_WINDOW + Duration::from_millis(20);
        {
            let res_after = res_after.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_after, t2, window, cx);
            });
        }
        driver.run_until_parked();
        driver.in_draw(move |c, window, cx| {
            assert!(matches!(c.load_at(&res_after, t2, window, cx), Some(Ok(_))));
            assert!(
                !c.contains(&res_huge),
                "oversized image must be evicted once it ages out of the active burst window"
            );
            assert!(c.contains(&res_after));
            assert!(c.total_bytes() <= 500);
        });
    }

    #[gpui::test]
    fn byte_and_count_budgets_evict_settled_images_before_errors_and_loading(
        cx: &mut gpui::TestAppContext,
    ) {
        let (pending_tx, pending_rx) = async_channel::bounded::<()>(1);
        let url_err1 = "https://example.invalid/count-err1.png";
        let url_err2 = "https://example.invalid/count-err2.png";
        let url_err3 = "https://example.invalid/count-err3.png";
        let url_loading = "https://example.invalid/count-loading.png";
        let url_ok1 = "https://example.invalid/count-ok1.png";
        let url_ok2 = "https://example.invalid/count-ok2.png";

        let mut routes = HashMap::new();
        routes.insert(url_err1.to_owned(), MockOutcome::NotFound);
        routes.insert(url_err2.to_owned(), MockOutcome::NotFound);
        routes.insert(url_err3.to_owned(), MockOutcome::NotFound);
        routes.insert(url_loading.to_owned(), MockOutcome::Pending(pending_rx));
        routes.insert(url_ok1.to_owned(), MockOutcome::Png(png_bytes(4, 4))); // 64 B
        routes.insert(url_ok2.to_owned(), MockOutcome::Png(png_bytes(4, 4))); // 64 B

        // Generous byte budget, strict count cap of 3 entries.
        let cache = cx.update(|cx| {
            cx.set_http_client(Arc::new(MockImageHttp { routes }));
            BoundedImageCache::new_for_test(100_000, 3, cx)
        });
        let mut driver = TestCacheDriver::new(cache, cx);

        let res_err1 = Resource::Uri(SharedUri::from(url_err1));
        let res_err2 = Resource::Uri(SharedUri::from(url_err2));
        let res_err3 = Resource::Uri(SharedUri::from(url_err3));
        let res_loading = Resource::Uri(SharedUri::from(url_loading));
        let res_ok1 = Resource::Uri(SharedUri::from(url_ok1));
        let res_ok2 = Resource::Uri(SharedUri::from(url_ok2));

        let t0 = Instant::now();
        {
            let res_err1 = res_err1.clone();
            let res_loading = res_loading.clone();
            let res_ok1 = res_ok1.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_err1, t0, window, cx);
                let _ = c.load_at(&res_loading, t0, window, cx);
                let _ = c.load_at(&res_ok1, t0, window, cx);
            });
        }
        driver.run_until_parked();
        {
            let res_ok1 = res_ok1.clone();
            driver.in_draw(move |c, window, cx| {
                assert!(matches!(c.load_at(&res_ok1, t0, window, cx), Some(Ok(_))));
                assert_eq!(c.len(), 3);
            });
        }

        // 4th entry exceeds max_entries = 3: count eviction must prefer settled `Ok` (`ok1`)
        // over older `Err` (`err1`) and in-flight `Loading` (`loading`).
        let t1 = t0 + ACTIVE_BURST_WINDOW + Duration::from_millis(20);
        {
            let res_ok2 = res_ok2.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_ok2, t1, window, cx);
            });
        }
        driver.run_until_parked();
        {
            let res_ok1 = res_ok1.clone();
            let res_err1 = res_err1.clone();
            let res_loading = res_loading.clone();
            let res_ok2 = res_ok2.clone();
            driver.in_draw(move |c, window, cx| {
                assert!(matches!(c.load_at(&res_ok2, t1, window, cx), Some(Ok(_))));
                assert_eq!(c.len(), 3);
                assert!(
                    !c.contains(&res_ok1),
                    "count eviction must evict settled Ok entry before Err or Loading"
                );
                assert!(c.contains(&res_err1));
                assert!(c.contains(&res_loading));
                assert!(c.contains(&res_ok2));
            });
        }

        // Adding another error evicts `ok2` first (settled Ok), and once only errors + loading
        // remain, adding a further entry still caps `len() <= 3` without cancelling `loading`.
        let t2 = t1 + ACTIVE_BURST_WINDOW + Duration::from_millis(20);
        {
            let res_err2 = res_err2.clone();
            driver.in_draw(move |c, window, cx| {
                let _ = c.load_at(&res_err2, t2, window, cx);
            });
        }
        driver.run_until_parked();
        driver.in_draw(move |c, window, cx| {
            assert_eq!(c.len(), 3);
            assert!(!c.contains(&res_ok2));
            assert!(c.contains(&res_err1));
            assert!(c.contains(&res_err2));
            assert!(c.contains(&res_loading));
            assert_eq!(c.total_bytes(), 0);

            // With only errors + loading left, adding a third error evicts oldest Err (`err1`)
            // while still preserving the in-flight `Loading` entry.
            let _ = c.load_at(&res_err3, t2 + Duration::from_millis(1), window, cx);
            assert_eq!(c.len(), 3);
            assert!(!c.contains(&res_err1));
            assert!(c.contains(&res_err2));
            assert!(c.contains(&res_err3));
            assert!(c.contains(&res_loading));
            c.clear(Some(window), cx);
        });

        drop(pending_tx);
    }

    #[test]
    fn decode_downscales_oversized_png_and_preserves_bgra_swizzle() {
        let bytes = solid_rgba_png(2400, 1600, [10, 120, 230, 255]);
        let img = decode_image_bytes(&bytes, Some(DEFAULT_MAX_DECODE_DIM), None)
            .expect("decode oversized png");
        let sz = img.size(0);
        assert_eq!(i32::from(sz.width), 1280);
        assert_eq!(i32::from(sz.height), 853);
        assert_eq!(img.frame_count(), 1);
        let pixels = img.as_bytes(0).expect("decoded frame bytes");
        assert_eq!(&pixels[..4], &[230, 120, 10, 255]);
    }

    #[test]
    fn decode_does_not_upscale_small_png() {
        let bytes = solid_rgba_png(400, 300, [50, 150, 200, 255]);
        let img = decode_image_bytes(&bytes, Some(DEFAULT_MAX_DECODE_DIM), None)
            .expect("decode small png");
        let sz = img.size(0);
        assert_eq!(i32::from(sz.width), 400);
        assert_eq!(i32::from(sz.height), 300);
        let pixels = img.as_bytes(0).expect("decoded frame bytes");
        assert_eq!(&pixels[..4], &[200, 150, 50, 255]);
    }

    #[test]
    fn decode_unscaled_preserves_full_resolution() {
        let bytes = solid_rgba_png(2400, 1600, [10, 120, 230, 255]);
        let img = decode_image_bytes(&bytes, None, None).expect("decode full-res png");
        let sz = img.size(0);
        assert_eq!(i32::from(sz.width), 2400);
        assert_eq!(i32::from(sz.height), 1600);
    }

    #[test]
    fn decode_preserves_animated_gif_frames_and_delays_unresized() {
        let delays_ms = [100, 250, 400];
        let bytes = animated_gif_bytes(64, 48, &delays_ms);
        // Even with a smaller `max_decode_dim`, animated GIFs stay unresized with all frames intact.
        let img = decode_image_bytes(&bytes, Some(32), None).expect("decode animated gif");
        assert_eq!(img.frame_count(), delays_ms.len());
        for (i, &expected_ms) in delays_ms.iter().enumerate() {
            let sz = img.size(i);
            assert_eq!(i32::from(sz.width), 64);
            assert_eq!(i32::from(sz.height), 48);
            assert_eq!(
                img.delay(i),
                image::Delay::from_numer_denom_ms(expected_ms, 1)
            );
        }
    }

    #[gpui::test]
    fn bounded_cache_downscales_remote_png_while_unscaled_preserves_full_resolution(
        cx: &mut gpui::TestAppContext,
    ) {
        let url_large = "https://example.invalid/og-2400x1600.png";
        let url_small = "https://example.invalid/thumb-400x300.png";
        let url_gif = "https://example.invalid/animated.gif";

        let mut routes = HashMap::new();
        routes.insert(
            url_large.to_owned(),
            MockOutcome::Png(solid_rgba_png(2400, 1600, [10, 120, 230, 255])),
        );
        routes.insert(
            url_small.to_owned(),
            MockOutcome::Png(solid_rgba_png(400, 300, [50, 150, 200, 255])),
        );
        routes.insert(
            url_gif.to_owned(),
            MockOutcome::Gif(animated_gif_bytes(64, 48, &[100, 250])),
        );

        let scaled_cache = cx.update(|cx| {
            cx.set_http_client(Arc::new(MockImageHttp { routes }));
            BoundedImageCache::new(DEFAULT_MEDIA_IMAGE_CACHE_BYTES, cx)
        });
        let unscaled_cache =
            cx.update(|cx| BoundedImageCache::new_unscaled(DEFAULT_MEDIA_IMAGE_CACHE_BYTES, cx));

        let res_large = Resource::Uri(SharedUri::from(url_large));
        let res_small = Resource::Uri(SharedUri::from(url_small));
        let res_gif = Resource::Uri(SharedUri::from(url_gif));

        {
            let mut driver = TestCacheDriver::new(scaled_cache, cx);
            let t0 = Instant::now();
            {
                let res_large = res_large.clone();
                let res_small = res_small.clone();
                let res_gif = res_gif.clone();
                driver.in_draw(move |c, window, cx| {
                    let _ = c.load_at(&res_large, t0, window, cx);
                    let _ = c.load_at(&res_small, t0, window, cx);
                    let _ = c.load_at(&res_gif, t0, window, cx);
                });
            }
            driver.run_until_parked();
            {
                let res_large = res_large.clone();
                let res_small = res_small.clone();
                let res_gif = res_gif.clone();
                driver.in_draw(move |c, window, cx| {
                    let large = c
                        .load_at(&res_large, t0, window, cx)
                        .expect("large settled")
                        .expect("large decoded");
                    assert_eq!(i32::from(large.size(0).width), 1280);
                    assert_eq!(i32::from(large.size(0).height), 853);
                    assert_eq!(
                        &large.as_bytes(0).expect("large bytes")[..4],
                        &[230, 120, 10, 255]
                    );

                    let small = c
                        .load_at(&res_small, t0, window, cx)
                        .expect("small settled")
                        .expect("small decoded");
                    assert_eq!(i32::from(small.size(0).width), 400);
                    assert_eq!(i32::from(small.size(0).height), 300);

                    let gif = c
                        .load_at(&res_gif, t0, window, cx)
                        .expect("gif settled")
                        .expect("gif decoded");
                    assert_eq!(gif.frame_count(), 2);
                    assert_eq!(i32::from(gif.size(0).width), 64);
                    assert_eq!(i32::from(gif.size(0).height), 48);
                    assert_eq!(gif.delay(0), image::Delay::from_numer_denom_ms(100, 1));
                    assert_eq!(gif.delay(1), image::Delay::from_numer_denom_ms(250, 1));

                    let expected_bytes = render_image_bytes(&large)
                        + render_image_bytes(&small)
                        + render_image_bytes(&gif);
                    assert_eq!(c.total_bytes(), expected_bytes);
                    c.clear(Some(window), cx);
                });
            }
        }

        {
            let mut driver = TestCacheDriver::new(unscaled_cache, cx);
            let t0 = Instant::now();
            {
                let res_large = res_large.clone();
                driver.in_draw(move |c, window, cx| {
                    let _ = c.load_at(&res_large, t0, window, cx);
                });
            }
            driver.run_until_parked();
            driver.in_draw(move |c, window, cx| {
                let full = c
                    .load_at(&res_large, t0, window, cx)
                    .expect("unscaled large settled")
                    .expect("unscaled large decoded");
                assert_eq!(i32::from(full.size(0).width), 2400);
                assert_eq!(i32::from(full.size(0).height), 1600);
                assert_eq!(c.total_bytes(), 2400 * 1600 * 4);
                c.clear(Some(window), cx);
            });
        }
    }
}
