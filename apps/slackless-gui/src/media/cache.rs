//! Byte-budgeted LRU [`gpui_kit::gpui::ImageCache`] for remote and local images.
//!
//! GPUI's default global `App::loading_assets` cache never evicts decoded `RenderImage` bitmaps or
//! Metal GPU sprite-atlas tiles. Wrapping scroll panes and viewers in a [`BoundedImageCache`]
//! caps decoded BGRA memory, calls `cx.drop_image(...)` when evicting least-recently-used entries,
//! and provides non-fetching eviction/removal (unlike `window.get_asset`, which starts a new HTTP
//! download for any unloaded URL).

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;

use gpui_kit::gpui::{
    App, AppContext as _, Entity, EntityId, Global, ImageCache, ImageCacheError, ImageCacheItem,
    RenderImage, Resource, WeakEntity, Window,
};

/// Default decoded BGRA byte budget for transcript/media panes (128 MiB).
pub const DEFAULT_MEDIA_IMAGE_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Default decoded BGRA byte budget for transient viewers / GIF pickers (48 MiB).
pub const TRANSIENT_IMAGE_CACHE_BYTES: usize = 48 * 1024 * 1024;
/// Maximum tracked entries even if images are tiny (avatars/custom emoji) or still loading.
const MAX_ENTRIES: usize = 1024;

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
    item: ImageCacheItem,
    bytes: usize,
    last_used: u64,
}

/// Byte-budgeted LRU implementation of [`ImageCache`] that releases evicted Metal textures.
pub struct BoundedImageCache {
    entries: HashMap<u64, CacheEntry>,
    max_bytes: usize,
    max_entries: usize,
    total_bytes: usize,
    clock: u64,
}

impl BoundedImageCache {
    pub fn new(max_bytes: usize, cx: &mut App) -> Entity<Self> {
        let entity = cx.new(|_| Self {
            entries: HashMap::new(),
            max_bytes,
            max_entries: MAX_ENTRIES,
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
        let key = hash_resource(resource);
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;

        let entry = self.entries.entry(key).or_insert_with(|| CacheEntry {
            item: ImageCacheItem::new(resource, cx),
            bytes: 0,
            last_used: tick,
        });
        entry.last_used = tick;
        let result = entry.item.use_image(window);
        if entry.bytes == 0
            && let Some(Ok(ref image)) = result
        {
            let bytes = render_image_bytes(image);
            entry.bytes = bytes;
            self.total_bytes = self.total_bytes.saturating_add(bytes);
        }
        self.evict_if_needed(key, window, cx);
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

    fn evict_if_needed(&mut self, keep_key: u64, window: &mut Window, cx: &mut App) {
        while (self.total_bytes > self.max_bytes || self.entries.len() > self.max_entries)
            && self.entries.len() > 1
        {
            // Find the least recently used entry other than the one currently being painted.
            let victim = self
                .entries
                .iter()
                .filter(|&(&k, _)| k != keep_key)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(&k, _)| k);
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(entry) = self.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                if let Some(Ok(image)) = entry.item.get() {
                    cx.drop_image(image, Some(window));
                }
            }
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
    use super::*;
    use gpui_kit::gpui::SharedUri;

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
}
