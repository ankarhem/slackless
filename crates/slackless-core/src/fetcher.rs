//! Image downloads for front-ends (profile photos, emoji, workspace icons, file thumbnails), run
//! on the core's tokio runtime so a front-end on another executor (GPUI's) shares the core's
//! HTTP stack. Includes a bounded in-memory LRU byte cache so repeated avatar/emoji loads stay
//! instant without unbounded RAM growth.

use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use hashlink::LruCache;
use tokio::runtime::Handle;

use crate::api::{AssetClient, MAX_FILE_BYTES, SlackApi};
use crate::types::time::now_epoch_secs;

/// Default prefix for Slack's primary file host; combined with [`is_private_slack_file_url`]
/// (which also covers `https://files-origin.slack.com/...` and workspace `/files-pri/` +
/// `/files-tmb/` URLs), these need the session cookie and are kept in memory only (never written
/// to the public asset disk cache).
const SLACK_FILES: &str = "https://files.slack.com/";

/// Whether `raw` is a private Slack-hosted file or thumbnail URL that requires the session cookie
/// and must never touch the public asset disk cache:
/// - `https://files.slack.com/...` or `https://files-origin.slack.com/...`
/// - `https://<workspace>.slack.com/files-pri/...` or `/files-tmb/...` (on any trusted HTTPS
///   `slack.com` / `*.slack.com` host, matching `SlackApi::is_trusted_file_url`).
fn is_private_slack_file_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.starts_with('.') || !crate::types::net::is_trusted_slack_host(host) {
        return false;
    }
    if host.eq_ignore_ascii_case("files.slack.com")
        || host.eq_ignore_ascii_case("files-origin.slack.com")
    {
        return true;
    }
    let path = parsed.path();
    path.starts_with("/files-pri/")
        || path == "/files-pri"
        || path.starts_with("/files-tmb/")
        || path == "/files-tmb"
}
/// Maximum total bytes kept in the in-memory asset cache (12 MiB).
const MAX_CACHE_BYTES: usize = 12 * 1024 * 1024;
/// Maximum number of cached URLs in the in-memory asset cache.
const MAX_CACHE_ENTRIES: usize = 384;
/// Skip caching single assets larger than 4 MiB so large file downloads never evict avatars.
const MAX_SINGLE_ENTRY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum total size of the persistent disk cache for public avatars and custom emoji (128 MiB).
const MAX_DISK_CACHE_BYTES: u64 = 128 * 1024 * 1024;
/// Minimum interval (seconds) between periodic disk-cache prune sweeps.
const PRUNE_INTERVAL_SECS: i64 = 30 * 60;
/// Trigger a disk-cache prune check every N disk writes even inside the time window.
const PRUNE_EVERY_WRITES: u64 = 128;
/// Downloads (with their disk-cache reads) in flight at once; a burst of image loads (the emoji
/// picker, an image-heavy channel) queues behind these rather than opening a socket and a file
/// per image until the process runs out of file descriptors.
const MAX_CONCURRENT_FETCHES: usize = 16;
/// Disk-cache writes in flight at once; a write past this is skipped, since the cache only saves
/// a later re-download.
const MAX_CONCURRENT_DISK_WRITES: usize = 8;
/// Disk-cache reads in flight at once. They take no download slot: an image already on disk
/// never waits behind downloads stuck on a network that hangs instead of failing.
const MAX_CONCURRENT_DISK_READS: usize = 16;

/// Stable 128-bit FNV-1a hex filename for caching a public asset URL on disk without extra deps.
fn cache_key(url: &str) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in url.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0100_0000_01b3);
        h2 ^= u64::from(b);
    }
    format!("{h1:016x}{h2:016x}.bin")
}

/// Platform cache directory for persistent public media assets (avatars, workspace icons, emoji).
pub fn disk_cache_dir() -> Option<PathBuf> {
    crate::paths::app_cache_dir().map(|dir| dir.join("media"))
}

fn read_disk_cache(dir: &Path, url: &str) -> Option<Vec<u8>> {
    std::fs::read(dir.join(cache_key(url))).ok()
}

/// Whether `bytes` are an image the GUI can draw, by magic number or SVG markup. A public asset
/// URL can answer with something else (an HTML challenge or error page); caching that would keep
/// the image broken for good, retries included.
fn looks_like_image(bytes: &[u8]) -> bool {
    const MAGIC: [&[u8]; 5] = [
        b"\x89PNG",
        b"\xFF\xD8\xFF",
        b"GIF8",
        b"\0\0\x01\0",
        b"\0\0\x02\0",
    ];
    if MAGIC.iter().any(|magic| bytes.starts_with(magic))
        || (bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP")
    {
        return true;
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    (head.starts_with("<svg") || head.starts_with("<?xml") || head.starts_with("<!--"))
        && head.contains("<svg")
        && !head.contains("<html")
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_PRUNED_SECS: AtomicI64 = AtomicI64::new(0);
static WRITES_SINCE_PRUNE: AtomicU64 = AtomicU64::new(0);

fn should_prune_now(now: i64) -> bool {
    let prev = LAST_PRUNED_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) >= PRUNE_INTERVAL_SECS {
        return LAST_PRUNED_SECS
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
    }
    let writes = WRITES_SINCE_PRUNE.fetch_add(1, Ordering::Relaxed) + 1;
    if writes >= PRUNE_EVERY_WRITES {
        WRITES_SINCE_PRUNE.store(0, Ordering::Relaxed);
        LAST_PRUNED_SECS.store(now, Ordering::Relaxed);
        return true;
    }
    false
}

fn write_disk_cache(dir: &Path, url: &str, bytes: &[u8]) {
    if let Err(err) = std::fs::create_dir_all(dir) {
        tracing::warn!(dir = %dir.display(), %err, "failed to create media cache directory");
        return;
    }
    let key = cache_key(url);
    let final_path = dir.join(&key);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!("{key}.tmp.{}.{seq}", std::process::id()));
    if let Err(err) = std::fs::write(&tmp_path, bytes) {
        tracing::warn!(path = %tmp_path.display(), %err, "failed to write temp media cache file");
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        tracing::warn!(
            from = %tmp_path.display(),
            to = %final_path.display(),
            %err,
            "failed to rename media cache temp file; removing temp file"
        );
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    if should_prune_now(now_epoch_secs()) {
        prune_disk_cache_if_needed(dir, MAX_DISK_CACHE_BYTES);
    }
}

fn prune_disk_cache_if_needed(dir: &Path, cap: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let len = meta.len();
        total = total.saturating_add(len);
        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        files.push((entry.path(), len, modified));
    }
    if total <= cap {
        return;
    }
    files.sort_by_key(|(_, _, modified)| *modified);
    for (path, len, _) in files {
        if total <= cap {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Fetched bodies, least recently used evicted first once `max_bytes` in total or the cache's
/// entry capacity is reached. A hit hands out the cached buffer, not a copy.
struct ByteLru {
    entries: LruCache<String, Bytes>,
    total_bytes: usize,
    max_bytes: usize,
}

impl ByteLru {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: LruCache::new(max_entries),
            total_bytes: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: &str) -> Option<Bytes> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, data: Bytes) {
        if data.len() > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        // Evict here rather than in `LruCache::insert`, which drops entries without their size.
        while self.total_bytes + data.len() > self.max_bytes
            || self.entries.len() >= self.entries.capacity()
        {
            let Some((_, evicted)) = self.entries.remove_lru() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.len());
        }
        self.total_bytes += data.len();
        self.entries.insert(key, data);
    }
}

type InFlightMap = HashMap<String, tokio::sync::broadcast::Sender<Result<Bytes, String>>>;
type FetchFuture = std::pin::Pin<Box<dyn Future<Output = Result<Bytes, String>> + Send + 'static>>;

/// Cheap to clone; hand one to whatever loads remote images.
#[derive(Clone)]
pub struct Fetcher {
    runtime: Handle,
    assets: AssetClient,
    /// The signed-in client, for Slack-hosted files (`None` when it could not be built).
    files: Option<SlackApi>,
    /// Bounded LRU cache of fetched asset bytes shared across clones.
    cache: Arc<Mutex<ByteLru>>,
    /// Coalesces concurrent misses for the same URL into a single in-flight fetch.
    in_flight: Arc<Mutex<InFlightMap>>,
    /// Persistent on-disk cache directory for public avatars and custom emoji.
    disk_dir: Option<PathBuf>,
    /// URL prefix treated as private authenticated files (never read from or written to `disk_dir`).
    private_prefix: Cow<'static, str>,
    /// Permits for downloads in flight ([`MAX_CONCURRENT_FETCHES`]), shared across clones.
    fetch_slots: Arc<tokio::sync::Semaphore>,
    /// Permits for disk-cache writes in flight ([`MAX_CONCURRENT_DISK_WRITES`]).
    write_slots: Arc<tokio::sync::Semaphore>,
    /// Permits for disk-cache reads in flight ([`MAX_CONCURRENT_DISK_READS`]).
    read_slots: Arc<tokio::sync::Semaphore>,
}

struct InFlightGuard {
    in_flight: Arc<Mutex<InFlightMap>>,
    url: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut flights = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        flights.remove(&self.url);
    }
}

fn shared_asset_client() -> AssetClient {
    static CLIENT: std::sync::OnceLock<AssetClient> = std::sync::OnceLock::new();
    CLIENT.get_or_init(AssetClient::new).clone()
}

impl Fetcher {
    pub(crate) fn new(runtime: Handle, files: Option<SlackApi>) -> Self {
        let disk_dir = disk_cache_dir();
        if let Some(dir) = disk_dir.clone()
            && should_prune_now(now_epoch_secs())
        {
            runtime.spawn_blocking(move || prune_disk_cache_if_needed(&dir, MAX_DISK_CACHE_BYTES));
        }
        Self {
            runtime,
            assets: shared_asset_client(),
            files,
            cache: Arc::new(Mutex::new(ByteLru::new(MAX_CACHE_BYTES, MAX_CACHE_ENTRIES))),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            disk_dir,
            private_prefix: Cow::Borrowed(SLACK_FILES),
            fetch_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES)),
            write_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DISK_WRITES)),
            read_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DISK_READS)),
        }
    }

    #[cfg(test)]
    fn new_for_test(
        runtime: Handle,
        files: Option<SlackApi>,
        disk_dir: Option<PathBuf>,
        private_prefix: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            runtime,
            assets: AssetClient::new(),
            files,
            cache: Arc::new(Mutex::new(ByteLru::new(MAX_CACHE_BYTES, MAX_CACHE_ENTRIES))),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            disk_dir,
            private_prefix: private_prefix.into(),
            fetch_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES)),
            write_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DISK_WRITES)),
            read_slots: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DISK_READS)),
        }
    }

    /// Directory holding the persistent disk cache for public avatars & custom emoji.
    pub fn disk_cache_dir() -> Option<PathBuf> {
        disk_cache_dir()
    }

    /// Returns the authenticated `Cookie` header value when `url` points to a trusted Slack file
    /// host (used by native HLS video playback for private Slack `.m3u8` streams).
    pub fn file_cookie_header(&self, url: &str) -> Option<String> {
        self.files.as_ref()?.file_cookie_header(url)
    }

    fn is_private_file_url(&self, url: &str) -> bool {
        url.starts_with(self.private_prefix.as_ref()) || is_private_slack_file_url(url)
    }

    /// The bytes at `url`. Private Slack-hosted files (`https://files.slack.com/...`,
    /// `https://files-origin.slack.com/...`, and `https://<workspace>.slack.com/files-pri/...` or
    /// `/files-tmb/...`) download through the signed-in client, which sends the session cookie to
    /// trusted Slack hosts only; everything else is a public asset (served from the persistent
    /// disk cache on cold start before hitting the network).
    pub fn get(
        &self,
        url: String,
    ) -> impl Future<Output = Result<Bytes, String>> + Send + 'static + use<> {
        {
            let mut guard = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(hit) = guard.get(&url) {
                return futures::future::Either::Left(async move { Ok(hit) });
            }
        }
        let mut follower_rx = None;
        let mut leader_tx = None;
        {
            let mut flights = self
                .in_flight
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(tx) = flights.get(&url) {
                follower_rx = Some(tx.subscribe());
            } else {
                let (tx, _) = tokio::sync::broadcast::channel(1);
                flights.insert(url.clone(), tx.clone());
                leader_tx = Some(tx);
            }
        }
        if let Some(mut rx) = follower_rx {
            return futures::future::Either::Right(Box::pin(async move {
                match rx.recv().await {
                    Ok(res) => res,
                    Err(_) => Err("in-flight asset fetch cancelled".to_owned()),
                }
            }) as FetchFuture);
        }
        let assets = self.assets.clone();
        let is_private_file = self.is_private_file_url(&url);
        let files = self.files.clone().filter(|_| is_private_file);
        let cache = Arc::clone(&self.cache);
        let guard = InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            url: url.clone(),
        };
        let disk_dir = (!is_private_file).then(|| self.disk_dir.clone()).flatten();
        let fetch_slots = Arc::clone(&self.fetch_slots);
        let write_slots = Arc::clone(&self.write_slots);
        let read_slots = Arc::clone(&self.read_slots);
        let task = self.runtime.spawn(async move {
            let guard = guard;
            let outcome = async {
                if let Some(ref dir) = disk_dir {
                    let dir_r = dir.clone();
                    let url_r = url.clone();
                    let read_slot = read_slots
                        .acquire_owned()
                        .await
                        .map_err(|e| e.to_string())?;
                    let hit = tokio::task::spawn_blocking(move || {
                        let hit = read_disk_cache(&dir_r, &url_r);
                        if hit.as_deref().is_some_and(|bytes| !looks_like_image(bytes)) {
                            let _ = std::fs::remove_file(dir_r.join(cache_key(&url_r)));
                            return None;
                        }
                        hit
                    })
                    .await;
                    drop(read_slot);
                    if let Ok(Some(bytes)) = hit {
                        let bytes = Bytes::from(bytes);
                        if bytes.len() <= MAX_SINGLE_ENTRY_BYTES {
                            cache
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .insert(url.clone(), bytes.clone());
                        }
                        return Ok(bytes);
                    }
                }
                let _slot = fetch_slots
                    .acquire_owned()
                    .await
                    .map_err(|e| e.to_string())?;
                // Retry once on transient transport errors (e.g. stale pooled HTTP/2 sockets right
                // after macOS sleep/wake or a brief network handoff); never retry 4xx/5xx status
                // codes or URL/size errors.
                let result = match files {
                    Some(api) => match api.download_file(&url).await {
                        Err(crate::api::ApiError::Http(_)) => {
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            api.download_file(&url).await
                        }
                        other => other,
                    }
                    .map_err(|e| e.to_string()),
                    None => match assets.get(&url).await {
                        Err(crate::api::ApiError::Http(_)) => {
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            assets.get(&url).await
                        }
                        other => other,
                    }
                    .map(Bytes::from)
                    .map_err(|e| e.to_string()),
                };
                if let Ok(ref bytes) = result
                    && bytes.len() <= MAX_SINGLE_ENTRY_BYTES
                    && (is_private_file || looks_like_image(bytes))
                {
                    cache
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(url.clone(), bytes.clone());
                    if let Some(dir) = disk_dir
                        && let Ok(write_slot) = Arc::clone(&write_slots).try_acquire_owned()
                    {
                        let data = bytes.clone();
                        let url_w = url.clone();
                        // Persist asynchronously so disk I/O never stalls the image decode path.
                        tokio::task::spawn_blocking(move || {
                            write_disk_cache(&dir, &url_w, &data);
                            drop(write_slot);
                        });
                    }
                }
                result
            }
            .await;
            drop(guard);
            // Followers subscribe only while the URL is in flight, so after `drop(guard)` the
            // receiver count can only fall: with nobody waiting, skip the clone entirely. A
            // follower giving up in between only makes `send` report that nobody listened.
            if let Some(tx) = leader_tx
                && tx.receiver_count() > 0
            {
                let _ = tx.send(outcome.clone());
            }
            outcome
        });
        futures::future::Either::Right(Box::pin(
            async move { task.await.map_err(|e| e.to_string())? },
        ) as FetchFuture)
    }

    /// Streams the file at `url` into `dest` without holding it in memory and resolves to its
    /// length. URLs route as in [`Fetcher::get`], bypassing the caches; the file arrives through
    /// a `.part` file renamed into place, so `dest` only ever holds a whole file.
    pub fn download_to_path(
        &self,
        url: String,
        dest: PathBuf,
    ) -> impl Future<Output = Result<u64, String>> + Send + 'static + use<> {
        let assets = self.assets.clone();
        let is_private_file = self.is_private_file_url(&url);
        let files = self.files.clone().filter(|_| is_private_file);
        let task = self.runtime.spawn(async move {
            match files {
                Some(api) => api.download_file_to_path(&url, &dest).await,
                None => {
                    assets
                        .download_to_path(&url, &dest, MAX_FILE_BYTES, |_, _| {})
                        .await
                }
            }
            .map_err(|e| e.to_string())
        });
        async move { task.await.map_err(|e| e.to_string())? }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// A body the fetcher takes for an image: `body` behind the PNG signature.
    fn png(body: &str) -> Vec<u8> {
        [b"\x89PNG\r\n\x1a\n".as_slice(), body.as_bytes()].concat()
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "slackless-fetcher-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    struct TestHttpServer {
        base_url: String,
        hits: Arc<AtomicUsize>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for TestHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Wake accept loop.
            let addr = self.base_url.trim_start_matches("http://");
            let _ = std::net::TcpStream::connect(addr);
        }
    }

    fn spawn_test_server<F>(handler: F) -> TestHttpServer
    where
        F: Fn(&str, &str) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handler = Arc::new(handler);
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let handler = Arc::clone(&handler);
                let hits_req = Arc::clone(&hits_bg);
                std::thread::spawn(move || {
                    let mut stream = stream;
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&buf);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path == "/" && req.is_empty() {
                        return;
                    }
                    hits_req.fetch_add(1, Ordering::SeqCst);
                    let (status, content_type, body) = handler(path, &req);
                    let reason = match status {
                        200 => "OK",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                });
            }
        });
        TestHttpServer {
            base_url: format!("http://{addr}"),
            hits,
            stop,
        }
    }

    #[test]
    fn a_burst_of_image_loads_keeps_to_the_download_limit() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // (requests being served, most ever served at once, released)
        let gate = Arc::new((
            Mutex::new((0usize, 0usize, false)),
            std::sync::Condvar::new(),
        ));
        let server_gate = Arc::clone(&gate);
        let srv = spawn_test_server(move |_, _| {
            let (lock, cv) = &*server_gate;
            let mut state = lock.lock().unwrap();
            state.0 += 1;
            state.1 = state.1.max(state.0);
            cv.notify_all();
            let mut state = cv.wait_while(state, |s| !s.2).unwrap();
            state.0 -= 1;
            (200, "image/png", vec![1, 2, 3])
        });
        let dir = unique_temp_dir("burst");
        let cached_url = format!("{}/cached.png", srv.base_url);
        write_disk_cache(&dir, &cached_url, &png("cached"));
        let fetcher =
            Fetcher::new_for_test(rt.handle().clone(), None, Some(dir.clone()), SLACK_FILES);
        let loads: Vec<_> = (0..64)
            .map(|i| rt.spawn(fetcher.get(format!("{}/img{i}.png", srv.base_url))))
            .collect();
        {
            let (lock, cv) = &*gate;
            let (state, _) = cv
                .wait_timeout_while(
                    lock.lock().unwrap(),
                    std::time::Duration::from_secs(10),
                    |s| s.0 < MAX_CONCURRENT_FETCHES,
                )
                .unwrap();
            assert_eq!(state.0, MAX_CONCURRENT_FETCHES, "downloads in flight");
            assert_eq!(
                fetcher.fetch_slots.available_permits(),
                0,
                "the other loads wait for a download slot"
            );
        }
        // An image already on disk does not queue behind the stuck downloads.
        let cached = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), fetcher.get(cached_url)).await
        });
        assert_eq!(
            cached
                .expect("a cached image waits for no download")
                .unwrap(),
            png("cached")
        );
        {
            let (lock, cv) = &*gate;
            lock.lock().unwrap().2 = true;
            cv.notify_all();
        }
        for load in loads {
            assert_eq!(rt.block_on(load).unwrap().unwrap(), vec![1u8, 2, 3]);
        }
        assert_eq!(gate.0.lock().unwrap().1, MAX_CONCURRENT_FETCHES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn byte_lru_evicts_least_recently_used_under_byte_cap() {
        let mut lru = ByteLru::new(10, 4);
        lru.insert("a".into(), vec![1; 4].into());
        lru.insert("b".into(), vec![2; 4].into());
        // Touch "a" so "b" becomes least recently used.
        assert_eq!(lru.get("a"), Some(vec![1; 4].into()));
        lru.insert("c".into(), vec![3; 4].into());
        assert_eq!(lru.get("b"), None);
        assert_eq!(lru.get("a"), Some(vec![1; 4].into()));
        assert_eq!(lru.get("c"), Some(vec![3; 4].into()));
        assert_eq!(lru.total_bytes, 8);
    }

    #[test]
    fn byte_lru_entry_count_eviction_oversize_skip_and_overwrite_accounting() {
        // Entry-count eviction even when total bytes are well under max_bytes.
        let mut lru = ByteLru::new(1024, 2);
        lru.insert("a".into(), vec![1; 3].into());
        lru.insert("b".into(), vec![2; 4].into());
        lru.insert("c".into(), vec![3; 5].into());
        assert_eq!(lru.entries.len(), 2);
        assert_eq!(lru.get("a"), None);
        assert_eq!(lru.get("b"), Some(vec![2; 4].into()));
        assert_eq!(lru.get("c"), Some(vec![3; 5].into()));
        assert_eq!(lru.total_bytes, 9);

        // Oversize entry (> max_bytes) is skipped without evicting existing entries.
        let mut small = ByteLru::new(10, 4);
        small.insert("keep".into(), vec![9; 4].into());
        small.insert("too_big".into(), vec![7; 11].into());
        assert_eq!(small.get("too_big"), None);
        assert_eq!(small.get("keep"), Some(vec![9; 4].into()));
        assert_eq!(small.total_bytes, 4);

        // Overwriting an existing key updates total_bytes cleanly.
        small.insert("keep".into(), vec![8; 7].into());
        assert_eq!(small.total_bytes, 7);
        assert_eq!(small.entries.len(), 1);
        small.insert("keep".into(), vec![6; 2].into());
        assert_eq!(small.total_bytes, 2);
        assert_eq!(small.get("keep"), Some(vec![6; 2].into()));
    }

    #[test]
    fn disk_cache_round_trips_and_prunes_under_cap() {
        let dir = unique_temp_dir("prune");
        let url_a = "https://ca.slack-edge.com/T1-U1-abc-72";
        let url_b = "https://ca.slack-edge.com/T1-U2-def-72";
        write_disk_cache(&dir, url_a, b"avatar-a-bytes");
        assert_eq!(
            read_disk_cache(&dir, url_a).as_deref(),
            Some(b"avatar-a-bytes".as_slice())
        );
        write_disk_cache(&dir, url_b, b"avatar-b-bytes-longer");
        prune_disk_cache_if_needed(&dir, 16);
        let remaining: u64 = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.metadata().ok().map(|m| m.len()))
            .sum();
        assert!(remaining <= 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn private_files_never_read_or_write_disk_cache() {
        let dir = unique_temp_dir("private");
        let saw_cookie = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_cookie_srv = Arc::clone(&saw_cookie);
        let srv = spawn_test_server(move |path, req| {
            if path.starts_with("/private/") {
                if req.to_ascii_lowercase().contains("cookie: d=xoxd-secret") {
                    saw_cookie_srv.store(true, Ordering::SeqCst);
                }
                (
                    200,
                    "application/octet-stream",
                    b"private-live-bytes".to_vec(),
                )
            } else {
                (200, "image/png", png("public-avatar-bytes"))
            }
        });

        let api = SlackApi::new(&srv.base_url, "xoxc-test", "xoxd-secret").unwrap();
        let private_prefix = format!("{}/private/", srv.base_url);
        let fetcher = Fetcher::new_for_test(
            Handle::current(),
            Some(api.clone()),
            Some(dir.clone()),
            private_prefix.clone(),
        );

        // Pre-seed disk cache for a private URL: Fetcher must NEVER read it!
        let private_url_seeded = format!("{private_prefix}seeded.png");
        write_disk_cache(&dir, &private_url_seeded, b"stale-disk-data");
        let got = fetcher.get(private_url_seeded.clone()).await.unwrap();
        assert_eq!(got, &b"private-live-bytes"[..]);
        assert!(
            saw_cookie.load(Ordering::SeqCst),
            "private file download must go through signed-in SlackApi"
        );
        // Disk cache must remain untouched (still stale bytes, not overwritten).
        assert_eq!(
            read_disk_cache(&dir, &private_url_seeded).as_deref(),
            Some(b"stale-disk-data".as_slice())
        );

        // Unseeded private URL must NEVER be written to disk cache.
        let private_url_fresh = format!("{private_prefix}fresh.png");
        let got2 = fetcher.get(private_url_fresh.clone()).await.unwrap();
        assert_eq!(got2, &b"private-live-bytes"[..]);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(read_disk_cache(&dir, &private_url_fresh), None);

        // Public URL DOES write to disk cache and serves cold-start hits without network.
        let public_url = format!("{}/public/avatar.png", srv.base_url);
        let got_pub = fetcher.get(public_url.clone()).await.unwrap();
        assert_eq!(got_pub, png("public-avatar-bytes"));
        // Wait for async spawn_blocking disk write.
        for _ in 0..20 {
            if read_disk_cache(&dir, &public_url).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            read_disk_cache(&dir, &public_url).as_deref(),
            Some(png("public-avatar-bytes").as_slice())
        );

        let hits_before = srv.hits.load(Ordering::SeqCst);
        let cold_fetcher = Fetcher::new_for_test(
            Handle::current(),
            Some(api),
            Some(dir.clone()),
            private_prefix,
        );
        let from_disk = cold_fetcher.get(public_url).await.unwrap();
        assert_eq!(from_disk, png("public-avatar-bytes"));
        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            hits_before,
            "public cold start hit disk cache without network"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_get_coalesces_requests_and_retries_after_error() {
        let dir = unique_temp_dir("coalesce");
        let fail_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_srv = Arc::clone(&fail_flag);
        let srv = spawn_test_server(move |path, _| {
            // Brief delay so concurrent callers subscribe to the leader in-flight entry.
            std::thread::sleep(std::time::Duration::from_millis(60));
            if path == "/flaky" && fail_srv.load(Ordering::SeqCst) {
                (500, "text/plain", b"boom".to_vec())
            } else {
                (200, "image/png", png(&format!("ok:{path}")))
            }
        });

        let fetcher =
            Fetcher::new_for_test(Handle::current(), None, Some(dir.clone()), SLACK_FILES);

        // 1. Concurrent success coalescing: 5 callers -> 1 HTTP request.
        let ok_url = format!("{}/avatar.png", srv.base_url);
        let futs: Vec<_> = (0..5).map(|_| fetcher.get(ok_url.clone())).collect();
        let results = futures::future::join_all(futs).await;
        assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
        // ...and one buffer: followers and later cache hits share the leader's bytes, not copies.
        let cached = fetcher.get(ok_url.clone()).await.unwrap();
        let bodies: Vec<_> = results.into_iter().map(Result::unwrap).collect();
        for body in bodies.iter().chain([&cached]) {
            assert_eq!(&body[..], png("ok:/avatar.png"));
            assert_eq!(body.as_ptr(), cached.as_ptr(), "a copy per caller");
        }

        // 2. Concurrent error coalescing: 4 callers -> 1 HTTP request, all receive Err.
        let err_url = format!("{}/flaky", srv.base_url);
        let err_futs: Vec<_> = (0..4).map(|_| fetcher.get(err_url.clone())).collect();
        let err_results = futures::future::join_all(err_futs).await;
        assert_eq!(srv.hits.load(Ordering::SeqCst), 2);
        for res in err_results {
            assert!(res.is_err());
        }

        // 3. Recovery: after failure, retry is NOT poisoned and succeeds once server recovers.
        fail_flag.store(false, Ordering::SeqCst);
        let recovered = fetcher.get(err_url).await.unwrap();
        assert_eq!(recovered, png("ok:/flaky"));
        assert_eq!(srv.hits.load(Ordering::SeqCst), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_image_bytes_count_as_images() {
        for image in [
            png("x"),
            b"\xFF\xD8\xFF\xE0jpeg".to_vec(),
            b"GIF89a".to_vec(),
            b"RIFF\0\0\0\0WEBPVP8 ".to_vec(),
            b"\0\0\x01\0\x02\0ico".to_vec(),
            b"\xEF\xBB\xBF <svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(),
            b"<?xml version='1.0'?><svg/>".to_vec(),
        ] {
            assert!(looks_like_image(&image), "{image:?}");
        }
        for page in [
            b"<!DOCTYPE html><html><svg/></html>".to_vec(),
            b"<?xml version='1.0'?><html><body><svg/></body></html>".to_vec(),
            b"<html>Just a moment...</html>".to_vec(),
            b"\xFF\xFB\x90\x64mp3".to_vec(),
            Vec::new(),
        ] {
            assert!(!looks_like_image(&page), "{page:?}");
        }
    }

    /// A public image URL answering with a web page (a challenge or error page) is fetched again
    /// on the next load instead of being cached as the image, and a page an earlier build cached is
    /// dropped rather than served.
    #[tokio::test]
    async fn a_web_page_where_an_image_belongs_is_never_cached() {
        let dir = unique_temp_dir("not-image");
        let srv = spawn_test_server(|_, _| {
            (
                200,
                "text/html",
                b"<!DOCTYPE html><html><body>Just a moment...</body></html>".to_vec(),
            )
        });
        let fetcher =
            Fetcher::new_for_test(Handle::current(), None, Some(dir.clone()), SLACK_FILES);
        let url = format!("{}/og-image.png", srv.base_url);
        write_disk_cache(&dir, &url, b"<html>cached by an earlier build</html>");
        for hits in 1..=2 {
            fetcher.get(url.clone()).await.unwrap();
            assert_eq!(srv.hits.load(Ordering::SeqCst), hits);
        }
        assert_eq!(read_disk_cache(&dir, &url), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oversize_asset_returns_bytes_without_caching_in_memory_or_disk() {
        let dir = unique_temp_dir("oversize");
        let big_len = MAX_SINGLE_ENTRY_BYTES + 1;
        let srv =
            spawn_test_server(move |_, _| (200, "application/octet-stream", vec![0xAB; big_len]));

        let fetcher =
            Fetcher::new_for_test(Handle::current(), None, Some(dir.clone()), SLACK_FILES);
        let url = format!("{}/huge.bin", srv.base_url);
        let bytes = fetcher.get(url.clone()).await.unwrap();
        assert_eq!(bytes.len(), big_len);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            fetcher.cache.lock().unwrap().get(&url).is_none(),
            "oversize entry skips memory LRU"
        );
        assert_eq!(
            read_disk_cache(&dir, &url),
            None,
            "oversize entry skips disk cache"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_flight_guard_cleans_up_entry_on_panic() {
        let in_flight: Arc<Mutex<InFlightMap>> = Arc::new(Mutex::new(HashMap::new()));
        let url = "https://ca.slack-edge.com/T1-panic".to_owned();
        let (tx, _rx) = tokio::sync::broadcast::channel(1);
        in_flight.lock().unwrap().insert(url.clone(), tx);

        let map_clone = Arc::clone(&in_flight);
        let url_clone = url.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = InFlightGuard {
                in_flight: map_clone,
                url: url_clone,
            };
            panic!("simulated leader panic");
        }));
        assert!(res.is_err());
        assert!(
            !in_flight.lock().unwrap().contains_key(&url),
            "Drop guard must remove URL from in_flight on panic"
        );
    }

    #[tokio::test]
    async fn download_to_path_streams_public_and_private_urls_atomically_and_reports_errors() {
        let dir = unique_temp_dir("dl-path");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let srv = spawn_test_server(|path, headers| {
            if path == "/public.bin" {
                (200, "application/octet-stream", b"public-payload".to_vec())
            } else if path == "/private.bin" {
                // Private route uses SlackApi::download_file_to_path (sends session Cookie header).
                let has_cookie = headers.to_ascii_lowercase().contains("cookie:")
                    && headers.contains("xoxd-dl-test");
                if has_cookie {
                    (200, "application/octet-stream", b"private-payload".to_vec())
                } else {
                    (401, "text/plain", b"missing auth".to_vec())
                }
            } else {
                (404, "text/plain", b"not found".to_vec())
            }
        });

        let api = SlackApi::new(
            &format!("{}/api/", srv.base_url),
            "xoxc-dl-test",
            "xoxd-dl-test",
        )
        .expect("slack api");
        let private_prefix = format!("{}/private", srv.base_url);
        let fetcher = Fetcher::new_for_test(
            Handle::current(),
            Some(api),
            Some(dir.clone()),
            private_prefix,
        );

        let pub_dest = dir.join("public.bin");
        let pub_len = fetcher
            .download_to_path(format!("{}/public.bin", srv.base_url), pub_dest.clone())
            .await
            .expect("public download");
        assert_eq!(pub_len, b"public-payload".len() as u64);
        assert_eq!(std::fs::read(&pub_dest).unwrap(), b"public-payload");

        let priv_dest = dir.join("private.bin");
        let priv_len = fetcher
            .download_to_path(format!("{}/private.bin", srv.base_url), priv_dest.clone())
            .await
            .expect("private download");
        assert_eq!(priv_len, b"private-payload".len() as u64);
        assert_eq!(std::fs::read(&priv_dest).unwrap(), b"private-payload");

        let err_dest = dir.join("missing.bin");
        assert!(
            fetcher
                .download_to_path(format!("{}/missing.bin", srv.base_url), err_dest.clone())
                .await
                .is_err()
        );
        assert!(
            !err_dest.exists(),
            "failed download must not leave dest file"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_private_slack_file_urls_and_excludes_public_assets() {
        for private in [
            "https://files.slack.com/files-pri/T1-F1/a.png",
            "https://files.slack.com/files-tmb/T1-F1/a_480.png",
            "https://files-origin.slack.com/files-pri/T1-F1/a.png",
            "https://files-origin.slack.com/T1-F1/raw.bin",
            "https://acme.slack.com/files-pri/T1-F1/a.png",
            "https://acme.slack.com/files-tmb/T1-F1/a_720.jpg?t=123",
            "https://acme.enterprise.slack.com/files-pri/T1-F1/doc.pdf",
            "https://slack.com/files-pri/T1-F1/a.png",
        ] {
            assert!(
                is_private_slack_file_url(private),
                "expected private Slack file URL: {private}"
            );
        }

        for public_or_untrusted in [
            "https://ca.slack-edge.com/T1-U1-abc-72",
            "https://a.slack-edge.com/80588/img/avatars/ava_0001-72.png",
            "https://emoji.slack-edge.com/T1/party/123.png",
            "https://acme.slack.com/img/avatar.png",
            "https://acme.slack.com/files-pub/T1-F1/a.png",
            "https://acme.slack.com/files-private/T1-F1/a.png",
            "http://files.slack.com/files-pri/T1-F1/a.png",
            "http://files-origin.slack.com/files-pri/T1-F1/a.png",
            "http://acme.slack.com/files-pri/T1-F1/a.png",
            "https://files.slack.com.evil.example/files-pri/T1-F1/a.png",
            "https://files-origin.slack.com.evil.example/a.png",
            "https://evilslack.com/files-pri/T1-F1/a.png",
            "https://acme.slack.com@evil.example/files-pri/T1-F1/a.png",
            "not-a-url",
        ] {
            assert!(
                !is_private_slack_file_url(public_or_untrusted),
                "expected non-private URL: {public_or_untrusted}"
            );
        }
    }
}
