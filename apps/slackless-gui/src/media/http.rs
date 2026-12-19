//! GPUI [`HttpClient`] backed by [`slackless_core::Fetcher`] so all remote media requests share
//! the core's cookie-authenticated reqwest client and tokio runtime, plus automatic recovery from
//! GPUI's permanent caching of transient image-load failures.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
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

fn tracker() -> &'static Mutex<FailedImageTracker> {
    FAILED_IMAGES.get_or_init(|| Mutex::new(FailedImageTracker::default()))
}

/// Whether `error` looks like a transient transport/network/server error worth retrying (not a
/// permanent 4xx client error such as 404 Not Found / 403 Forbidden or permanent `ApiError`
/// rejections such as `BodyTooLarge`, `FileAuthRejected`, or `UntrustedUrl`).
fn is_transient_image_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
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

/// Unauthenticated fallback [`HttpClient`] installed when switching to a workspace with no live
/// session so outgoing Slack cookies are never reused across workspaces.
pub struct OfflineHttp;

impl HttpClient for OfflineHttp {
    fn user_agent(&self) -> Option<&HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        _request: Request<AsyncBody>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Response<AsyncBody>>> + Send>> {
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
        let bytes = self.0.get(url.clone());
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
}
