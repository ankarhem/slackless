//! GPUI [`HttpClient`] backed by [`slackless_core::Fetcher`] so all remote media requests share
//! the core's cookie-authenticated reqwest client and tokio runtime, plus automatic recovery from
//! GPUI's permanent caching of transient image-load failures.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use gpui_kit::gpui::http_client::http::HeaderValue;
use gpui_kit::gpui::http_client::{AsyncBody, HttpClient, Request, Response, Url};
use gpui_kit::gpui::{App, ImageSource, Resource};
use slackless_core::Fetcher;

/// Maximum number of transiently failed image URLs tracked for automatic cache-poison recovery.
const MAX_TRACKED_FAILED_URLS: usize = 256;
/// Automatic delayed retries per URL before waiting for a reconnect/workspace-switch reset.
const MAX_AUTO_RETRIES: u8 = 3;
/// Delay before evicting a transiently failed image URL from GPUI's global asset cache.
const RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Default)]
struct FailedImageTracker {
    /// Failed URL -> number of automatic retry evictions already attempted (`pending` indicates
    /// a fresh failure waiting for the next retry pass).
    entries: HashMap<String, (u8, bool)>,
}

static FAILED_IMAGES: OnceLock<Mutex<FailedImageTracker>> = OnceLock::new();
static RETRY_WAKE: OnceLock<async_channel::Sender<()>> = OnceLock::new();
static WORKSPACE_FETCHERS: OnceLock<Mutex<HashMap<String, (u64, Fetcher)>>> = OnceLock::new();
static NEXT_FETCHER_REG_ID: AtomicU64 = AtomicU64::new(1);

fn tracker() -> &'static Mutex<FailedImageTracker> {
    FAILED_IMAGES.get_or_init(|| Mutex::new(FailedImageTracker::default()))
}

fn workspace_fetchers() -> &'static Mutex<HashMap<String, (u64, Fetcher)>> {
    WORKSPACE_FETCHERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Extracts the owning workspace/enterprise team ID prefix (`T...` or `E...`) from a trusted
/// HTTPS Slack private file or thumbnail URL:
/// - `https://files.slack.com/files-pri/{TEAM}-{FILE}/...`
/// - `https://files.slack.com/files-tmb/{TEAM}-{FILE}-{HASH}/...`
/// - `https://files-origin.slack.com/files-pri/...` (or any trusted `*.slack.com` host)
///
/// Returns `None` for non-HTTPS URLs, non-Slack / spoofed hosts, or malformed paths so session
/// cookies are never routed to untrusted destinations.
pub(crate) fn extract_slack_file_team_id(url: &str) -> Option<&str> {
    let parsed = Url::parse(url).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if host.starts_with('.') || !slackless_core::types::net::is_trusted_slack_host(host) {
        return None;
    }
    let parsed_after_prefix = parsed
        .path()
        .strip_prefix("/files-pri/")
        .or_else(|| parsed.path().strip_prefix("/files-tmb/"))?;
    let parsed_segment = parsed_after_prefix.split('/').next()?;
    let (_, after_scheme) = url.split_once("://")?;
    let path_start = after_scheme.find('/')?;
    let path = after_scheme[path_start..].split(['?', '#']).next()?;
    let after_prefix = path
        .strip_prefix("/files-pri/")
        .or_else(|| path.strip_prefix("/files-tmb/"))?;
    let segment = after_prefix.split('/').next()?;
    if segment != parsed_segment {
        return None;
    }
    let (team_id, rest) = segment.split_once('-')?;
    let first = team_id.as_bytes().first().copied()?;
    if (first != b'T' && first != b'E')
        || team_id.len() < 2
        || !team_id[1..].bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    if rest.is_empty()
        || !rest.split('-').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    {
        return None;
    }
    Some(team_id)
}

/// Register a live workspace's authenticated [`Fetcher`] under `team_id`, returning a generation
/// token so a retiring bridge never unregisters a newer bridge for the same team.
pub fn register_workspace_fetcher(team_id: String, fetcher: Fetcher) -> u64 {
    let token = NEXT_FETCHER_REG_ID.fetch_add(1, Ordering::Relaxed);
    let mut guard = workspace_fetchers()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.insert(team_id, (token, fetcher));
    token
}

/// Unregister a workspace's [`Fetcher`]. When `token` is `Some(tok)`, the entry is removed only
/// if its current generation token matches `tok`.
pub fn unregister_workspace_fetcher(team_id: &str, token: Option<u64>) {
    let mut guard = workspace_fetchers()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    match token {
        Some(tok) => {
            if guard.get(team_id).is_some_and(|(cur, _)| *cur == tok) {
                guard.remove(team_id);
            }
        }
        None => {
            guard.remove(team_id);
        }
    }
}

/// Look up a registered live workspace [`Fetcher`] when `url` is a Slack private file URL whose
/// embedded `team_id` matches a live workspace.
pub(super) fn workspace_fetcher_for_url(url: &str) -> Option<Fetcher> {
    let team_id = extract_slack_file_team_id(url)?;
    let guard = workspace_fetchers()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    guard.get(team_id).map(|(_, fetcher)| fetcher.clone())
}

/// Whether `error` looks like a transient transport/network/server error worth retrying (not a
/// permanent 4xx client error such as 404 Not Found / 403 Forbidden or permanent `ApiError`
/// rejections such as `BodyTooLarge`, `FileAuthRejected`, or `UntrustedUrl`). HTTP 408 Request
/// Timeout and HTTP 429 Too Many Requests are transient and must not poison GPUI's image cache.
fn is_transient_image_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    if lower.contains("status 408") || lower.contains("status 429") {
        return true;
    }
    !(lower.contains("http status 4")
        || lower.contains("status 400")
        || lower.contains("status 401")
        || lower.contains("status 403")
        || lower.contains("status 404")
        || lower.contains("status 410")
        || lower.contains("invalid url")
        || lower.contains("untrusted url")
        || lower.contains("refusing to send credentials to non-slack url")
        || lower.contains("body too large")
        || lower.contains("response body exceeds the ")
        || lower.contains("file download was not authorized"))
}

fn note_image_success(url: &str) {
    let mut guard = tracker().lock().unwrap_or_else(PoisonError::into_inner);
    guard.entries.remove(url);
}

fn note_image_failure(url: &str, error: &str) {
    if !is_transient_image_error(error) {
        return;
    }
    let should_wake = {
        let mut guard = tracker().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((attempts, pending)) = guard.entries.get_mut(url) {
            *pending = true;
            *attempts < MAX_AUTO_RETRIES
        } else {
            if guard.entries.len() >= MAX_TRACKED_FAILED_URLS {
                // Prefer evicting an exhausted entry; otherwise drop an arbitrary older one.
                let drop_key = guard
                    .entries
                    .iter()
                    .find(|(_, (attempts, _))| *attempts >= MAX_AUTO_RETRIES)
                    .or_else(|| guard.entries.iter().next())
                    .map(|(k, _)| k.clone());
                if let Some(k) = drop_key {
                    guard.entries.remove(&k);
                }
            }
            guard.entries.insert(url.to_owned(), (0, true));
            true
        }
    };
    if should_wake && let Some(tx) = RETRY_WAKE.get() {
        let _ = tx.try_send(());
    }
}

/// Start the event-driven background retry watcher (0% idle CPU): whenever an image fetch fails
/// transiently, waits [`RETRY_DELAY`] and evicts the poisoned `Err` entry from GPUI's global
/// asset cache so visible avatars, emoji, and attachments recover automatically.
pub fn install_image_retry_watcher(cx: &mut App) {
    let (tx, rx) = async_channel::bounded::<()>(1);
    if RETRY_WAKE.set(tx).is_err() {
        return;
    }
    cx.spawn(async move |cx| {
        while rx.recv().await.is_ok() {
            cx.background_executor().timer(RETRY_DELAY).await;
            while rx.try_recv().is_ok() {}
            cx.update(|cx| {
                retry_failed_images(cx, false);
            });
        }
    })
    .detach();
}

/// Evict transiently failed image URLs from GPUI's global asset cache so the next render reloads
/// them cleanly. Pass `reset_budget = true` on network reconnect or workspace switch so URLs that
/// exhausted automatic retries while offline get a fresh attempt immediately.
pub fn retry_failed_images(cx: &mut App, reset_budget: bool) -> usize {
    let urls: Vec<String> = {
        let mut guard = tracker().lock().unwrap_or_else(PoisonError::into_inner);
        let mut due = Vec::new();
        for (url, (attempts, pending)) in guard.entries.iter_mut() {
            if reset_budget {
                *attempts = 0;
                *pending = false;
                due.push(url.clone());
            } else if *pending && *attempts < MAX_AUTO_RETRIES {
                *attempts = attempts.saturating_add(1);
                *pending = false;
                due.push(url.clone());
            }
        }
        due
    };
    let pdf_reset = if reset_budget {
        super::pdf::reset_failed_pdf_thumbs(cx)
    } else {
        0
    };
    if urls.is_empty() && pdf_reset == 0 {
        return 0;
    }
    for url in &urls {
        let resource = Resource::Uri(url.clone().into());
        super::cache::evict_resource_from_caches(&resource, cx);
        ImageSource::from(url.clone()).remove_asset(cx);
    }
    cx.refresh_windows();
    urls.len() + pdf_reset
}

pub struct CoreHttp(pub Fetcher);

impl CoreHttp {
    /// Register a live workspace's authenticated [`Fetcher`] under `team_id` for multi-workspace
    /// private media routing, returning its generation token.
    pub fn register_workspace_fetcher(team_id: String, fetcher: Fetcher) -> u64 {
        register_workspace_fetcher(team_id, fetcher)
    }

    /// Unregister a live workspace's [`Fetcher`] (guarded by generation `token` when `Some`).
    pub fn unregister_workspace_fetcher(team_id: &str, token: Option<u64>) {
        unregister_workspace_fetcher(team_id, token);
    }

    #[cfg(test)]
    pub(crate) fn workspace_fetcher_for_url(url: &str) -> Option<Fetcher> {
        workspace_fetcher_for_url(url)
    }
}

/// Unauthenticated fallback [`HttpClient`] installed when switching to a workspace with no live
/// session so outgoing Slack cookies are never reused across workspaces. Still routes private
/// Slack file URLs belonging to another still-signed-in workspace (e.g. an open pop-out window)
/// to that workspace's own registered fetcher.
pub struct OfflineHttp;

fn send_via_fetcher(
    fetcher: &Fetcher,
    url: String,
) -> Pin<Box<dyn Future<Output = anyhow::Result<Response<AsyncBody>>> + Send>> {
    let bytes = fetcher.get(url.clone());
    Box::pin(async move {
        match bytes.await {
            Ok(bytes) => {
                note_image_success(&url);
                Ok(Response::builder()
                    .status(200)
                    .body(AsyncBody::from(bytes))?)
            }
            Err(err) => {
                note_image_failure(&url, &err);
                Err(anyhow::Error::msg(err))
            }
        }
    })
}

impl HttpClient for OfflineHttp {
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
        if let Some(fetcher) = workspace_fetcher_for_url(&url) {
            return send_via_fetcher(&fetcher, url);
        }
        Box::pin(async { Err(anyhow::anyhow!("no signed-in workspace")) })
    }
}

impl HttpClient for CoreHttp {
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
        let fetcher = workspace_fetcher_for_url(&url).unwrap_or_else(|| self.0.clone());
        send_via_fetcher(&fetcher, url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_image_error_classification_skips_4xx_and_retries_transport_errors() {
        assert!(is_transient_image_error(
            "http error: error sending request for url (https://avatars.slack-edge.com/a.jpg)"
        ));
        assert!(is_transient_image_error("http status 503"));
        assert!(is_transient_image_error("in-flight asset fetch cancelled"));
        assert!(!is_transient_image_error("http status 404: not found"));
        assert!(!is_transient_image_error("http status 403"));
        assert!(!is_transient_image_error("invalid url: relative url"));
        assert!(!is_transient_image_error("body too large"));
    }

    #[test]
    fn permanent_api_errors_are_not_classified_as_transient_or_tracked() {
        use slackless_core::api::ApiError;

        let body_too_large = ApiError::BodyTooLarge {
            limit: 16 * 1024 * 1024,
        }
        .to_string();
        let file_auth_rejected = ApiError::FileAuthRejected.to_string();
        let untrusted_url =
            ApiError::UntrustedUrl("https://untrusted.example/secret.png".into()).to_string();
        let status_404 = ApiError::Status {
            status: 404,
            body: "Not Found".into(),
        }
        .to_string();
        let status_502 = ApiError::Status {
            status: 502,
            body: "Bad Gateway".into(),
        }
        .to_string();

        assert!(
            !is_transient_image_error(&body_too_large),
            "BodyTooLarge must be permanent: {body_too_large}"
        );
        assert!(
            !is_transient_image_error(&file_auth_rejected),
            "FileAuthRejected must be permanent: {file_auth_rejected}"
        );
        assert!(
            !is_transient_image_error(&untrusted_url),
            "UntrustedUrl must be permanent: {untrusted_url}"
        );
        assert!(
            !is_transient_image_error(&status_404),
            "HTTP 404 must be permanent: {status_404}"
        );
        assert!(
            is_transient_image_error(&status_502),
            "HTTP 502 must be transient: {status_502}"
        );
        assert!(is_transient_image_error("http error: connection reset"));

        // Permanent ApiErrors must never enter FAILED_IMAGES.
        let cases = [
            (
                "https://files.slack.com/test-perm-too-large.png",
                body_too_large.as_str(),
            ),
            (
                "https://files.slack.com/test-perm-auth-html.png",
                file_auth_rejected.as_str(),
            ),
            (
                "https://untrusted.example/test-perm-untrusted.png",
                untrusted_url.as_str(),
            ),
        ];
        for (url, err) in cases {
            note_image_failure(url, err);
            let tracked = tracker()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entries
                .contains_key(url);
            assert!(!tracked, "permanent error ({err}) must not be tracked");
        }
    }

    #[gpui::test]
    async fn retry_failed_images_respects_budget_and_resets_on_reconnect(
        cx: &mut gpui::TestAppContext,
    ) {
        let url = "https://avatars.slack-edge.com/test-retry-budget_72.jpg";
        note_image_success(url);

        // First 3 transient failures are retried; 4th waits for reconnect reset.
        for expected in 1..=MAX_AUTO_RETRIES {
            note_image_failure(url, "http error: connection reset");
            let retried = cx.update(|cx| retry_failed_images(cx, false));
            assert!(
                retried >= 1,
                "attempt {expected} should evict and retry failed URL"
            );
        }
        note_image_failure(url, "http error: connection reset");
        let _ = cx.update(|cx| retry_failed_images(cx, false));
        {
            let guard = tracker().lock().unwrap_or_else(PoisonError::into_inner);
            let &(attempts, pending) = guard
                .entries
                .get(url)
                .expect("exhausted URL remains tracked");
            assert!(pending, "exhausted URL must stop auto-retrying");
            assert_eq!(attempts, MAX_AUTO_RETRIES);
        }

        // Reconnect reset clears the budget and retries again.
        let on_reconnect = cx.update(|cx| retry_failed_images(cx, true));
        assert!(on_reconnect >= 1, "reconnect must reset retry budget");
        {
            let guard = tracker().lock().unwrap_or_else(PoisonError::into_inner);
            let &(attempts, pending) = guard
                .entries
                .get(url)
                .expect("retried URL stays tracked until success");
            assert!(!pending, "reconnect must clear pending flag");
            assert_eq!(attempts, 0, "reconnect must reset retry attempts");
        }

        note_image_success(url);
        let _ = cx.update(|cx| retry_failed_images(cx, true));
        {
            let guard = tracker().lock().unwrap_or_else(PoisonError::into_inner);
            assert!(
                !guard.entries.contains_key(url),
                "successful URL must stay cleared from failed tracker"
            );
        }

        let offline = OfflineHttp;
        assert!(offline.user_agent().is_none());
        assert!(offline.proxy().is_none());
        let req = Request::builder()
            .uri("https://files.slack.com/a.png")
            .body(AsyncBody::empty())
            .expect("request");
        let err = offline
            .send(req)
            .await
            .err()
            .expect("OfflineHttp must reject sends");
        assert!(err.to_string().contains("no signed-in workspace"));

        for i in 0..=MAX_TRACKED_FAILED_URLS {
            note_image_failure(
                &format!("https://avatars.slack-edge.com/cap-{i}.jpg"),
                "http status 502",
            );
        }
        assert!(tracker().lock().unwrap().entries.len() <= MAX_TRACKED_FAILED_URLS);
        tracker().lock().unwrap().entries.clear();
    }

    #[gpui::test]
    fn retry_failed_images_evicts_poisoned_entries_from_bounded_image_cache(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, Entity, IntoElement, Render, Window, div};

        let url = "https://avatars.slack-edge.com/test-bounded-cache-poison_72.png";
        let resource = Resource::Uri(url.into());
        note_image_success(url);

        struct LoadHost {
            cache: Entity<super::super::BoundedImageCache>,
            resource: Resource,
        }
        impl Render for LoadHost {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let _ = self
                    .cache
                    .update(cx, |c, cx| c.load(&self.resource, window, cx));
                div()
            }
        }

        let cache = cx.update(|cx| {
            cx.set_http_client(std::sync::Arc::new(OfflineHttp));
            let cache = super::super::BoundedImageCache::new(
                super::super::DEFAULT_MEDIA_IMAGE_CACHE_BYTES,
                cx,
            );
            super::super::set_default_image_cache(cache.clone(), cx);
            cache
        });

        let host_cache = cache.clone();
        let host_resource = resource.clone();
        let (host, vcx) = cx.add_window_view(move |_, _| LoadHost {
            cache: host_cache,
            resource: host_resource,
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            host.update(cx, |_, cx| cx.notify());
            let _ = window.draw(cx);
            assert!(
                matches!(cache.read(cx).peek(&resource), Some(Err(_))),
                "OfflineHttp load must settle into a cached error entry"
            );
            assert!(
                cache.read(cx).contains(&resource),
                "failed resource must remain in BoundedImageCache prior to retry eviction"
            );

            note_image_failure(url, "http error: connection reset");
            let retried = retry_failed_images(cx, false);
            assert!(retried >= 1);
            assert!(
                !cache.read(cx).contains(&resource),
                "retry_failed_images must evict poisoned entry from BoundedImageCache"
            );
            assert!(cache.read(cx).peek(&resource).is_none());
        });
        note_image_success(url);
    }

    #[test]
    fn transient_image_error_treats_408_and_429_as_transient_and_keeps_other_4xx_permanent() {
        use slackless_core::api::ApiError;

        let status_408 = ApiError::Status {
            status: 408,
            body: "Request Timeout".into(),
        }
        .to_string();
        let status_429 = ApiError::Status {
            status: 429,
            body: "Too Many Requests".into(),
        }
        .to_string();
        let rate_limited = ApiError::RateLimited {
            retry_after: Duration::from_secs(2),
        }
        .to_string();

        assert!(is_transient_image_error(&status_408), "{status_408}");
        assert!(is_transient_image_error(&status_429), "{status_429}");
        assert!(is_transient_image_error(&rate_limited), "{rate_limited}");
        assert!(is_transient_image_error("http status 408"));
        assert!(is_transient_image_error("http status 429"));

        for permanent in [
            ApiError::Status {
                status: 400,
                body: String::new(),
            }
            .to_string(),
            ApiError::Status {
                status: 401,
                body: String::new(),
            }
            .to_string(),
            ApiError::Status {
                status: 403,
                body: String::new(),
            }
            .to_string(),
            ApiError::Status {
                status: 404,
                body: String::new(),
            }
            .to_string(),
            ApiError::Status {
                status: 410,
                body: String::new(),
            }
            .to_string(),
            ApiError::FileAuthRejected.to_string(),
        ] {
            assert!(
                !is_transient_image_error(&permanent),
                "expected permanent image error: {permanent}"
            );
        }
    }

    #[test]
    fn extract_slack_file_team_id_parses_private_urls_and_rejects_untrusted_or_malformed() {
        assert_eq!(
            extract_slack_file_team_id(
                "https://files.slack.com/files-pri/T0123ABC-F0456DEF/shot.png"
            ),
            Some("T0123ABC")
        );
        assert_eq!(
            extract_slack_file_team_id(
                "https://files.slack.com/files-tmb/T0123ABC-F0456DEF-a1b2c3d4/shot_720.jpg?t=1"
            ),
            Some("T0123ABC")
        );
        assert_eq!(
            extract_slack_file_team_id(
                "https://files-origin.slack.com/files-pri/E0999GRID-F0111/doc.pdf"
            ),
            Some("E0999GRID")
        );
        assert_eq!(
            extract_slack_file_team_id("https://acme.slack.com/files-pri/T1-F_MIXED/caf\u{e9}.png"),
            Some("T1")
        );

        for rejected in [
            "http://files.slack.com/files-pri/T1-F1/a.png",
            "https://files.slack.com.evil.example/files-pri/T1-F1/a.png",
            "https://evilslack.com/files-pri/T1-F1/a.png",
            "https://files.slack.com@evil.example/files-pri/T1-F1/a.png",
            "https://example.com/files-pri/T1-F1/a.png",
            "https://avatars.slack-edge.com/files-pri/T1-F1/a.png",
            "https://files.slack.com/other/T1-F1/a.png",
            "https://files.slack.com/files-pri/",
            "https://files.slack.com/files-pri/T1/a.png",
            "https://files.slack.com/files-pri/T1-/a.png",
            "https://files.slack.com/files-pri/-F1/a.png",
            "https://files.slack.com/files-pri/T-F1/a.png",
            "https://files.slack.com/files-pri/C0123-F1/a.png",
            "https://files.slack.com/foo/../files-pri/T1-F1/a.png",
            "https://files.slack.com/files-pri/T1-F1/../secret.png",
            "not a url",
        ] {
            assert_eq!(
                extract_slack_file_team_id(rejected),
                None,
                "must reject URL: {rejected}"
            );
        }
    }

    fn make_test_fetcher(team_id: &str, cookie: &str) -> Fetcher {
        let session = slackless_core::auth::Session {
            team_id: slackless_core::types::TeamId::from(team_id),
            user_id: slackless_core::types::UserId::from("U0TEST"),
            workspace_url: "https://acme.slack.com".into(),
            xoxc_token: "xoxc-test".into(),
            d_cookie: cookie.into(),
        };
        let store = slackless_core::store::Store::open_in_memory().expect("in-memory store");
        let handle = slackless_core::Client::start_with_endpoints(
            session,
            store,
            "http://127.0.0.1:1/api/",
            "ws://127.0.0.1:1/",
        )
        .expect("start test core");
        let fetcher = handle.fetcher();
        let _ = handle.shutdown();
        fetcher
    }

    #[test]
    fn workspace_fetcher_registry_routes_matching_team_and_respects_generation_tokens() {
        let team_a = "T0ROUTEA1";
        let team_b = "T0ROUTEB2";
        let fetcher_a1 = make_test_fetcher(team_a, "xoxd-cookie-a1");
        let fetcher_a2 = make_test_fetcher(team_a, "xoxd-cookie-a2");
        let fetcher_b = make_test_fetcher(team_b, "xoxd-cookie-b");

        let url_a = format!("https://files.slack.com/files-pri/{team_a}-F1/pic.png");
        let url_b = format!("https://files.slack.com/files-tmb/{team_b}-F2-abc123/pic_480.png");
        let url_unknown = "https://files.slack.com/files-pri/T0UNKNOWN9-F3/pic.png";

        let tok_a1 = register_workspace_fetcher(team_a.to_owned(), fetcher_a1);
        let tok_b = register_workspace_fetcher(team_b.to_owned(), fetcher_b);

        let routed_a = workspace_fetcher_for_url(&url_a).expect("team A fetcher registered");
        assert_eq!(
            routed_a.file_cookie_header(&url_a).as_deref(),
            Some("d=xoxd-cookie-a1")
        );
        let routed_b = workspace_fetcher_for_url(&url_b).expect("team B fetcher registered");
        assert_eq!(
            routed_b.file_cookie_header(&url_b).as_deref(),
            Some("d=xoxd-cookie-b")
        );
        assert!(workspace_fetcher_for_url(url_unknown).is_none());

        // Re-registering team A with a newer bridge/token: retiring the old token must NOT evict
        // the newer live fetcher.
        let tok_a2 = register_workspace_fetcher(team_a.to_owned(), fetcher_a2);
        unregister_workspace_fetcher(team_a, Some(tok_a1));
        let still_a2 = workspace_fetcher_for_url(&url_a).expect("newer team A fetcher remains");
        assert_eq!(
            still_a2.file_cookie_header(&url_a).as_deref(),
            Some("d=xoxd-cookie-a2")
        );

        // Unregistering with matching token removes it cleanly.
        unregister_workspace_fetcher(team_a, Some(tok_a2));
        unregister_workspace_fetcher(team_b, Some(tok_b));
        assert!(workspace_fetcher_for_url(&url_a).is_none());
        assert!(workspace_fetcher_for_url(&url_b).is_none());
    }
}
