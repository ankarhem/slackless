//! First-party embedded sign-in: slackless acquires its **own** session.
//!
//! The product's primary acquisition path (`docs/research/api-auth.md`, flow (a) /
//! RECOMMENDATION #1) is an embedded WebKit window pointed at `https://app.slack.com/signin`.
//! Slack renders whatever it demands (email code, CAPTCHA, SSO, 2FA); on success its web client
//! writes `localConfig_v2.teams[<id>].token` into **this webview's** `localStorage`, and sets the
//! `d` cookie in **this webview's** cookie store. We read our own `localConfig_v2` via injected JS
//! and harvest the `d` cookie from the webview cookie store (it is HttpOnly, so it comes from the
//! `WKWebsiteDataStore` API, not `document.cookie`). No credentials from any other app are read,
//! and nothing is decrypted — the webview hands back the cookie in clear.
//!
//! The capture-and-build step ([`capture_sessions`]) is pure and tested here. The window itself
//! ([`embedded_sign_in`], feature `webview`) is a `WKWebView` in an `NSWindow` on macOS and a
//! `wry` webview in a `tao` window elsewhere: an initialization script polls the page's
//! `localConfig_v2` and posts it to the host once it holds an `xoxc-` token; the host then reads
//! `d` from the webview cookie store and hands both to [`capture_sessions`].

use std::fmt;

use serde_json::Value;
#[cfg(any(test, feature = "webview"))]
use slackless_types::endpoints::APP_CLIENT_URL;
use slackless_types::endpoints::WEB_ORIGIN;
use slackless_types::net::is_trusted_slack_host;
use slackless_types::{TeamId, UserId};
use url::Url;

#[cfg(all(feature = "webview", not(target_os = "macos")))]
use crate::error::AuthError;
use crate::error::Result;
use crate::session::Session;

#[cfg(all(feature = "webview", target_os = "macos"))]
mod macos;
#[cfg(all(feature = "webview", target_os = "macos"))]
pub use macos::embedded_sign_in;

/// What to open the embedded sign-in on.
#[derive(Debug, Clone, Default)]
pub struct SignInRequest {
    /// Optional workspace subdomain to deep-link to (`acme` -> `https://acme.slack.com/`); when
    /// `None`, the generic `https://app.slack.com/signin` workspace picker is shown.
    pub workspace_domain: Option<String>,
}

impl SignInRequest {
    /// The page the sign-in window opens on.
    pub fn url(&self) -> String {
        match self
            .workspace_domain
            .as_deref()
            .and_then(domain_url)
            .filter(|url| is_slack_https_url(url))
        {
            Some(url) => url,
            None => format!("{WEB_ORIGIN}/signin"),
        }
    }
}

/// The raw material extracted from the embedded webview after a successful sign-in: the webview's
/// own `localConfig_v2` localStorage value and the `d` cookie read from its cookie store.
#[derive(Clone)]
pub struct WebviewCapture {
    /// The JSON string stored under `localStorage["localConfig_v2"]`.
    pub local_config_v2: String,
    /// The `d` cookie value (`xoxd-…`) from the webview cookie store, already in clear.
    pub d_cookie: String,
}

impl fmt::Debug for WebviewCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebviewCapture")
            .field("local_config_v2", &"[REDACTED]")
            .field("d_cookie", &"[REDACTED]")
            .finish()
    }
}

/// Builds the signed-in [`Session`]s from one [`WebviewCapture`].
///
/// `localConfig_v2` holds every workspace the webview is signed into
/// (`{"teams":{"<id>":{"token":"xoxc-…","url":…,"user_id":…}}}`); each becomes one session paired
/// with the single account-wide `d` cookie. Teams with no token, or whose workspace URL cannot be
/// resolved from the entry, are skipped. Unknown fields are ignored so a shape change elsewhere in
/// the blob never breaks capture (patchability).
pub fn capture_sessions(capture: &WebviewCapture) -> Result<Vec<Session>> {
    let root: Value = serde_json::from_str(&capture.local_config_v2)?;
    let teams = match root.get("teams").and_then(Value::as_object) {
        Some(teams) => teams,
        None => return Ok(Vec::new()),
    };

    let mut sessions = Vec::new();
    for (id, team) in teams {
        let Some(token) = team
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let Some(workspace_url) = team_workspace_url(team) else {
            continue;
        };
        let user_id = team
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        sessions.push(Session::new(
            workspace_url,
            TeamId::from(id.as_str()),
            token,
            capture.d_cookie.clone(),
            UserId::from(user_id),
        ));
    }
    Ok(sessions)
}

/// Resolves a team entry's workspace URL from its `url` field, falling back to `domain`.
///
/// The session's token and `d` cookie go to this URL on every API call, so an entry whose URL is
/// not an `https` Slack URL ([`is_slack_https_url`]) is unroutable.
fn team_workspace_url(team: &Value) -> Option<String> {
    let raw = match team
        .get("url")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        Some(url) => url.to_owned(),
        None => domain_url(
            team.get("domain")
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())?,
        )?,
    };
    if !is_slack_https_url(&raw) {
        return None;
    }
    let parsed = Url::parse(&raw).ok()?;
    let host = parsed.host_str()?;
    Some(format!("https://{host}/"))
}

/// Whether `raw` is an `https` URL on a Slack host: the only pages trusted to hand over a
/// `localConfig_v2`, and the only workspace URLs a captured session's credentials may go to.
fn is_slack_https_url(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url
                .host_str()
                .is_some_and(|h| !h.starts_with('.') && is_trusted_slack_host(h))
    })
}

/// Gates captured sessions against `workspace_domain`:
/// - When `workspace_domain` normalizes to a specific Slack workspace host, returns `sessions`
///   only once at least one captured session matches that host (otherwise returns an empty `Vec`
///   so the sign-in window stays open while Slack redirects through another workspace).
/// - When `workspace_domain` is `None` (or resolves only to a generic Slack origin), returns
///   `sessions` as-is.
#[cfg(any(test, feature = "webview"))]
pub(crate) fn filter_captured_sessions(
    sessions: Vec<Session>,
    workspace_domain: Option<&str>,
) -> Vec<Session> {
    let Some(expected_host) = workspace_domain
        .and_then(domain_url)
        .filter(|url| is_slack_https_url(url))
        .and_then(|url| normalized_host(&url))
        .filter(|host| host != "slack.com" && host != "app.slack.com")
    else {
        return sessions;
    };
    if sessions.iter().any(|session| {
        normalized_host(&session.workspace_url).is_some_and(|host| host == expected_host)
    }) {
        sessions
    } else {
        Vec::new()
    }
}

#[cfg(any(test, feature = "webview"))]
fn normalized_host(raw: &str) -> Option<String> {
    Url::parse(raw)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

/// Whether the embedded sign-in webview may navigate to `url`: blocks `slack:` deep links
/// (case-insensitively) so the launcher never hands off the session to the desktop Slack app.
#[cfg(any(test, feature = "webview"))]
pub(crate) fn is_allowed_navigation_url(url: &str) -> bool {
    !url.trim_start().to_ascii_lowercase().starts_with("slack:")
}

/// Pick the best non-empty Slack `d` session cookie from `(name, domain, value)` entries,
/// preferring an `xoxd-`-prefixed value over any other non-empty cookie.
#[cfg(any(test, feature = "webview"))]
pub(crate) fn select_d_cookie<'a>(
    cookies: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>,
) -> Option<String> {
    let mut fallback: Option<String> = None;
    for (name, domain, value) in cookies {
        if name != "d" || !is_slack_cookie_domain(domain) {
            continue;
        }
        let v = value.trim();
        if v.is_empty() {
            continue;
        }
        if v.starts_with("xoxd-") {
            return Some(v.to_owned());
        }
        if fallback.is_none() {
            fallback = Some(v.to_owned());
        }
    }
    fallback
}

/// `acme` -> `https://acme.slack.com/`; Grid `acme.enterprise` -> `https://acme.enterprise.slack.com/`;
/// a full `*.slack.com` host or `https://*.slack.com/...` URL is normalized cleanly; untrusted
/// hosts, userinfo (`@`), or malformed domain tokens return `None`.
fn domain_url(domain: &str) -> Option<String> {
    let trimmed = domain.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        let parsed = Url::parse(trimmed).ok()?;
        if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
            return None;
        }
        let host = parsed.host_str()?;
        return (!host.starts_with('.') && is_trusted_slack_host(host))
            .then(|| format!("https://{host}/"));
    }
    // Bare workspace subdomain or `*.slack.com` host: reject paths, userinfo, ports, or invalid labels.
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        || trimmed.starts_with('.')
        || trimmed.ends_with('.')
        || trimmed.contains("..")
        || trimmed
            .split('.')
            .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-'))
    {
        return None;
    }
    if lower == "slack.com" || lower.ends_with(".slack.com") {
        Some(format!("https://{trimmed}/"))
    } else {
        Some(format!("https://{trimmed}.slack.com/"))
    }
}

/// Whether a cookie `domain` belongs to Slack (`slack.com` or any subdomain like `.slack.com`).
#[cfg(any(test, feature = "webview"))]
fn is_slack_cookie_domain(domain: &str) -> bool {
    is_trusted_slack_host(domain)
}

/// Builds the initialization script that posts the page's `localConfig_v2` to the host once it
/// holds a token. Re-posts every second so a `d` cookie that lands after the token is still picked
/// up on a later tick.
///
/// Sign-in ends on Slack's "Launching <workspace>" page (`/ssb/redirect`), which hands off to
/// the desktop app and never boots the web client that writes `localConfig_v2`; the script
/// leaves it for the page's web-client link (Slack's own "use Slack in your browser").
#[cfg(any(test, feature = "webview"))]
fn capture_script() -> String {
    format!(
        r#"(() => {{
  let leaving = false;
  setInterval(() => {{
    try {{
      if (!leaving && location.pathname.startsWith("/ssb/redirect")) {{
        leaving = true;
        const web = document.querySelector('a[href*="/client"]');
        location.replace(web ? web.href : "{APP_CLIENT_URL}");
        return;
      }}
      if (!window.location.pathname.startsWith("/client/")) return;
      const config = window.localStorage.getItem("localConfig_v2");
      if (config && config.includes("xoxc-")) window.ipc.postMessage(config);
    }} catch (_) {{}}
  }}, 1000);
}})();"#
    )
}

/// Optional custom user agent for Slack's embedded sign-in webview.
///
/// - macOS (`WKWebView`): omits `Version/… Safari/…` by default, which Slack rejects, so we read
///   the installed Safari version from its `Info.plist`.
/// - Linux (`WebKitGTK`): uses the matching WebKit/Safari UA without touching `/Applications`.
/// - Windows (`WebView2`): returns `None` so Edge WebView2 keeps its own self-updating UA.
#[cfg(feature = "webview")]
fn user_agent() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let version = std::fs::read_to_string("/Applications/Safari.app/Contents/Info.plist")
            .ok()
            .and_then(|plist| plist_string(&plist, "CFBundleShortVersionString"))
            .unwrap_or_else(|| "26.0".to_owned());
        Some(format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/{version} Safari/605.1.15"
        ))
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/26.0 Safari/605.1.15"
                .to_owned(),
        )
    }
    #[cfg(target_os = "windows")]
    {
        None
    }
}

/// The `<string>` value immediately following `key` in an XML property list.
#[cfg(any(test, all(feature = "webview", target_os = "macos")))]
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let (_, after) = plist.split_once(&format!("<key>{key}</key>"))?;
    let value = after.trim_start().strip_prefix("<string>")?;
    let (value, _) = value.split_once("</string>")?;
    Some(value.trim().to_owned())
}

/// Opens the embedded WebKit sign-in window and returns the sessions it captured.
///
/// Runs its own event loop and returns when a session is captured or the window is closed
/// ([`AuthError::SignInCancelled`]). Must be called on the main thread of a process that runs no
/// other UI event loop (front-ends with one run this in a helper process).
#[cfg(all(feature = "webview", not(target_os = "macos")))]
pub fn embedded_sign_in(request: SignInRequest) -> Result<Vec<Session>> {
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::platform::run_return::EventLoopExtRunReturn;
    use tao::window::WindowBuilder;
    use wry::{NewWindowResponse, WebViewBuilder};

    use slackless_types::net::redact_url;

    enum Signal {
        /// A Slack page's `localConfig_v2`, posted by [`capture_script`].
        LocalConfig(String),
        /// A `window.open` (SSO popups): followed in the sign-in window itself.
        Navigate(String),
    }

    let window_error = |e: &dyn std::fmt::Display| AuthError::SignInWindow(e.to_string());
    let mut event_loop = EventLoopBuilder::<Signal>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title("Sign in to Slack")
        .with_inner_size(LogicalSize::new(520.0, 760.0))
        .build(&event_loop)
        .map_err(|e| window_error(&e))?;
    let ipc = event_loop.create_proxy();
    let popups = event_loop.create_proxy();
    let script = capture_script();
    let reported_foreign_page = std::cell::Cell::new(false);
    let mut builder = WebViewBuilder::new()
        // Ephemeral session storage so adding another workspace never reuses prior cookies or
        // localStorage (matching macOS `WKWebsiteDataStore::nonPersistentDataStore`).
        .with_incognito(true)
        .with_url(request.url());
    if let Some(ua) = user_agent() {
        builder = builder.with_user_agent(ua);
    }
    let webview = builder
        .with_initialization_script(&script)
        // The launcher page opens `slack://` links: never hand the session to the desktop app.
        .with_navigation_handler(|url| is_allowed_navigation_url(&url))
        .with_ipc_handler(move |message| {
            // The capture script runs on every page the window visits (navigation stays open for
            // SSO), so only a Slack page may hand over the config its session is built from.
            let page = message.uri().to_string();
            if is_slack_https_url(&page) {
                let _ = ipc.send_event(Signal::LocalConfig(message.into_body()));
            } else if !reported_foreign_page.replace(true) {
                tracing::warn!(
                    page = %redact_url(&page),
                    "ignoring sign-in data posted by a non-Slack page"
                );
            }
        })
        .with_new_window_req_handler(move |url, _| {
            let _ = popups.send_event(Signal::Navigate(url));
            NewWindowResponse::Deny
        })
        .build(&window)
        .map_err(|e| window_error(&e))?;

    let mut outcome = Err(AuthError::SignInCancelled);
    let mut reported_missing_cookie = false;
    event_loop.run_return(|event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(Signal::Navigate(url)) => {
                let _ = webview.load_url(&url);
            }
            Event::UserEvent(Signal::LocalConfig(local_config_v2)) => {
                // `d` is HttpOnly on `.slack.com`: only the cookie store has it. wry's
                // `cookies_for_url` keeps exact-host matches only, so filter the whole store.
                let cookies = webview.cookies().unwrap_or_default();
                let d_cookie = select_d_cookie(cookies.iter().filter_map(|cookie| {
                    Some((cookie.name(), cookie.domain()?, cookie.value()))
                }));
                let Some(d_cookie) = d_cookie else {
                    if !reported_missing_cookie {
                        reported_missing_cookie = true;
                        tracing::warn!(
                            "Slack's web client has a token, but its `d` cookie is not in the cookie store yet"
                        );
                    }
                    return;
                };
                match capture_sessions(&WebviewCapture {
                    local_config_v2,
                    d_cookie,
                }) {
                    Ok(sessions) => {
                        let sessions = filter_captured_sessions(
                            sessions,
                            request.workspace_domain.as_deref(),
                        );
                        if !sessions.is_empty() {
                            outcome = Ok(sessions);
                            *control_flow = ControlFlow::Exit;
                        }
                    }
                    Err(AuthError::Json(err)) => {
                        tracing::debug!(error = %err, "ignoring transient malformed localConfig_v2 during sign-in");
                    }
                    Err(err) => {
                        outcome = Err(err);
                        *control_flow = ControlFlow::Exit;
                    }
                }
            }
            _ => {}
        }
    });
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AuthError;

    fn capture(json: &str) -> WebviewCapture {
        WebviewCapture {
            local_config_v2: json.to_owned(),
            d_cookie: "xoxd-COOKIE/value=".to_owned(),
        }
    }

    #[test]
    fn captures_sessions_from_localconfig() {
        let json = r#"{
            "v": 1,
            "teams": {
                "T111": { "token": "xoxc-111", "url": "https://alpha.slack.com/", "user_id": "U1", "unknown": 7 },
                "T222": { "token": "xoxc-222", "domain": "beta" }
            }
        }"#;
        let mut got = capture_sessions(&capture(json)).unwrap();
        got.sort_by(|a, b| a.team_id.as_str().cmp(b.team_id.as_str()));

        assert_eq!(got.len(), 2);
        assert_eq!(got[0].team_id.as_str(), "T111");
        assert_eq!(got[0].workspace_url, "https://alpha.slack.com/");
        assert_eq!(got[0].xoxc_token, "xoxc-111");
        assert_eq!(got[0].user_id.as_str(), "U1");
        assert_eq!(got[0].d_cookie, "xoxd-COOKIE/value=");
        // `domain` without a dot is expanded to the slack.com host.
        assert_eq!(got[1].workspace_url, "https://beta.slack.com/");
        assert!(got.iter().all(Session::has_secrets));
    }

    #[test]
    fn skips_tokenless_and_unroutable_teams() {
        let json = r#"{
            "teams": {
                "T1": { "token": "", "url": "https://x.slack.com/" },
                "T2": { "url": "https://y.slack.com/" },
                "T3": { "token": "xoxc-3" }
            }
        }"#;
        // T1 has no token, T2 has no token, T3 has no resolvable URL -> all skipped.
        assert!(capture_sessions(&capture(json)).unwrap().is_empty());
    }

    #[test]
    fn capture_only_routes_sessions_to_https_slack_urls() {
        let json = r#"{
            "teams": {
                "T_OK": { "token": "xoxc-ok", "url": "https://acme.slack.com/" },
                "T_EVIL": { "token": "xoxc-evil", "url": "https://evil.example/" },
                "T_HTTP": { "token": "xoxc-http", "url": "http://acme.slack.com/" },
                "T_LOOKALIKE": { "token": "xoxc-look", "url": "https://acme.slack.com.evil.example/" },
                "T_USERINFO": { "token": "xoxc-user", "url": "https://acme.slack.com@evil.example/" },
                "T_DOMAIN": { "token": "xoxc-domain", "domain": "evil.example/" }
            }
        }"#;
        let sessions = capture_sessions(&capture(json)).unwrap();
        let routed: Vec<(&str, &str)> = sessions
            .iter()
            .map(|s| (s.team_id.as_str(), s.workspace_url.as_str()))
            .collect();
        assert_eq!(routed, [("T_OK", "https://acme.slack.com/")]);

        // The same check decides which pages may post their `localConfig_v2` to the host.
        assert!(is_slack_https_url("https://app.slack.com/client/T1"));
        assert!(!is_slack_https_url("https://evil.example/client/T1"));
        assert!(!is_slack_https_url("http://app.slack.com/client/T1"));
        assert!(!is_slack_https_url("about:blank"));
    }

    #[test]
    fn tolerates_missing_teams_object() {
        assert!(
            capture_sessions(&capture(r#"{"other":1}"#))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rejects_non_json() {
        assert!(matches!(
            capture_sessions(&capture("not json")),
            Err(AuthError::Json(_))
        ));
    }

    #[test]
    fn sign_in_url_defaults_to_the_picker_and_expands_domains() {
        let url = |domain: Option<&str>| {
            SignInRequest {
                workspace_domain: domain.map(str::to_owned),
            }
            .url()
        };
        assert_eq!(url(None), "https://app.slack.com/signin");
        assert_eq!(url(Some("")), "https://app.slack.com/signin");
        assert_eq!(url(Some("acme")), "https://acme.slack.com/");
        assert_eq!(
            url(Some("acme.enterprise")),
            "https://acme.enterprise.slack.com/"
        );
        assert_eq!(
            url(Some("acme.enterprise.slack.com")),
            "https://acme.enterprise.slack.com/"
        );
    }

    #[test]
    fn capture_sessions_handles_empty_url_fallback_empty_cookie_and_non_object_entries() {
        let json = r#"{
            "teams": {
                "T1": { "token": "xoxc-1", "url": "", "domain": "acme.enterprise", "user_id": "U1" },
                "T_STR": "not-an-object",
                "T_NUM": 123,
                "T_NULL": null
            }
        }"#;
        let cap = WebviewCapture {
            local_config_v2: json.to_owned(),
            d_cookie: String::new(),
        };
        let sessions = capture_sessions(&cap).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].team_id.as_str(), "T1");
        assert_eq!(
            sessions[0].workspace_url,
            "https://acme.enterprise.slack.com/"
        );
        assert_eq!(sessions[0].d_cookie, "");
        assert!(!sessions[0].has_secrets());
    }

    #[test]
    fn cookie_domain_matching_rejects_lookalike_hosts() {
        assert!(is_slack_cookie_domain("slack.com"));
        assert!(is_slack_cookie_domain(".slack.com"));
        assert!(is_slack_cookie_domain("app.slack.com"));
        assert!(is_slack_cookie_domain("APP.SLACK.COM"));
        assert!(!is_slack_cookie_domain("evilslack.com"));
        assert!(!is_slack_cookie_domain("slack.com.evil.example"));
        assert!(!is_slack_cookie_domain("example.com"));
    }

    #[test]
    fn sign_in_request_url_normalizes_full_urls_and_rejects_untrusted_domains() {
        let req = |d: &str| {
            SignInRequest {
                workspace_domain: Some(d.to_owned()),
            }
            .url()
        };
        assert_eq!(req("acme"), "https://acme.slack.com/");
        assert_eq!(req("https://acme.slack.com/"), "https://acme.slack.com/");
        assert_eq!(
            req("https://acme.enterprise.slack.com/client/T1"),
            "https://acme.enterprise.slack.com/"
        );
        assert_eq!(req("evil.com@attacker.org"), "https://app.slack.com/signin");
    }

    #[test]
    fn reads_a_plist_string_value_without_skipping_non_string_values() {
        let plist = "<dict>\n\t<key>CFBundleName</key>\n\t<string>Safari</string>\n\t\
                     <key>BuildNumber</key>\n\t<integer>42</integer>\n\t\
                     <key>CFBundleShortVersionString</key>\n\t<string>27.2</string>\n</dict>";
        assert_eq!(
            plist_string(plist, "CFBundleShortVersionString").as_deref(),
            Some("27.2")
        );
        assert_eq!(
            plist_string(plist, "CFBundleName").as_deref(),
            Some("Safari")
        );
        assert_eq!(
            plist_string(plist, "BuildNumber"),
            None,
            "non-string value must not bleed into a subsequent key's <string>"
        );
        assert_eq!(plist_string(plist, "Missing"), None);
    }

    #[test]
    fn webview_capture_debug_redacts_secrets_and_script_uses_app_client_url() {
        let cap = WebviewCapture {
            local_config_v2: r#"{"teams":{"T1":{"token":"xoxc-secret-value"}}}"#.to_owned(),
            d_cookie: "xoxd-secret-cookie".to_owned(),
        };
        let dbg = format!("{cap:?}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(!dbg.contains("xoxc-secret-value"), "{dbg}");
        assert!(!dbg.contains("xoxd-secret-cookie"), "{dbg}");

        let script = capture_script();
        assert!(script.contains(APP_CLIENT_URL), "{script}");
    }

    #[test]
    fn cookie_selection_navigation_filter_and_url_hardening_reject_edge_cases() {
        // `select_d_cookie` skips empty cookies and foreign domains, and prefers `xoxd-`.
        assert_eq!(
            select_d_cookie([
                ("d", ".slack.com", ""),
                ("d", "evil.com", "xoxd-evil"),
                ("other", ".slack.com", "xoxd-other"),
                ("d", ".slack.com", "stale-non-xoxd"),
                ("d", "app.slack.com", "xoxd-real-token"),
            ])
            .as_deref(),
            Some("xoxd-real-token")
        );
        assert_eq!(select_d_cookie([("d", ".slack.com", "   ")]), None);

        // Navigation filter blocks `slack:` case-insensitively.
        assert!(!is_allowed_navigation_url("slack://open"));
        assert!(!is_allowed_navigation_url("SLACK://channel?id=C1"));
        assert!(!is_allowed_navigation_url("  Slack://user"));
        assert!(is_allowed_navigation_url("https://acme.slack.com/"));

        // `is_slack_https_url` rejects leading-dot hosts and non-default ports.
        assert!(!is_slack_https_url("https://.slack.com/"));
        assert!(!is_slack_https_url("https://acme.slack.com:8443/"));
        assert!(is_slack_https_url("https://acme.slack.com/"));

        // `domain_url` handles mixed-case scheme and rejects leading/trailing hyphen labels.
        assert_eq!(
            domain_url("Https://acme.slack.com/client").as_deref(),
            Some("https://acme.slack.com/")
        );
        assert_eq!(domain_url("-acme"), None);
        assert_eq!(domain_url("acme-"), None);
        assert_eq!(domain_url("a.-b"), None);
        // Sign-in only ever opens Slack: userinfo or a port on a full URL, another host, or a
        // character no workspace name has are refused; a bare workspace name is its Slack URL.
        for refused in [
            "https://user@acme.slack.com/",
            "https://:secret@acme.slack.com/",
            "https://acme.slack.com:8443/",
            "https://evil.example.com/",
            "acme/evil",
            "acme:8443",
        ] {
            assert_eq!(domain_url(refused), None, "{refused}");
        }
        assert_eq!(
            domain_url("acme").as_deref(),
            Some("https://acme.slack.com/")
        );

        // `team_workspace_url` normalizes non-root URLs (paths/queries) to `https://<host>/`.
        let team_with_path = serde_json::json!({ "url": "https://acme.slack.com/client/T1?foo=1" });
        assert_eq!(
            team_workspace_url(&team_with_path).as_deref(),
            Some("https://acme.slack.com/")
        );
    }

    #[test]
    fn capture_script_gates_local_config_posting_on_client_pathname() {
        let script = capture_script();
        let client_guard = r#"!window.location.pathname.startsWith("/client/")"#;
        let guard_pos = script
            .find(client_guard)
            .expect("capture_script must gate posting on /client/ pathname");
        let storage_pos = script
            .find(r#"window.localStorage.getItem("localConfig_v2")"#)
            .expect("capture_script must read localConfig_v2");
        let post_pos = script
            .find("window.ipc.postMessage(config)")
            .expect("capture_script must post config");
        assert!(
            guard_pos < storage_pos && storage_pos < post_pos,
            "capture_script must return on non-/client/ paths (e.g. /signin) before reading or posting localConfig_v2:\n{script}"
        );
    }

    #[test]
    fn filter_captured_sessions_gates_on_requested_workspace_domain() {
        let only_alpha = capture_sessions(&capture(
            r#"{
                "teams": {
                    "T1": { "token": "xoxc-1", "url": "https://alpha.slack.com/", "user_id": "U1" }
                }
            }"#,
        ))
        .expect("capture alpha");

        // Workspace A alone must be rejected when the caller asked to sign into Workspace B.
        assert!(
            filter_captured_sessions(only_alpha.clone(), Some("beta")).is_empty(),
            "unrelated workspace must not prematurely complete sign-in for beta"
        );
        assert!(
            filter_captured_sessions(only_alpha.clone(), Some("https://beta.slack.com/client/T2"))
                .is_empty()
        );

        // Generic sign-in (None, slack.com, app.slack.com) and case-insensitive matching domain
        // all accept Workspace A.
        assert_eq!(filter_captured_sessions(only_alpha.clone(), None).len(), 1);
        assert_eq!(
            filter_captured_sessions(only_alpha.clone(), Some("https://slack.com")).len(),
            1
        );
        assert_eq!(
            filter_captured_sessions(only_alpha.clone(), Some("https://app.slack.com/client"))
                .len(),
            1
        );
        assert_eq!(filter_captured_sessions(only_alpha, Some("ALPHA")).len(), 1);

        // Once Workspace B is present in localConfig_v2, capture is accepted.
        let alpha_and_beta = capture_sessions(&capture(
            r#"{
                "teams": {
                    "T1": { "token": "xoxc-1", "url": "https://alpha.slack.com/", "user_id": "U1" },
                    "T2": { "token": "xoxc-2", "domain": "beta", "user_id": "U2" }
                }
            }"#,
        ))
        .expect("capture alpha and beta");
        let accepted = filter_captured_sessions(alpha_and_beta, Some("beta"));
        assert_eq!(accepted.len(), 2);
        assert!(
            accepted
                .iter()
                .any(|s| s.workspace_url == "https://beta.slack.com/")
        );
    }
}
