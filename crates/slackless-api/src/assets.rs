//! Credential-free downloads. Public Slack assets (profile photos, bot icons, custom emoji and
//! workspace icons on public CDNs: `avatars.slack-edge.com`, `emoji.slack-edge.com`, gravatar)
//! are buffered by [`AssetClient::get`]; large public files (model weights, release archives)
//! stream to disk through [`AssetClient::download_to_path`]. No token or cookie is sent.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use reqwest::StatusCode;
use reqwest::header::{HeaderValue, RETRY_AFTER};
use tokio::io::AsyncWriteExt as _;
use url::Url;

use crate::client::{
    DEFAULT_REQUEST_TIMEOUT, build_http_client, net_log_enabled, parse_retry_after, proxy_url,
    record_net_log,
};
use crate::{ApiError, DownloadError, Result};

/// Largest body [`AssetClient::get`] buffers. Avatars, emoji, icons and message images are far
/// smaller; the cap keeps a hostile or broken image host from streaming an endless body into the
/// memory of every client that renders it.
const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;
/// Bytes [`stream_to_path`] writes between two progress reports.
const PROGRESS_STEP: u64 = 256 * 1024;
/// Bounded retries on HTTP 429 from public asset CDNs so throttled images recover smoothly
/// without stalling forever.
const MAX_ASSET_RATE_LIMIT_RETRIES: u32 = 2;
/// Floor on a single asset 429 retry wait.
const ASSET_RETRY_AFTER_MIN: Duration = Duration::from_secs(1);
/// Cap on a single asset 429 retry wait.
const ASSET_RETRY_AFTER_MAX: Duration = Duration::from_secs(10);
/// Maximum attempts to create an exclusive `.part` file when an existing entry (or symlink)
/// collides with a candidate name.
const MAX_PART_CREATE_ATTEMPTS: u32 = 64;

static PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// Cheap to clone: the inner `reqwest::Client` is reference-counted.
#[derive(Clone, Debug)]
pub struct AssetClient {
    http: reqwest::Client,
}

impl Default for AssetClient {
    fn default() -> Self {
        Self::new()
    }
}

impl AssetClient {
    /// Creates an asset client honoring [`crate::set_proxy_url`] / `SLACKLESS_PROXY`, browser
    /// User-Agent, and default connect/request timeouts.
    pub fn new() -> Self {
        if let Ok(client) = Self::with_proxy(proxy_url().as_deref()) {
            return client;
        }
        let http = build_http_client(None, DEFAULT_REQUEST_TIMEOUT).unwrap_or_default();
        Self { http }
    }

    /// Creates an asset client with an explicit proxy override (or `None` to use env defaults).
    pub fn with_proxy(proxy: Option<&str>) -> Result<Self> {
        let http = build_http_client(proxy, DEFAULT_REQUEST_TIMEOUT)?;
        Ok(Self { http })
    }

    /// Creates an asset client backed by a caller-configured `reqwest::Client`.
    pub fn with_http_client(http: reqwest::Client) -> Self {
        Self { http }
    }

    /// The body of `url`, which must answer 2xx.
    ///
    /// # Errors
    ///
    /// [`ApiError::BodyTooLarge`] when the body announces or streams more than 32 MiB,
    /// [`ApiError::Status`] for a non-2xx answer, and the URL or transport error otherwise.
    pub async fn get(&self, url: &str) -> Result<Vec<u8>> {
        read_capped(self.send_get(url).await?, MAX_ASSET_BYTES).await
    }

    /// Streams the body of `url`, which must answer 2xx, into `dest` and returns its length.
    /// The body goes to a `.part` file that is renamed over `dest` once complete, so `dest` never
    /// holds a partial body. `on_progress` gets (bytes written, announced length) as the body
    /// starts and every 256 KiB.
    ///
    /// # Errors
    ///
    /// [`DownloadError::Api`] with [`ApiError::BodyTooLarge`] when the body announces or streams
    /// more than `max_bytes`, [`ApiError::Status`] for a non-2xx answer, or the URL or transport
    /// error; [`DownloadError::Write`] when the file cannot be written. A failed download leaves
    /// `dest` as it was and no partial file behind.
    pub async fn download_to_path(
        &self,
        url: &str,
        dest: &Path,
        max_bytes: u64,
        on_progress: impl FnMut(u64, Option<u64>),
    ) -> Result<u64, DownloadError> {
        let response = self.send_get(url).await?;
        stream_to_path(response, dest, max_bytes, on_progress).await
    }

    /// GETs `url`, recording it in the net log; retries boundedly on HTTP 429 honoring
    /// `Retry-After` (clamped to [`ASSET_RETRY_AFTER_MIN`]..=[`ASSET_RETRY_AFTER_MAX`]); any other
    /// non-2xx answer is [`ApiError::Status`].
    async fn send_get(&self, url: &str) -> Result<reqwest::Response> {
        let parsed = Url::parse(url)?;
        let mut attempt = 0;
        loop {
            let started = net_log_enabled().then(Instant::now);
            let response = match self.http.get(parsed.clone()).send().await {
                Ok(resp) => {
                    if let Some(started) = started {
                        record_net_log(
                            "GET",
                            &parsed,
                            Some(resp.status().as_u16()),
                            started.elapsed(),
                            None,
                        );
                    }
                    resp
                }
                Err(err) => {
                    if let Some(started) = started {
                        record_net_log(
                            "GET",
                            &parsed,
                            None,
                            started.elapsed(),
                            Some(err.to_string()),
                        );
                    }
                    return Err(err.into());
                }
            };
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let retry_after = asset_retry_after(response.headers().get(RETRY_AFTER));
                if attempt >= MAX_ASSET_RATE_LIMIT_RETRIES {
                    return Err(ApiError::RateLimited { retry_after });
                }
                attempt += 1;
                tokio::time::sleep(retry_after).await;
                continue;
            }
            if !status.is_success() {
                return Err(ApiError::Status {
                    status: status.as_u16(),
                    body: String::new(),
                });
            }
            return Ok(response);
        }
    }
}

fn asset_retry_after(header: Option<&HeaderValue>) -> Duration {
    parse_retry_after(header).clamp(ASSET_RETRY_AFTER_MIN, ASSET_RETRY_AFTER_MAX)
}

/// A response body that fails with [`ApiError::BodyTooLarge`] as soon as it announces
/// (`Content-Length`) or streams more than `limit` bytes.
struct CappedBody {
    response: reqwest::Response,
    announced: Option<u64>,
    limit: u64,
    received: u64,
}

impl CappedBody {
    fn new(response: reqwest::Response, limit: u64) -> Result<Self> {
        let announced = response.content_length();
        if announced.is_some_and(|len| len > limit) {
            return Err(ApiError::BodyTooLarge { limit });
        }
        Ok(Self {
            response,
            announced,
            limit,
            received: 0,
        })
    }

    /// The next chunk of the body, `None` once it is complete.
    async fn chunk(&mut self) -> Result<Option<Bytes>> {
        let Some(chunk) = self.response.chunk().await? else {
            return Ok(None);
        };
        self.received = self
            .received
            .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if self.received > self.limit {
            return Err(ApiError::BodyTooLarge { limit: self.limit });
        }
        Ok(Some(chunk))
    }
}

/// Buffers `response`'s body, capped like [`CappedBody`].
pub(crate) async fn read_capped(response: reqwest::Response, limit: u64) -> Result<Vec<u8>> {
    let mut body = CappedBody::new(response, limit)?;
    let capacity = body
        .announced
        .map_or(0, |len| usize::try_from(len).unwrap_or(0));
    let mut buf = Vec::with_capacity(capacity);
    while let Some(chunk) = body.chunk().await? {
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Streams `response`'s body, capped like [`CappedBody`], into a `.part` file beside `dest` and
/// renames it over `dest`. The `.part` name is unique per call, so two downloads of one file
/// never write into each other; on any failure it is removed and `dest` is left as it was.
pub(crate) async fn stream_to_path(
    response: reqwest::Response,
    dest: &Path,
    max_bytes: u64,
    on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, DownloadError> {
    stream_to_path_checked(response, dest, max_bytes, 0, |_| Ok(()), on_progress).await
}

/// Candidate `.part` file path beside `dest` for a given PID and sequence number.
fn part_path_for(dest: &Path, pid: u32, seq: u64) -> PathBuf {
    let mut path = dest.as_os_str().to_owned();
    path.push(format!(".{pid}-{seq}.part"));
    PathBuf::from(path)
}

/// Opens a brand-new `.part` file beside `dest` with `O_CREAT | O_EXCL` (`0600` on Unix),
/// skipping any colliding file or symlink so an attacker cannot pre-create a symlink to redirect
/// or clobber a downloaded file.
async fn open_part_file(dest: &Path, part: &mut PartFile) -> std::io::Result<tokio::fs::File> {
    open_part_file_with(dest, part, || PART_SEQ.fetch_add(1, Ordering::Relaxed)).await
}

async fn open_part_file_with(
    dest: &Path,
    part: &mut PartFile,
    mut next_seq: impl FnMut() -> u64,
) -> std::io::Result<tokio::fs::File> {
    let pid = std::process::id();
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);

    for _ in 0..MAX_PART_CREATE_ATTEMPTS {
        let candidate = part_path_for(dest, pid, next_seq());
        match opts.open(&candidate).await {
            Ok(file) => {
                part.path = candidate;
                part.kept = false;
                return Ok(file);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "could not create an exclusive partial download file beside {} after {MAX_PART_CREATE_ATTEMPTS} attempts",
            dest.display()
        ),
    ))
}

/// As [`stream_to_path`], but when `sniff_limit > 0` buffers leading chunks up to at least
/// `sniff_limit` bytes (or EOF) and validates them with `check_prefix` before creating any file on
/// disk.
pub(crate) async fn stream_to_path_checked(
    response: reqwest::Response,
    dest: &Path,
    max_bytes: u64,
    sniff_limit: usize,
    check_prefix: impl FnOnce(&[u8]) -> Result<()>,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, DownloadError> {
    let mut body = CappedBody::new(response, max_bytes)?;
    let mut prefix = Vec::new();
    if sniff_limit > 0 {
        while prefix.len() < sniff_limit {
            let Some(chunk) = body.chunk().await? else {
                break;
            };
            prefix.extend_from_slice(&chunk);
        }
        check_prefix(&prefix)?;
    }
    // Declare `part` before `file` so on error/cancellation `file` drops (closing the OS handle)
    // before `PartFile::drop` removes the `.part` file (required on Windows).
    let mut part = PartFile {
        path: PathBuf::new(),
        kept: true,
    };
    let mut file = open_part_file(dest, &mut part)
        .await
        .map_err(DownloadError::Write)?;
    on_progress(0, body.announced);
    let mut reported = 0;
    if !prefix.is_empty() {
        file.write_all(&prefix)
            .await
            .map_err(DownloadError::Write)?;
        if body.received - reported >= PROGRESS_STEP {
            reported = body.received;
            on_progress(reported, body.announced);
        }
    }
    while let Some(chunk) = body.chunk().await? {
        file.write_all(&chunk).await.map_err(DownloadError::Write)?;
        if body.received - reported >= PROGRESS_STEP {
            reported = body.received;
            on_progress(reported, body.announced);
        }
    }
    file.flush().await.map_err(DownloadError::Write)?;
    drop(file);
    part.rename_to(dest).await.map_err(DownloadError::Write)?;
    Ok(body.received)
}

/// A download's partial file, removed when dropped (a failed or cancelled download) unless
/// [`PartFile::rename_to`] moved it into place.
struct PartFile {
    path: PathBuf,
    kept: bool,
}

impl PartFile {
    async fn rename_to(mut self, dest: &Path) -> std::io::Result<()> {
        tokio::fs::rename(&self.path, dest).await?;
        self.kept = true;
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.kept
            && let Err(err) = std::fs::remove_file(&self.path)
        {
            tracing::warn!(path = %self.path.display(), %err, "could not remove a partial download");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    /// Serves one response streaming `len` body bytes with chunked transfer encoding and no
    /// `Content-Length`, so only a running byte count can stop the reader.
    fn serve_chunked_once(len: usize) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "http://{}/endless.png",
            listener.local_addr().expect("addr")
        );
        std::thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut request = BufReader::new(stream.try_clone()?);
            let mut line = String::new();
            while request.read_line(&mut line)? > 0 && line != "\r\n" {
                line.clear();
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")?;
            let chunk = vec![b'x'; 64 * 1024];
            let mut sent = 0;
            while sent < len {
                let n = chunk.len().min(len - sent);
                write!(stream, "{n:x}\r\n")?;
                stream.write_all(&chunk[..n])?;
                stream.write_all(b"\r\n")?;
                sent += n;
            }
            stream.write_all(b"0\r\n\r\n")
        });
        url
    }

    #[tokio::test]
    async fn get_rejects_bodies_over_the_cap_and_returns_small_ones() {
        let over_cap = usize::try_from(MAX_ASSET_BYTES).expect("cap fits in memory") + 1;
        let server = MockServer::start().await;
        Mock::given(path("/huge.png"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0; over_cap]))
            .mount(&server)
            .await;
        Mock::given(path("/small.png"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PNG!".to_vec()))
            .mount(&server)
            .await;
        Mock::given(path("/photo.jpg"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0xFF; 3 * 1024 * 1024]))
            .mount(&server)
            .await;
        // No proxy lookup: other unit tests toggle the process-wide proxy override.
        let client = AssetClient::with_proxy(None).expect("asset client");
        let too_large = |result: &Result<Vec<u8>>| {
            matches!(
                result,
                Err(ApiError::BodyTooLarge {
                    limit: MAX_ASSET_BYTES
                })
            )
        };

        // Announced too large: refused from the headers, before any body is buffered.
        let announced = client.get(&format!("{}/huge.png", server.uri())).await;
        assert!(too_large(&announced), "{:?}", announced.map(|b| b.len()));

        // No length announced: stopped once the running total passes the cap.
        let streamed = client.get(&serve_chunked_once(over_cap)).await;
        assert!(too_large(&streamed), "{:?}", streamed.map(|b| b.len()));

        let small = client.get(&format!("{}/small.png", server.uri())).await;
        assert_eq!(small.expect("small body"), b"PNG!");

        // A multi-megabyte message image is well within the cap.
        let photo = client.get(&format!("{}/photo.jpg", server.uri())).await;
        assert_eq!(photo.expect("photo").len(), 3 * 1024 * 1024);
    }

    #[tokio::test]
    async fn with_http_client_fetches_through_the_given_client() {
        crate::install_default_crypto_provider();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-workspace",
            reqwest::header::HeaderValue::from_static("acme"),
        );
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .no_proxy()
            .build()
            .expect("client");
        let server = MockServer::start().await;
        Mock::given(path("/icon.png"))
            .and(wiremock::matchers::header("x-workspace", "acme"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PNG!".to_vec()))
            .mount(&server)
            .await;
        let icon = AssetClient::with_http_client(http)
            .get(&format!("{}/icon.png", server.uri()))
            .await;
        assert_eq!(icon.expect("icon through the given client"), b"PNG!");
    }

    #[tokio::test]
    async fn download_to_path_streams_to_disk_and_leaves_nothing_behind_on_failure() {
        let body: Vec<u8> = (0..=255u8).cycle().take(600 * 1024).collect();
        let len = u64::try_from(body.len()).expect("body length");
        let server = MockServer::start().await;
        Mock::given(path("/model.bin"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&server)
            .await;
        let url = format!("{}/model.bin", server.uri());
        let dir =
            std::env::temp_dir().join(format!("slackless-api-download-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dest = dir.join("model.bin");
        let client = AssetClient::with_proxy(None).expect("asset client");

        let mut reports = Vec::new();
        let written = client
            .download_to_path(&url, &dest, len, |done, total| reports.push((done, total)))
            .await
            .expect("download");
        assert_eq!(written, len);
        assert_eq!(std::fs::read(&dest).expect("downloaded file"), body);
        // Progress opens at zero with the announced size, then advances 256 KiB at a time.
        assert_eq!(reports[0], (0, Some(len)));
        assert!(
            reports.len() > 1
                && reports
                    .windows(2)
                    .all(|w| w[1].0 >= w[0].0 + 256 * 1024 && w[1].1 == Some(len)),
            "{reports:?}"
        );

        // An error page, a body announced over the cap, and one streamed past it (aimed at the
        // finished download) all fail without touching `dest` or leaving a partial file behind.
        let missing = client
            .download_to_path(
                &format!("{}/missing.bin", server.uri()),
                &dir.join("missing.bin"),
                len,
                |_, _| {},
            )
            .await;
        assert!(
            matches!(
                missing,
                Err(DownloadError::Api(ApiError::Status { status: 404, .. }))
            ),
            "{missing:?}"
        );
        let too_large = |result: &Result<u64, DownloadError>| {
            matches!(
                result,
                Err(DownloadError::Api(ApiError::BodyTooLarge { .. }))
            )
        };
        let announced = client
            .download_to_path(&url, &dir.join("other.bin"), len - 1, |_, _| {})
            .await;
        assert!(too_large(&announced), "{announced:?}");
        let streamed = client
            .download_to_path(&serve_chunked_once(body.len() + 1), &dest, len, |_, _| {})
            .await;
        assert!(too_large(&streamed), "{streamed:?}");
        assert_eq!(std::fs::read(&dest).expect("earlier download"), body);
        let names: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .map(|entry| entry.expect("dir entry").file_name())
            .collect();
        assert_eq!(names, ["model.bin"]);

        // Net-log capture on AssetClient::get records both HTTP 200 and transport errors.
        struct NetLogReset(bool);
        impl Drop for NetLogReset {
            fn drop(&mut self) {
                crate::set_net_log_enabled(self.0);
            }
        }
        let _reset = NetLogReset(crate::net_log_enabled());
        crate::clear_net_log();
        crate::set_net_log_enabled(true);
        let ok_bytes = client.get(&url).await.expect("asset get with net log");
        assert_eq!(ok_bytes.len() as u64, len);
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        assert!(
            client
                .get(&format!("http://{dead_addr}/offline.bin"))
                .await
                .is_err()
        );
        let entries = crate::net_log_snapshot();
        assert!(
            entries.iter().any(|e| e.status == Some(200)),
            "net log must record 200 AssetClient GET: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.status.is_none() && e.error.is_some()),
            "net log must record failed AssetClient GET: {entries:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn asset_retry_after_clamps_between_floor_and_cap() {
        assert_eq!(
            asset_retry_after(Some(&HeaderValue::from_static("0"))),
            ASSET_RETRY_AFTER_MIN
        );
        assert_eq!(
            asset_retry_after(Some(&HeaderValue::from_static("3"))),
            Duration::from_secs(3)
        );
        assert_eq!(
            asset_retry_after(Some(&HeaderValue::from_static("60"))),
            ASSET_RETRY_AFTER_MAX
        );
        assert_eq!(asset_retry_after(None), Duration::from_secs(5));
        assert_eq!(
            asset_retry_after(Some(&HeaderValue::from_static("not-a-date"))),
            Duration::from_secs(5)
        );
    }

    #[tokio::test]
    async fn get_retries_http_429_and_recovers_or_returns_rate_limited() {
        let server = MockServer::start().await;
        Mock::given(path("/throttled.png"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(path("/throttled.png"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PNG!".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let total_attempts = u64::from(MAX_ASSET_RATE_LIMIT_RETRIES) + 1;
        Mock::given(path("/always-429.png"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .expect(total_attempts)
            .mount(&server)
            .await;

        let client = AssetClient::with_proxy(None).expect("asset client");
        let recovered = client
            .get(&format!("{}/throttled.png", server.uri()))
            .await
            .expect("asset get should recover after bounded 429 retries");
        assert_eq!(recovered, b"PNG!");

        let exhausted = client
            .get(&format!("{}/always-429.png", server.uri()))
            .await
            .expect_err("persistent 429 must fail after bounded retries");
        assert!(
            matches!(
                exhausted,
                ApiError::RateLimited { retry_after } if retry_after == ASSET_RETRY_AFTER_MIN
            ),
            "expected RateLimited with floor wait, got {exhausted:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn download_file_to_path_creates_0600_file_and_avoids_part_symlink_overwrite() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        struct CleanupDir(PathBuf);
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir =
            std::env::temp_dir().join(format!("slackless-api-part-excl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test temp dir");
        let _cleanup = CleanupDir(dir.clone());

        let sentinel = dir.join("sentinel.txt");
        std::fs::write(&sentinel, b"untouched-sentinel").expect("write sentinel");

        // 1. Deterministic check: colliding symlinks (both live and dangling) at `.part` paths are
        // skipped via `O_CREAT | O_EXCL` with `0600` permissions, and exhausting all attempts
        // returns `AlreadyExists` without touching or unlinking the pre-existing symlinks.
        let pid = std::process::id();
        let unit_dest = dir.join("unit.bin");
        let live_link = part_path_for(&unit_dest, pid, 1000);
        let dangling_link = part_path_for(&unit_dest, pid, 1001);
        symlink(&sentinel, &live_link).expect("create live symlink");
        symlink(dir.join("nonexistent-target"), &dangling_link).expect("create dangling symlink");

        let mut next = 1000u64;
        let mut part = PartFile {
            path: PathBuf::new(),
            kept: true,
        };
        let file = open_part_file_with(&unit_dest, &mut part, || {
            let seq = next;
            next += 1;
            seq
        })
        .await
        .expect("should skip colliding symlinks and open exclusive part file");
        assert_eq!(part.path, part_path_for(&unit_dest, pid, 1002));
        assert!(!part.kept);
        let part_mode = std::fs::metadata(&part.path)
            .expect("part metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(part_mode, 0o600, "part file must be created 0600");
        drop(file);
        drop(part);
        assert!(
            !part_path_for(&unit_dest, pid, 1002).exists(),
            "dropping PartFile must remove the created part file"
        );
        assert_eq!(
            std::fs::read(&sentinel).expect("sentinel after unit check"),
            b"untouched-sentinel"
        );
        assert!(std::fs::symlink_metadata(&live_link).is_ok());
        assert!(std::fs::symlink_metadata(&dangling_link).is_ok());

        let mut exhausted_part = PartFile {
            path: PathBuf::new(),
            kept: true,
        };
        let err = open_part_file_with(&unit_dest, &mut exhausted_part, || 1000)
            .await
            .expect_err("all colliding attempts must fail with AlreadyExists");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(
            exhausted_part.kept,
            "failed open must not arm PartFile drop against pre-existing symlink"
        );
        drop(exhausted_part);
        assert!(
            std::fs::symlink_metadata(&live_link).is_ok(),
            "pre-existing symlink must remain untouched after failed open"
        );

        // 2. End-to-end check through `SlackApi::download_file_to_path`: pre-create symlinks
        // across upcoming sequence numbers, verify output is `0600` and sentinel is untouched.
        crate::install_default_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(path("/files-pri/T1-F1/secret.txt"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(b"private-slack-payload".to_vec()),
            )
            .mount(&server)
            .await;

        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let api = crate::SlackApi::with_http_client(http, &server.uri(), "xoxc-test", "xoxd-test")
            .expect("slack api");
        let dest = dir.join("secret.txt");
        let start_seq = PART_SEQ.load(Ordering::Relaxed);
        let precreated: Vec<PathBuf> = (start_seq..start_seq + 16)
            .map(|seq| {
                let link = part_path_for(&dest, pid, seq);
                symlink(&sentinel, &link).expect("precreate part symlink");
                link
            })
            .collect();

        let written = api
            .download_file_to_path(
                &format!("{}/files-pri/T1-F1/secret.txt", server.uri()),
                &dest,
            )
            .await
            .expect("download_file_to_path must succeed past colliding symlinks");
        assert_eq!(written, b"private-slack-payload".len() as u64);
        assert_eq!(
            std::fs::read(&dest).expect("downloaded file"),
            b"private-slack-payload"
        );
        let dest_mode = std::fs::metadata(&dest)
            .expect("dest metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dest_mode, 0o600, "downloaded file must have 0600 mode");
        assert_eq!(
            std::fs::read(&sentinel).expect("sentinel after download"),
            b"untouched-sentinel",
            "download_file_to_path must never write through a pre-existing .part symlink"
        );
        for link in &precreated {
            assert!(
                std::fs::symlink_metadata(link).is_ok(),
                "pre-existing symlink {} must not be overwritten or unlinked",
                link.display()
            );
        }
    }
}
