//! Transport: base URL, auth (form `token` + `Cookie: d=`), rate-limit retries, response
//! decoding.

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, HeaderValue, RETRY_AFTER};
use reqwest::{Request, Response, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use url::Url;

use crate::assets::{stream_to_path, stream_to_path_checked};
use crate::types::{ApiResponse, ResponseError, endpoints};
use crate::{ApiError, DownloadError, Result};
/// Maximum entries retained in the in-memory diagnostic net-log ring buffer (`F-SHELL-158`).
const MAX_NET_LOG_ENTRIES: usize = 500;

static NET_LOG_ENABLED: AtomicBool = AtomicBool::new(false);
static NET_LOG: OnceLock<Mutex<VecDeque<NetLogEntry>>> = OnceLock::new();
static PROXY_URL: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// One redacted HTTP request/response entry captured when net-log diagnostics are enabled (`F-SHELL-158`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NetLogEntry {
    pub timestamp_ms: u64,
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

/// Enable or disable in-memory HTTP net-log capture (`F-SHELL-158`).
pub fn set_net_log_enabled(enabled: bool) {
    NET_LOG_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether HTTP net-log capture is currently enabled.
pub fn net_log_enabled() -> bool {
    NET_LOG_ENABLED.load(Ordering::Relaxed)
}

/// Snapshot captured net-log entries (oldest first).
pub fn net_log_snapshot() -> Vec<NetLogEntry> {
    NET_LOG
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .map(|g| g.iter().cloned().collect())
        .unwrap_or_default()
}

/// Clear all captured net-log entries.
pub fn clear_net_log() {
    if let Ok(mut g) = NET_LOG.get_or_init(|| Mutex::new(VecDeque::new())).lock() {
        g.clear();
    }
}

/// Export captured net-log entries as pretty-printed JSON (credentials never logged).
pub fn net_log_export_json() -> String {
    let entries = net_log_snapshot();
    serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_owned())
}

/// Configure an explicit HTTP/HTTPS/SOCKS proxy URL for new [`SlackApi`] clients (`F-SHELL-192`).
/// Passing `None` or an empty string clears the override (falling back to standard env vars).
pub fn set_proxy_url(url: Option<String>) {
    let cleaned = url.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    if let Ok(mut g) = PROXY_URL.get_or_init(|| Mutex::new(None)).lock() {
        *g = cleaned;
    }
}

/// Currently configured proxy URL override, or `SLACKLESS_PROXY` env var if set.
pub fn proxy_url() -> Option<String> {
    if let Ok(g) = PROXY_URL.get_or_init(|| Mutex::new(None)).lock()
        && g.is_some()
    {
        return g.clone();
    }
    env_proxy(std::env::var("SLACKLESS_PROXY").ok())
}

/// A `SLACKLESS_PROXY` value as the proxy URL: trimmed, and no proxy when blank.
fn env_proxy(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn push_net_log_entry(
    buf: &mut VecDeque<NetLogEntry>,
    method: &str,
    url: &Url,
    status: Option<u16>,
    elapsed: Duration,
    error: Option<String>,
) {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let entry = NetLogEntry {
        timestamp_ms,
        method: method.to_owned(),
        url: slackless_types::net::redact_url(url.as_str()),
        status,
        elapsed_ms: elapsed.as_millis() as u64,
        error,
    };
    if buf.len() >= MAX_NET_LOG_ENTRIES {
        buf.pop_front();
    }
    buf.push_back(entry);
}

pub(crate) fn record_net_log(
    method: &str,
    url: &Url,
    status: Option<u16>,
    elapsed: Duration,
    error: Option<String>,
) {
    if !NET_LOG_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut g) = NET_LOG.get_or_init(|| Mutex::new(VecDeque::new())).lock() {
        push_net_log_entry(&mut g, method, url, status, elapsed, error);
    }
}

/// How many times a request is retried after HTTP 429 before giving up with
/// [`ApiError::RateLimited`].
pub const MAX_RATE_LIMIT_RETRIES: u32 = 3;
/// Minimum wait for any 429 `Retry-After` (even `Retry-After: 0` or a past HTTP-date) so
/// retry loops never tight-loop with `Duration::ZERO`.
const MIN_RETRY_AFTER: Duration = Duration::from_secs(1);
/// Wait used when a 429 carries no usable `Retry-After` (slackdump uses the same 5s default).
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);
/// Upper bound on a single `Retry-After` wait.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// Default TCP/TLS connect timeout for HTTP clients.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Default end-to-end request timeout for standard API and asset calls.
pub(crate) const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Extended timeout for file uploads.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest a Slack-hosted file download waits for its next bytes. Downloads have no total
/// deadline: a large file on a slow link takes as long as it needs while bytes keep arriving.
const FILE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest Slack-hosted file [`SlackApi::download_file_to_path`] writes: Slack caps uploads at
/// 1 GB, and the headroom covers transcoded copies such as `mp4` renditions.
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Installs `rustls`'s `ring` `CryptoProvider` as the process-wide default (no-op if one is
/// already installed).
///
/// reqwest is built without a crypto provider (`rustls-no-provider`, so no `aws-lc-sys`), and
/// panics in `ClientBuilder::build()` unless a provider has been installed first. Every client
/// this crate builds calls this; crates that build their own `reqwest::Client` must too.
pub fn install_default_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

pub(crate) fn build_http_client(proxy: Option<&str>, timeout: Duration) -> Result<reqwest::Client> {
    Ok(http_client_builder(proxy)?.timeout(timeout).build()?)
}

/// The client for Slack-hosted file downloads: no total deadline, [`FILE_IDLE_TIMEOUT`] per read.
fn build_file_client(proxy: Option<&str>) -> Result<reqwest::Client> {
    Ok(http_client_builder(proxy)?
        .read_timeout(FILE_IDLE_TIMEOUT)
        .build()?)
}

fn http_client_builder(proxy: Option<&str>) -> Result<reqwest::ClientBuilder> {
    install_default_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .user_agent(endpoints::BROWSER_USER_AGENT)
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT);
    if let Some(proxy) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(proxy)?);
    }
    Ok(builder)
}

/// Returns whether `url` uses HTTPS on `slack.com` or any `*.slack.com` subdomain.
pub(crate) fn is_trusted_slack_https_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|h| !h.starts_with('.') && slackless_types::net::is_trusted_slack_host(h))
}

/// Form fields of one API call, `token` excluded (added by the client).
pub(crate) type Params = Vec<(&'static str, String)>;

/// Async client for Slack's private web-client REST API, bound to one workspace session.
///
/// Cheap to clone: the inner `reqwest::Client` is reference-counted.
#[derive(Clone)]
pub struct SlackApi {
    http: reqwest::Client,
    /// Downloads Slack-hosted files (see [`FILE_IDLE_TIMEOUT`]).
    files: reqwest::Client,
    /// API base ending in `/`, e.g. `https://acme.slack.com/api/`.
    base: Url,
    /// Edge cache API base ending in `/`, e.g. `https://edgeapi.slack.com/cache/`.
    edge_base: Url,
    token: String,
    /// Prebuilt `d=<url-encoded xoxd>` header value.
    cookie: HeaderValue,
    /// Remembered when Slack rejects `chat.scheduleMessage` / `chat.scheduledMessages.list` with
    /// `not_allowed_token_type` (standard on `xoxc-` web-client tokens), routing subsequent
    /// scheduled-message operations straight through `drafts.{create,list,delete}`.
    drafts_schedule_fallback: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Workspace-wide HTTP 429 cooldown deadline shared across all clones of this client:
    /// whenever any request receives 429, concurrent requests wait until this instant before
    /// sending again so parallel callers do not keep hammering Slack during a rate-limit window.
    rate_limit_until: std::sync::Arc<Mutex<Option<tokio::time::Instant>>>,
}

impl fmt::Debug for SlackApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackApi")
            .field("base", &self.base.as_str())
            .field("token", &"<redacted>")
            .field("cookie", &"<redacted>")
            .finish()
    }
}

impl SlackApi {
    /// A client for the API base `base_url` (e.g. `https://acme.slack.com/api/`), the session
    /// token (`xoxc-...`) and the `d` cookie value (`xoxd-...`, raw or already URL-encoded).
    /// Honors [`set_proxy_url`] / `SLACKLESS_PROXY` (plus standard `HTTPS_PROXY` / `HTTP_PROXY`
    /// environment variables, `F-SHELL-192`).
    pub fn new(base_url: &str, token: impl Into<String>, d_cookie: &str) -> Result<Self> {
        let proxy = proxy_url();
        let http = build_http_client(proxy.as_deref(), DEFAULT_REQUEST_TIMEOUT)?;
        let files = build_file_client(proxy.as_deref())?;
        Self::with_http_clients(http, files, base_url, token, d_cookie)
    }

    /// As [`SlackApi::new`] for workspace domain `acme` (Grid: `acme.enterprise`); tests only.
    #[cfg(test)]
    pub fn for_workspace(domain: &str, token: impl Into<String>, d_cookie: &str) -> Result<Self> {
        Self::new(&endpoints::workspace_api_base(domain), token, d_cookie)
    }

    /// As [`SlackApi::new`] with a caller-configured `reqwest::Client`, used for both API calls
    /// and Slack-hosted file downloads without consulting the process-wide proxy override.
    pub fn with_http_client(
        http: reqwest::Client,
        base_url: &str,
        token: impl Into<String>,
        d_cookie: &str,
    ) -> Result<Self> {
        let files = http.clone();
        Self::with_http_clients(http, files, base_url, token, d_cookie)
    }

    fn with_http_clients(
        http: reqwest::Client,
        files: reqwest::Client,
        base_url: &str,
        token: impl Into<String>,
        d_cookie: &str,
    ) -> Result<Self> {
        let mut base = Url::parse(base_url)?;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let mut cookie = HeaderValue::from_str(&format!(
            "d={}",
            slackless_types::net::encode_cookie(d_cookie)
        ))
        .expect("percent-encoded cookie value is visible ascii");
        cookie.set_sensitive(true);
        Ok(Self {
            http,
            files,
            base,
            edge_base: Url::parse(endpoints::EDGE_API_BASE).expect("EDGE_API_BASE is a valid URL"),
            token: token.into(),
            cookie,
            drafts_schedule_fallback: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )),
            rate_limit_until: std::sync::Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn uses_drafts_schedule(&self) -> bool {
        self.drafts_schedule_fallback
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn mark_drafts_schedule(&self) {
        self.drafts_schedule_fallback
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Overrides the Edge cache API base URL (defaults to [`endpoints::EDGE_API_BASE`]), so
    /// tests can point the Edge API at a mock server.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_edge_base(mut self, edge_base: &str) -> Result<Self> {
        let mut url = Url::parse(edge_base)?;
        if !url.path().ends_with('/') {
            url.set_path(&format!("{}/", url.path()));
        }
        self.edge_base = url;
        Ok(self)
    }

    /// The API base URL this client posts to.
    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// `POST <base><method>` with `token` + `params` form-encoded and the `d` cookie.
    pub(crate) fn build_request(
        &self,
        method: &str,
        params: &[(&'static str, String)],
    ) -> Result<Request> {
        let url = self.base.join(method)?;
        let form: Vec<(&str, &str)> = std::iter::once(("token", self.token.as_str()))
            .chain(params.iter().map(|(k, v)| (*k, v.as_str())))
            .collect();
        Ok(self
            .http
            .post(url)
            .header(COOKIE, self.cookie.clone())
            .form(&form)
            .build()?)
    }

    /// Calls `method` and decodes the payload, mapping `ok: false` to [`ApiError`].
    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Params,
    ) -> Result<ApiResponse<T>> {
        let resp = self
            .send_with_retry(|| self.build_request(method, &params))
            .await?;
        decode_api_response(resp).await
    }

    /// Calls a void `method` and discards the payload after verifying `ok: true`.
    pub(crate) async fn call_ok(&self, method: &str, params: Params) -> Result<()> {
        self.call::<crate::types::Empty>(method, params).await?;
        Ok(())
    }

    /// Calls `method` and returns the raw decoded JSON object without rejecting `ok: false`.
    /// Used by `views.submit` where Slack can return field validation `errors` on `ok: false`.
    pub(crate) async fn call_raw_json(
        &self,
        method: &str,
        params: Params,
    ) -> Result<serde_json::Value> {
        let resp = self
            .send_with_retry(|| self.build_request(method, &params))
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(value)
                if !status.is_success()
                    && value
                        .get("ok")
                        .and_then(serde_json::Value::as_bool)
                        .is_none() =>
            {
                Err(status_error(status, &body))
            }
            Ok(value) => Ok(value),
            Err(_) if !status.is_success() => Err(status_error(status, &body)),
            Err(e) => Err(ApiError::Decode(e)),
        }
    }

    /// Posts JSON to Slack's Edge cache API (`https://edgeapi.slack.com/cache/<team>/<path>`),
    /// attaching `token` in the JSON body and the `d` session cookie (docs/research/api-search.md).
    pub(crate) async fn call_edge_json<T: DeserializeOwned>(
        &self,
        team_id: &str,
        path: &str,
        mut payload: serde_json::Value,
    ) -> Result<ApiResponse<T>> {
        let mut url = self.edge_base.clone();
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|()| ApiError::UntrustedUrl(self.edge_base.to_string()))?;
            segs.pop_if_empty();
            segs.push(team_id);
            for seg in path.split('/').filter(|s| !s.is_empty()) {
                segs.push(seg);
            }
        }
        url.query_pairs_mut().append_pair("_x_app_name", "client");
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "token".to_owned(),
                serde_json::Value::String(self.token.clone()),
            );
        }
        let body_bytes = Bytes::from(serde_json::to_vec(&payload)?);
        let resp = self
            .send_with_retry(|| {
                Ok(self
                    .http
                    .post(url.clone())
                    .header(COOKIE, self.cookie.clone())
                    .header(CONTENT_TYPE, "text/plain;charset=UTF-8")
                    .body(body_bytes.clone())
                    .build()?)
            })
            .await?;
        decode_api_response(resp).await
    }

    /// Downloads a Slack-hosted file (`url_private`, `url_private_download`, thumbnails) into
    /// memory (capped at 64 MiB; use [`SlackApi::download_file_to_path`] for larger files).
    ///
    /// File hosts authenticate the browser way, with the `d` cookie only. The cookie is sent only
    /// to `https` Slack hosts (or this client's own API host); anything else is refused.
    pub async fn download_file(&self, url_private: &str) -> Result<Bytes> {
        const MAX_IN_MEMORY_FILE_BYTES: u64 = 64 * 1024 * 1024;
        let (resp, inspect_signin_html) = self.file_response(url_private).await?;
        let bytes = crate::assets::read_capped(resp, MAX_IN_MEMORY_FILE_BYTES).await?;
        if inspect_signin_html && is_slack_signin_html_bytes(&bytes) {
            return Err(ApiError::FileAuthRejected);
        }
        Ok(Bytes::from(bytes))
    }

    /// Streams a Slack-hosted file into `dest` with [`SlackApi::download_file`]'s host and
    /// sign-in checks, through a `.part` file renamed into place, and returns its length. Files
    /// over [`MAX_FILE_BYTES`] are refused.
    pub async fn download_file_to_path(
        &self,
        url_private: &str,
        dest: &Path,
    ) -> Result<u64, DownloadError> {
        let (resp, inspect_signin_html) = self.file_response(url_private).await?;
        if inspect_signin_html {
            stream_to_path_checked(
                resp,
                dest,
                MAX_FILE_BYTES,
                SIGNIN_SNIFF_BYTES,
                |prefix| {
                    if is_slack_signin_html_bytes(prefix) {
                        Err(ApiError::FileAuthRejected)
                    } else {
                        Ok(())
                    }
                },
                |_, _| {},
            )
            .await
        } else {
            stream_to_path(resp, dest, MAX_FILE_BYTES, |_, _| {}).await
        }
    }

    /// Returns the `d=...` `Cookie` header value if and only if `url` is a trusted Slack file
    /// host (for native players such as AVFoundation streaming private Slack HLS `.m3u8` URLs).
    pub fn file_cookie_header(&self, url: &str) -> Option<String> {
        let parsed = Url::parse(url).ok()?;
        if !self.is_trusted_file_url(&parsed) {
            return None;
        }
        self.cookie.to_str().ok().map(str::to_owned)
    }

    /// The 2xx answer for a Slack-hosted file, before its body is read, plus whether the caller
    /// must inspect the leading bytes for a Slack sign-in HTML interstitial (true for inline
    /// `text/html` without `Content-Disposition: attachment`).
    async fn file_response(&self, url_private: &str) -> Result<(Response, bool)> {
        let resp = self.fetch_trusted_file(url_private).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.bytes().await?;
            return Err(status_error(status, &body));
        }
        if is_signin_url_path(resp.url().path()) {
            return Err(ApiError::FileAuthRejected);
        }
        let inspect_signin_html = is_html_content_type(&resp) && !is_attachment_disposition(&resp);
        if inspect_signin_html && !self.is_trusted_file_url(resp.url()) {
            return Err(ApiError::FileAuthRejected);
        }
        Ok((resp, inspect_signin_html))
    }

    /// Downloads a Slack-hosted HTML document (such as a Canvas `url_private` export), sending
    /// the `d` cookie only to trusted Slack file hosts. Rejects Slack sign-in redirects/pages
    /// with [`ApiError::FileAuthRejected`].
    pub async fn download_html_file(&self, url_private: &str) -> Result<String> {
        const MAX_HTML_FILE_BYTES: u64 = 32 * 1024 * 1024;
        let resp = self.fetch_trusted_file(url_private).await?;
        let status = resp.status();
        let final_url = resp.url().clone();
        let is_attachment = is_attachment_disposition(&resp);
        let body = crate::assets::read_capped(resp, MAX_HTML_FILE_BYTES).await?;
        if !status.is_success() {
            return Err(status_error(status, &body));
        }
        let text = String::from_utf8_lossy(&body).into_owned();
        if is_signin_url_path(final_url.path())
            || (!is_attachment && !self.is_trusted_file_url(&final_url))
            || is_slack_signin_html(&text)
        {
            return Err(ApiError::FileAuthRejected);
        }
        Ok(text)
    }

    async fn fetch_trusted_file(&self, url_private: &str) -> Result<Response> {
        let url = Url::parse(url_private)?;
        if !self.is_trusted_file_url(&url) {
            return Err(ApiError::UntrustedUrl(url_private.to_owned()));
        }
        self.send_with_retry_on(&self.files, || {
            Ok(self
                .files
                .get(url.clone())
                .header(COOKIE, self.cookie.clone())
                .build()?)
        })
        .await
    }

    /// Uploads raw bytes to an external upload slot returned by `files.getUploadURLExternal`.
    /// No Slack session cookie or token is sent; retries on HTTP 429, each attempt sharing
    /// `payload`'s buffer.
    pub(crate) async fn post_upload_bytes(&self, upload_url: &str, payload: Bytes) -> Result<()> {
        let url = Url::parse(upload_url)?;
        let resp = self
            .send_with_retry(|| {
                Ok(self
                    .http
                    .post(url.clone())
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .timeout(UPLOAD_TIMEOUT)
                    .body(payload.clone())
                    .build()?)
            })
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.bytes().await?;
            return Err(status_error(status, &body));
        }
        Ok(())
    }

    /// Posts a `multipart/form-data` API method carrying `token` and a binary file field
    /// (used by `users.setPhoto`, `F-SHELL-004`); each attempt shares `payload`'s buffer.
    pub(crate) async fn post_multipart_file(
        &self,
        api_method: &str,
        field_name: &str,
        filename: &str,
        content_type: &str,
        payload: Bytes,
    ) -> Result<serde_json::Value> {
        let url = self.base.join(api_method)?;
        let safe_name = filename.replace(['"', '\r', '\n'], "_");
        let payload_len = payload.len() as u64;
        let resp = self
            .send_with_retry(|| {
                let part =
                    reqwest::multipart::Part::stream_with_length(payload.clone(), payload_len)
                        .file_name(safe_name.clone())
                        .mime_str(content_type)?;
                let form = reqwest::multipart::Form::new()
                    .text("token", self.token.clone())
                    .part(field_name.to_owned(), part);
                Ok(self
                    .http
                    .post(url.clone())
                    .header(COOKIE, self.cookie.clone())
                    .timeout(UPLOAD_TIMEOUT)
                    .multipart(form)
                    .build()?)
            })
            .await?;
        Ok(decode_api_response::<serde_json::Value>(resp).await?.data)
    }

    fn is_trusted_file_url(&self, url: &Url) -> bool {
        url.origin() == self.base.origin() || is_trusted_slack_https_url(url)
    }

    /// Records a workspace-wide 429 cooldown for `retry_after`, extending any earlier deadline
    /// without shortening an already longer active cooldown.
    fn note_rate_limit_cooldown(&self, retry_after: Duration) {
        let deadline = tokio::time::Instant::now() + retry_after;
        let mut guard = self
            .rate_limit_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none_or(|existing| deadline > existing) {
            *guard = Some(deadline);
        }
    }

    /// Waits out any active workspace-wide 429 cooldown before sending a request, re-checking in
    /// case a concurrent request extended the cooldown while this task was sleeping.
    async fn wait_for_rate_limit_cooldown(&self) {
        loop {
            let deadline = {
                let guard = self
                    .rate_limit_until
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard
            };
            match deadline {
                Some(until) if until > tokio::time::Instant::now() => {
                    tokio::time::sleep_until(until).await;
                }
                _ => return,
            }
        }
    }

    /// Sends the request built by `build` on `self.http`, retrying on HTTP 429 after
    /// `Retry-After`, at most [`MAX_RATE_LIMIT_RETRIES`] times.
    async fn send_with_retry(&self, build: impl Fn() -> Result<Request>) -> Result<Response> {
        self.send_with_retry_on(&self.http, build).await
    }

    /// Sends the request built by `build` on `client`, retrying on HTTP 429 after `Retry-After`,
    /// at most [`MAX_RATE_LIMIT_RETRIES`] times.
    async fn send_with_retry_on(
        &self,
        client: &reqwest::Client,
        build: impl Fn() -> Result<Request>,
    ) -> Result<Response> {
        let mut attempt = 0;
        loop {
            self.wait_for_rate_limit_cooldown().await;
            let req = build()?;
            let capture = NET_LOG_ENABLED.load(Ordering::Relaxed);
            let meta =
                capture.then(|| (req.method().to_string(), req.url().clone(), Instant::now()));
            let resp = match client.execute(req).await {
                Ok(resp) => {
                    if let Some((method, url, started)) = meta {
                        record_net_log(
                            &method,
                            &url,
                            Some(resp.status().as_u16()),
                            started.elapsed(),
                            None,
                        );
                    }
                    resp
                }
                Err(err) => {
                    if let Some((method, url, started)) = meta {
                        record_net_log(
                            &method,
                            &url,
                            None,
                            started.elapsed(),
                            Some(err.to_string()),
                        );
                    }
                    return Err(err.into());
                }
            };
            if resp.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(resp);
            }
            let retry_after = retry_after(&resp);
            self.note_rate_limit_cooldown(retry_after);
            if attempt >= MAX_RATE_LIMIT_RETRIES {
                return Err(ApiError::RateLimited { retry_after });
            }
            attempt += 1;
        }
    }
}

/// Decodes a Slack JSON response body, falling back to [`ApiError::Status`] on non-2xx non-Slack
/// bodies (HTML, text, or proxy/gateway JSON lacking Slack's envelope).
async fn decode_api_response<T: DeserializeOwned>(resp: Response) -> Result<ApiResponse<T>> {
    let status = resp.status();
    let body = resp.bytes().await?;
    match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(value) => match ApiResponse::<T>::from_value(value) {
            Ok(decoded) => Ok(decoded),
            Err(ResponseError::Json(_)) if !status.is_success() => Err(status_error(status, &body)),
            Err(err) => Err(err.into()),
        },
        Err(_) if !status.is_success() => Err(status_error(status, &body)),
        Err(e) => Err(ApiError::Decode(e)),
    }
}

/// `Retry-After` in seconds or IMF-fixdate HTTP-date, defaulted when missing/unparseable and
/// clamped to `[MIN_RETRY_AFTER, MAX_RETRY_AFTER]`.
fn retry_after(resp: &Response) -> Duration {
    parse_retry_after(resp.headers().get(RETRY_AFTER))
}

pub(crate) fn parse_retry_after(header: Option<&HeaderValue>) -> Duration {
    parse_retry_after_at(header, SystemTime::now())
}

fn parse_retry_after_at(header: Option<&HeaderValue>, now: SystemTime) -> Duration {
    let Some(raw) = header.and_then(|v| v.to_str().ok()).map(str::trim) else {
        return DEFAULT_RETRY_AFTER;
    };
    if let Ok(secs) = raw.parse::<u64>() {
        return Duration::from_secs(secs).clamp(MIN_RETRY_AFTER, MAX_RETRY_AFTER);
    }
    if let Some(target) = parse_http_date(raw) {
        let wait = target.duration_since(now).unwrap_or(Duration::ZERO);
        return wait.clamp(MIN_RETRY_AFTER, MAX_RETRY_AFTER);
    }
    DEFAULT_RETRY_AFTER
}

/// Parses an RFC 9110 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into a UTC [`SystemTime`].
fn parse_http_date(raw: &str) -> Option<SystemTime> {
    let (dow, rest) = raw.trim().split_once(',')?;
    if !matches!(
        dow.trim(),
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) {
        return None;
    }
    let mut parts = rest.split_ascii_whitespace();
    let day: u32 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year_str = parts.next()?;
    if year_str.len() != 4 {
        return None;
    }
    let year: i64 = year_str.parse().ok()?;
    if year < 1970 || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    let time_str = parts.next()?;
    let tz = parts.next()?;
    if !tz.eq_ignore_ascii_case("GMT") || parts.next().is_some() {
        return None;
    }
    let mut hms = time_str.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second.min(59))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since the Unix epoch (`1970-01-01`) for a valid proleptic Gregorian date `(year, month, day)`.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn status_error(status: StatusCode, body: &[u8]) -> ApiError {
    let body = String::from_utf8_lossy(body);
    ApiError::Status {
        status: status.as_u16(),
        body: body.chars().take(512).collect(),
    }
}

/// Maximum leading bytes inspected to distinguish Slack's sign-in interstitial from a legitimate
/// HTML file download.
const SIGNIN_SNIFF_BYTES: usize = 8192;

fn is_signin_url_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.starts_with("/signin") || lower.contains("/workspace-signin") || lower.contains("/sso/")
}

fn is_html_content_type(resp: &Response) -> bool {
    resp.headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.trim_start()
                .to_ascii_lowercase()
                .starts_with("text/html")
        })
}

fn is_attachment_disposition(resp: &Response) -> bool {
    resp.headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|cd| {
            cd.split(';')
                .next()
                .is_some_and(|disp| disp.trim().eq_ignore_ascii_case("attachment"))
        })
}

fn is_slack_signin_html_bytes(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(SIGNIN_SNIFF_BYTES)];
    let sample = String::from_utf8_lossy(prefix);
    is_slack_signin_html(&sample)
}

/// Heuristic for Slack's HTML sign-in interstitial returned when a file-host `d` cookie is
/// rejected on an HTML document download (such as a Canvas `url_private` export).
fn is_slack_signin_html(html: &str) -> bool {
    let sample = &html[..html.floor_char_boundary(html.len().min(SIGNIN_SNIFF_BYTES))];
    let lower = sample.to_ascii_lowercase();
    lower.contains("id=\"signin_form\"")
        || lower.contains("data-qa=\"signin")
        || lower.contains("action=\"/signin")
        || lower.contains("<title>sign in")
        || (lower.contains("sign in to") && lower.contains("slack.com/signin"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form_pairs(req: &Request) -> Vec<(String, String)> {
        let body = req
            .body()
            .and_then(|b| b.as_bytes())
            .expect("buffered form body");
        url::form_urlencoded::parse(body).into_owned().collect()
    }

    #[test]
    fn builds_web_client_request() {
        let api = SlackApi::new(
            "https://acme.slack.com/api",
            "xoxc-1-2-3-abc",
            "xoxd-a/b+c=",
        )
        .unwrap();
        let req = api
            .build_request(
                crate::types::endpoints::method::CONVERSATIONS_HISTORY,
                &[("channel", "C123".to_owned())],
            )
            .unwrap();

        assert_eq!(req.method(), reqwest::Method::POST);
        assert_eq!(
            req.url().as_str(),
            "https://acme.slack.com/api/conversations.history"
        );
        assert_eq!(req.headers()[COOKIE], "d=xoxd-a%2Fb%2Bc%3D");
        assert_eq!(
            req.headers()[CONTENT_TYPE],
            "application/x-www-form-urlencoded"
        );
        assert_eq!(
            form_pairs(&req),
            vec![
                ("token".to_owned(), "xoxc-1-2-3-abc".to_owned()),
                ("channel".to_owned(), "C123".to_owned()),
            ]
        );
    }

    #[test]
    fn debug_redacts_credentials() {
        let api = SlackApi::for_workspace("acme", "xoxc-secret", "xoxd-secret").unwrap();
        let dbg = format!("{api:?}");
        assert!(!dbg.contains("secret"), "{dbg}");
        assert!(dbg.contains("https://acme.slack.com/api/"), "{dbg}");
        assert_eq!(api.base_url().as_str(), "https://acme.slack.com/api/");
    }

    #[test]
    fn cookie_only_goes_to_slack_hosts() {
        let api = SlackApi::for_workspace("acme", "t", "d").unwrap();
        let ok = |u: &str| api.is_trusted_file_url(&Url::parse(u).unwrap());
        assert!(ok("https://files.slack.com/files-pri/T1-F1/a.png"));
        assert!(!ok("http://files.slack.com/files-pri/T1-F1/a.png"));
        assert!(!ok("https://files.slack.com.evil.example/x"));
        assert!(!ok("https://example.com/x"));

        assert!(is_trusted_slack_https_url(
            &Url::parse("https://slack.com/shortcuts/Ft1").unwrap()
        ));
        assert!(is_trusted_slack_https_url(
            &Url::parse("https://acme.slack.com/shortcuts/Ft1").unwrap()
        ));
        assert!(!is_trusted_slack_https_url(
            &Url::parse("https://evilslack.com/shortcuts/Ft1").unwrap()
        ));
        assert!(!is_trusted_slack_https_url(
            &Url::parse("https://slack.com@evil.example/shortcuts/Ft1").unwrap()
        ));
    }

    #[test]
    fn net_log_redacts_query_strings_and_caps_entries() {
        // Test URL redaction and exact FIFO ring-buffer eviction on a local buffer so parallel
        // HTTP tests (`assets::tests`) cannot race with global `NET_LOG` and flake CI.
        let mut local = VecDeque::new();
        let url =
            Url::parse("https://acme.slack.com/api/auth.test?token=xoxc-secret#frag").unwrap();
        push_net_log_entry(
            &mut local,
            "POST",
            &url,
            Some(200),
            Duration::from_millis(12),
            None,
        );
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].url, "https://acme.slack.com/api/auth.test");
        assert_eq!(local[0].status, Some(200));
        let json = serde_json::to_string_pretty(&local).unwrap();
        assert!(!json.contains("xoxc-secret"));

        // Pushing more than MAX_NET_LOG_ENTRIES (500) evicts oldest entries first.
        local.clear();
        for i in 0..(MAX_NET_LOG_ENTRIES + 25) {
            let entry_url = Url::parse(&format!("https://acme.slack.com/api/m{i}")).unwrap();
            push_net_log_entry(
                &mut local,
                "POST",
                &entry_url,
                Some(200),
                Duration::from_millis(1),
                None,
            );
        }
        assert_eq!(local.len(), MAX_NET_LOG_ENTRIES);
        assert_eq!(local[0].url, "https://acme.slack.com/api/m25");
        assert_eq!(
            local.back().unwrap().url,
            format!("https://acme.slack.com/api/m{}", MAX_NET_LOG_ENTRIES + 24)
        );

        // Also smoke-test the global toggle/snapshot/export/clear surface without assuming zero
        // concurrent HTTP calls from sibling tests.
        static TEST_GUARD: Mutex<()> = Mutex::new(());
        let _lock = TEST_GUARD.lock().unwrap();
        clear_net_log();
        set_net_log_enabled(true);
        assert!(net_log_enabled());
        record_net_log("POST", &url, Some(200), Duration::from_millis(12), None);
        let snap = net_log_snapshot();
        assert!(
            snap.iter()
                .any(|e| e.url == "https://acme.slack.com/api/auth.test" && e.status == Some(200))
        );
        let exported: serde_json::Value =
            serde_json::from_str(&net_log_export_json()).expect("the export is JSON");
        assert!(
            exported
                .as_array()
                .is_some_and(|entries| entries.iter().any(|e| {
                    e["url"] == "https://acme.slack.com/api/auth.test" && e["status"] == 200
                })),
            "{exported}"
        );
        assert!(!exported.to_string().contains("xoxc-secret"));
        set_net_log_enabled(false);
        assert!(!net_log_enabled());
        clear_net_log();
        assert!(
            !net_log_snapshot()
                .iter()
                .any(|e| e.url == "https://acme.slack.com/api/auth.test"),
            "clearing drops the captured entries"
        );
    }

    #[test]
    fn proxy_url_override_trims_and_clears() {
        static PROXY_GUARD: Mutex<()> = Mutex::new(());
        let _lock = PROXY_GUARD.lock().unwrap();

        set_proxy_url(None);
        set_proxy_url(Some("  http://127.0.0.1:8080  ".to_owned()));
        assert_eq!(proxy_url().as_deref(), Some("http://127.0.0.1:8080"));

        set_proxy_url(Some("   ".to_owned()));
        assert_ne!(proxy_url().as_deref(), Some(""));
        assert_ne!(proxy_url().as_deref(), Some("http://127.0.0.1:8080"));

        set_proxy_url(None);

        // `SLACKLESS_PROXY` reads the same way: trimmed, and blank means no proxy.
        let env = |raw: Option<&str>| env_proxy(raw.map(str::to_owned));
        assert_eq!(
            env(Some(" http://proxy:3128 ")).as_deref(),
            Some("http://proxy:3128")
        );
        assert_eq!(env(Some("  ")), None);
        assert_eq!(env(None), None);
    }

    #[test]
    fn retry_after_defaults_on_missing_or_invalid_and_clamps_to_bounds() {
        assert_eq!(parse_retry_after(None), Duration::from_secs(5));
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("not-a-number"))),
            Duration::from_secs(5)
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("-10"))),
            Duration::from_secs(5)
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static(" 12 "))),
            Duration::from_secs(12)
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("0"))),
            MIN_RETRY_AFTER
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("120"))),
            MAX_RETRY_AFTER
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("999999"))),
            MAX_RETRY_AFTER
        );

        // RFC 9110 IMF-fixdate HTTP-date handling (deterministic anchor: Wed, 21 Oct 2015 07:28:00 GMT).
        let anchor = UNIX_EPOCH + Duration::from_secs(1_445_412_480);
        assert_eq!(
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(anchor)
        );
        // Past date and exact-now date both floor to MIN_RETRY_AFTER (>= 1s).
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static(
                "Wed, 21 Oct 2015 07:28:00 GMT"
            ))),
            MIN_RETRY_AFTER
        );
        assert_eq!(
            parse_retry_after_at(
                Some(&HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT")),
                anchor
            ),
            MIN_RETRY_AFTER
        );
        // Future HTTP-date computes exact remaining delay and clamps to MAX_RETRY_AFTER.
        assert_eq!(
            parse_retry_after_at(
                Some(&HeaderValue::from_static("Wed, 21 Oct 2015 07:28:12 GMT")),
                anchor
            ),
            Duration::from_secs(12)
        );
        assert_eq!(
            parse_retry_after_at(
                Some(&HeaderValue::from_static("Wed, 21 Oct 2015 07:35:00 GMT")),
                anchor
            ),
            MAX_RETRY_AFTER
        );
        // Leap day parses validly while impossible dates or non-GMT zones fall back to default.
        let leap_anchor = parse_http_date("Thu, 29 Feb 2024 12:00:00 GMT").expect("leap day");
        assert_eq!(
            parse_retry_after_at(
                Some(&HeaderValue::from_static("Thu, 29 Feb 2024 12:00:09 GMT")),
                leap_anchor
            ),
            Duration::from_secs(9)
        );
        for bad in [
            "Thu, 29 Feb 2025 12:00:00 GMT",
            "Wed, 32 Oct 2015 07:28:00 GMT",
            "Wed, 21 Oct 2015 07:28:00 PST",
            "Foo, 21 Oct 2015 07:28:00 GMT",
            "Wed, 21 Oct 2015 24:00:00 GMT",
        ] {
            assert_eq!(
                parse_retry_after_at(Some(&HeaderValue::from_static(bad)), anchor),
                DEFAULT_RETRY_AFTER,
                "malformed HTTP-date should fall back to default: {bad}"
            );
        }
    }

    #[tokio::test]
    async fn shared_rate_limit_cooldown_delays_concurrent_calls() {
        install_default_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/first.call"))
            .respond_with(wiremock::ResponseTemplate::new(429).insert_header("retry-after", "1"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/first.call"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/second.call"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let api = SlackApi::with_http_client(
            http,
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let api_clone = api.clone();

        // Start a call that hits HTTP 429 (Retry-After: 1), wait until the shared cooldown is
        // recorded, then issue a second call on a clone and confirm it waits out the cooldown.
        let first_task = tokio::spawn(async move { api.call_ok("first.call", Vec::new()).await });
        let cooldown_seen = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let active = api_clone
                    .rate_limit_until
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some();
                if active {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            cooldown_seen.is_ok(),
            "first 429 must record shared cooldown"
        );

        let second_started = Instant::now();
        api_clone
            .call_ok("second.call", Vec::new())
            .await
            .expect("second call succeeds after shared cooldown");
        let second_elapsed = second_started.elapsed();
        assert!(
            second_elapsed >= Duration::from_millis(750),
            "concurrent call on cloned SlackApi must wait out shared 429 cooldown (elapsed: {second_elapsed:?})"
        );
        first_task
            .await
            .expect("join first task")
            .expect("first call succeeds on retry");
    }

    #[test]
    fn file_cookie_header_only_authorizes_trusted_slack_file_hosts() {
        let api = SlackApi::for_workspace("acme", "xoxc-tok", "xoxd-cookie+val").unwrap();
        assert_eq!(
            api.file_cookie_header("https://files.slack.com/files-pri/T1-F1/clip.m3u8")
                .as_deref(),
            Some("d=xoxd-cookie%2Bval")
        );
        assert!(
            api.file_cookie_header("https://evil.example.com/files-pri/T1-F1/clip.m3u8")
                .is_none()
        );
        assert!(
            api.file_cookie_header("http://files.slack.com/files-pri/T1-F1/clip.m3u8")
                .is_none()
        );
    }

    #[test]
    fn any_one_sign_in_marker_flags_the_page_but_a_page_about_signing_in_does_not() {
        for page in [
            r#"<form id="signin_form" method="post">"#,
            r#"<input data-qa="signin_domain_input">"#,
            r#"<form action="/signin/confirm">"#,
            "<title>Sign in | Slack</title>",
            "Sign in to Acme at https://acme.slack.com/signin",
        ] {
            assert!(is_slack_signin_html(page), "{page}");
        }
        assert!(!is_slack_signin_html("<h1>How to sign in to the VPN</h1>"));
    }

    #[tokio::test]
    async fn with_http_client_uses_supplied_client_for_file_downloads() {
        install_default_crypto_provider();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-custom-file-client",
            HeaderValue::from_static("from-caller"),
        );
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .no_proxy()
            .build()
            .expect("custom reqwest client");
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F1/notes.txt"))
            .and(wiremock::matchers::header(
                "x-custom-file-client",
                "from-caller",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw("hello from custom client", "text/plain"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let api = SlackApi::with_http_client(
            http,
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("with_http_client");
        let bytes = api
            .download_file(&format!("{}/files-pri/T1-F1/notes.txt", server.uri()))
            .await
            .expect("download_file must use supplied reqwest::Client");
        assert_eq!(&bytes[..], b"hello from custom client");
    }

    #[tokio::test]
    async fn decode_api_response_maps_non_2xx_non_slack_json_to_status_error() {
        install_default_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/auth.test"))
            .respond_with(
                wiremock::ResponseTemplate::new(503)
                    .set_body_json(serde_json::json!({"message": "Service Unavailable"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let api = SlackApi::with_http_client(
            http,
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let err = api.auth_test().await.unwrap_err();
        assert!(
            matches!(
                err,
                ApiError::Status {
                    status: 503,
                    ref body,
                } if body.contains("Service Unavailable")
            ),
            "expected ApiError::Status(503), got {err:?}"
        );

        // HTTP 200 carrying JSON missing `"ok"` decodes as ApiError::Decode (not Status(200)).
        let server_200 = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/auth.test"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"message": "no ok field"})),
            )
            .mount(&server_200)
            .await;
        let api_200 = SlackApi::with_http_client(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client"),
            &format!("{}/api/", server_200.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let err_200 = api_200.auth_test().await.unwrap_err();
        assert!(
            matches!(err_200, ApiError::Decode(_)),
            "200 missing ok must return Decode, got {err_200:?}"
        );
    }

    #[tokio::test]
    async fn download_file_allows_legitimate_html_and_rejects_signin_pages_and_redirects() {
        install_default_crypto_provider();
        let server = wiremock::MockServer::start().await;

        // (a) 200 text/html with Content-Disposition: attachment succeeds (even if body mentions sign-in).
        let attachment_html =
            "<html><head><title>Sign in | Archived Export</title></head><body>ok</body></html>";
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F1/export.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header(
                        "content-disposition",
                        "attachment; filename=\"export.html\"",
                    )
                    .set_body_raw(attachment_html, "text/html; charset=utf-8"),
            )
            .mount(&server)
            .await;

        // (b) 200 text/html inline non-signin report succeeds (larger than 8 KiB to test multi-chunk streaming).
        let report_html = format!(
            "<!DOCTYPE html><html><body><h1>Quarterly Report</h1><p>{}</p></body></html>",
            "metrics ".repeat(2000)
        );
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F2/report.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw(report_html.clone(), "text/html; charset=utf-8"),
            )
            .mount(&server)
            .await;

        // (c) 200 text/html Slack sign-in interstitial returns FileAuthRejected.
        let signin_html = "<!DOCTYPE html><html><head><title>Sign in | Slack</title></head><body><form id=\"signin_form\"></form></body></html>";
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F3/secret.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw(signin_html, "text/html; charset=utf-8"),
            )
            .mount(&server)
            .await;

        // (d) 302 redirect to /signin returns FileAuthRejected even if the landing body has no markers.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F4/redirect.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("location", "/signin?redir=%2Ffiles-pri"),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/signin"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw("<html><body>Welcome</body></html>", "text/html"),
            )
            .mount(&server)
            .await;

        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let api = SlackApi::with_http_client(
            http,
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");

        // In-memory download_file checks.
        let got_attachment = api
            .download_file(&format!("{}/files-pri/T1-F1/export.html", server.uri()))
            .await
            .expect("attachment html should succeed");
        assert_eq!(&got_attachment[..], attachment_html.as_bytes());

        let got_report = api
            .download_file(&format!("{}/files-pri/T1-F2/report.html", server.uri()))
            .await
            .expect("non-signin inline html should succeed");
        assert_eq!(&got_report[..], report_html.as_bytes());

        let err = api
            .download_file(&format!("{}/files-pri/T1-F3/secret.html", server.uri()))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::FileAuthRejected), "{err:?}");

        let err = api
            .download_file(&format!("{}/files-pri/T1-F4/redirect.html", server.uri()))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::FileAuthRejected), "{err:?}");

        // Streamed download_file_to_path checks.
        let dir = std::env::temp_dir().join(format!(
            "slackless-api-html-download-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");

        let n_attachment = api
            .download_file_to_path(
                &format!("{}/files-pri/T1-F1/export.html", server.uri()),
                &dir.join("export.html"),
            )
            .await
            .expect("streamed attachment html should succeed");
        assert_eq!(n_attachment, attachment_html.len() as u64);
        assert_eq!(
            std::fs::read(dir.join("export.html")).expect("read export"),
            attachment_html.as_bytes()
        );

        let n_report = api
            .download_file_to_path(
                &format!("{}/files-pri/T1-F2/report.html", server.uri()),
                &dir.join("report.html"),
            )
            .await
            .expect("streamed non-signin html should succeed");
        assert_eq!(n_report, report_html.len() as u64);
        assert_eq!(
            std::fs::read(dir.join("report.html")).expect("read report"),
            report_html.as_bytes()
        );

        let err = api
            .download_file_to_path(
                &format!("{}/files-pri/T1-F3/secret.html", server.uri()),
                &dir.join("secret.html"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, DownloadError::Api(ApiError::FileAuthRejected)),
            "{err:?}"
        );
        assert!(
            !dir.join("secret.html").exists(),
            "rejected signin html must not be written to disk"
        );

        let err = api
            .download_file_to_path(
                &format!("{}/files-pri/T1-F4/redirect.html", server.uri()),
                &dir.join("redirect.html"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, DownloadError::Api(ApiError::FileAuthRejected)),
            "{err:?}"
        );
        assert!(!dir.join("redirect.html").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_file_rejects_off_origin_sso_idp_html_and_sso_path_redirects() {
        install_default_crypto_provider();
        let slack_server = wiremock::MockServer::start().await;
        let idp_server = wiremock::MockServer::start().await;

        // Off-origin SSO IdP HTML landing page (no Slack signin markers, no Content-Disposition: attachment).
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/app/slack"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
                "<html><head><title>Acme Corp</title></head><body>Okta</body></html>",
                "text/html",
            ))
            .mount(&idp_server)
            .await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F5/sso-idp.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/app/slack", idp_server.uri())),
            )
            .mount(&slack_server)
            .await;

        // Same-origin redirect to `/sso/saml` returning custom corporate HTML.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F6/sso-saml.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(302).insert_header("location", "/sso/saml"),
            )
            .mount(&slack_server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/sso/saml"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_raw(
                "<html><head><title>Acme Corp</title></head><body>SAML</body></html>",
                "text/html",
            ))
            .mount(&slack_server)
            .await;

        // Off-origin attachment download (e.g. CDN/S3 presigned URL with attachment disposition) still succeeds.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/cdn/export.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header(
                        "content-disposition",
                        "attachment; filename=\"export.html\"",
                    )
                    .set_body_raw("<html><body>CDN export</body></html>", "text/html"),
            )
            .mount(&idp_server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F7/cdn.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/cdn/export.html", idp_server.uri())),
            )
            .mount(&slack_server)
            .await;

        // Off-origin binary download without Content-Disposition: attachment must still succeed
        // (non-HTML Content-Type is never treated as an HTML sign-in interstitial).
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/cdn/photo.png"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw(b"\x89PNG\r\n\x1a\n".to_vec(), "image/png"),
            )
            .mount(&idp_server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F8/photo.png"))
            .respond_with(
                wiremock::ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/cdn/photo.png", idp_server.uri())),
            )
            .mount(&slack_server)
            .await;

        // Trusted-origin inline HTML succeeds through download_html_file.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/files-pri/T1-F9/canvas.html"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_raw("<html><body>Canvas doc</body></html>", "text/html"),
            )
            .mount(&slack_server)
            .await;

        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let api = SlackApi::with_http_client(
            http,
            &format!("{}/api/", slack_server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");

        let err = api
            .download_file(&format!(
                "{}/files-pri/T1-F5/sso-idp.html",
                slack_server.uri()
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::FileAuthRejected), "{err:?}");

        let err = api
            .download_html_file(&format!(
                "{}/files-pri/T1-F5/sso-idp.html",
                slack_server.uri()
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::FileAuthRejected), "{err:?}");

        let err = api
            .download_file(&format!(
                "{}/files-pri/T1-F6/sso-saml.html",
                slack_server.uri()
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::FileAuthRejected), "{err:?}");

        let cdn_bytes = api
            .download_file(&format!("{}/files-pri/T1-F7/cdn.html", slack_server.uri()))
            .await
            .expect("off-origin attachment download should succeed");
        assert_eq!(&cdn_bytes[..], b"<html><body>CDN export</body></html>");

        let cdn_html = api
            .download_html_file(&format!("{}/files-pri/T1-F7/cdn.html", slack_server.uri()))
            .await
            .expect("off-origin attachment download_html_file should succeed");
        assert_eq!(cdn_html, "<html><body>CDN export</body></html>");

        let trusted_html = api
            .download_html_file(&format!(
                "{}/files-pri/T1-F9/canvas.html",
                slack_server.uri()
            ))
            .await
            .expect("trusted-origin inline HTML should succeed");
        assert_eq!(trusted_html, "<html><body>Canvas doc</body></html>");

        let png_bytes = api
            .download_file(&format!("{}/files-pri/T1-F8/photo.png", slack_server.uri()))
            .await
            .expect("off-origin binary PNG without attachment header must succeed");
        assert_eq!(&png_bytes[..], b"\x89PNG\r\n\x1a\n");
    }

    #[tokio::test]
    async fn call_raw_json_maps_non_2xx_non_slack_json_to_status_error() {
        install_default_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/dialog.submit"))
            .respond_with(
                wiremock::ResponseTemplate::new(503)
                    .set_body_json(serde_json::json!({"message": "Service Unavailable"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let api = SlackApi::with_http_client(
            http,
            &format!("{}/api/", server.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let err = api
            .dialog_submit("D1", &serde_json::json!({"field": "value"}))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                ApiError::Status {
                    status: 503,
                    ref body,
                } if body.contains("Service Unavailable")
            ),
            "expected ApiError::Status(503), got {err:?}"
        );

        // HTTP 503 carrying Slack's `"ok": false` envelope is still decoded as Slack error.
        let server_slack_err = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/dialog.submit"))
            .respond_with(
                wiremock::ResponseTemplate::new(503)
                    .set_body_json(serde_json::json!({"ok": false, "error": "invalid_auth"})),
            )
            .mount(&server_slack_err)
            .await;
        let api_slack_err = SlackApi::with_http_client(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client"),
            &format!("{}/api/", server_slack_err.uri()),
            "xoxc-test",
            "xoxd-test",
        )
        .expect("api");
        let err = api_slack_err
            .dialog_submit("D1", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.is_auth_expired(), "expected auth expired, got {err:?}");
    }
}
