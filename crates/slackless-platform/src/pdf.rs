//! Offscreen HTML-to-PDF rendering behind a platform capability boundary.
//!
//! - macOS: renders in an offscreen `WKWebView` (non-persistent data store, JavaScript disabled,
//!   strict CSP blocking remote subresources, navigation allowlist, bounded timeout; main thread
//!   only).
//! - Other platforms: reports [`is_supported`] as `false` and returns an error.

/// Strict Content-Security-Policy injected into every HTML document rendered to PDF:
/// - `default-src 'none'` blocks scripts, frames, XHR/fetch, objects, media, and external sheets.
/// - `style-src 'unsafe-inline'` preserves inline `<style>` blocks (e.g. canvas print CSS).
/// - `img-src data:` and `font-src data:` allow embedded inline assets while blocking remote URLs
///   (preventing SSRF and tracking pixels).
/// - `base-uri 'none'` prevents `<base>` hijacking.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const PDF_CSP_META: &str = concat!(
    "<meta http-equiv=\"Content-Security-Policy\" content=\"",
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; base-uri 'none';",
    "\" />"
);

fn is_tag_name_delimiter(b: Option<u8>) -> bool {
    matches!(
        b,
        Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'\x0c')
    )
}

fn scan_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    let mut quote: Option<u8> = None;
    while j < bytes.len() {
        let b = bytes[j];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(j + 1),
            None => {}
        }
        j += 1;
    }
    None
}

/// Find the byte index immediately after the closing `>` of the first opening `<tag ...>` outside
/// HTML comments and quoted tag attributes (ASCII case-insensitive). When searching for `"head"`,
/// stops if an opening `<body>` tag is encountered so CSP is never injected inside `<body>`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn find_opening_tag_end(html: &str, tag: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let tag_bytes = tag.as_bytes();
    let stop_at_body = tag.eq_ignore_ascii_case("head");
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // Skip HTML comments so `<!-- <head> -->` cannot swallow the injected CSP meta tag.
        if bytes[i..].starts_with(b"<!--") {
            if let Some(rel) = html[i + 4..].find("-->") {
                i = i + 4 + rel + 3;
                continue;
            }
            return None;
        }
        let name_start = i + 1;
        let name_end = name_start + tag_bytes.len();
        if name_end <= bytes.len()
            && bytes[name_start..name_end].eq_ignore_ascii_case(tag_bytes)
            && is_tag_name_delimiter(bytes.get(name_end).copied())
        {
            return scan_tag_end(bytes, name_end);
        }
        if stop_at_body {
            let body_end = name_start + 4;
            if body_end <= bytes.len()
                && bytes[name_start..body_end].eq_ignore_ascii_case(b"body")
                && is_tag_name_delimiter(bytes.get(body_end).copied())
            {
                return None;
            }
        }
        // Skip past the entire non-matching tag (respecting quoted attributes) so `<html
        // data-x="<head>">` cannot spoof a `<head>` tag inside an attribute value.
        i = scan_tag_end(bytes, name_start)?;
    }
    None
}

/// Inject a strict Content-Security-Policy `<meta>` tag at the start of `<head>` (or synthesize a
/// `<head>` wrapper if absent) so WebKit blocks all remote subresources while keeping inline CSS
/// and `data:` assets working.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn harden_html_for_pdf(html: &str) -> String {
    if let Some(pos) = find_opening_tag_end(html, "head") {
        let mut out = String::with_capacity(html.len() + PDF_CSP_META.len() + 1);
        out.push_str(&html[..pos]);
        out.push('\n');
        out.push_str(PDF_CSP_META);
        out.push_str(&html[pos..]);
        return out;
    }
    if let Some(pos) =
        find_opening_tag_end(html, "html").or_else(|| find_opening_tag_end(html, "!doctype"))
    {
        let mut out = String::with_capacity(html.len() + PDF_CSP_META.len() + 14);
        out.push_str(&html[..pos]);
        out.push_str("<head>");
        out.push_str(PDF_CSP_META);
        out.push_str("</head>");
        out.push_str(&html[pos..]);
        return out;
    }
    format!("<head>{PDF_CSP_META}</head>{html}")
}

/// Allowlist for `WKNavigationDelegate` during offscreen PDF rendering: only the initial
/// `about:blank` document loaded via `loadHTMLString:baseURL:` is permitted. Inline `data:`
/// subresources (`<img src="data:...">`, `@font-face`) are governed by `PDF_CSP_META` and never
/// trigger top-level navigation; rejecting `data:` navigations prevents `<meta http-equiv="refresh"
/// content="0;url=data:text/html,...">` from escaping the injected CSP.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_allowed_pdf_navigation_url(url: &str) -> bool {
    url.trim().eq_ignore_ascii_case("about:blank")
}

/// Whether the current platform supports native offscreen HTML-to-PDF rendering.
pub const fn is_supported() -> bool {
    cfg!(target_os = "macos")
}

/// Render `html` to PDF bytes using the OS web engine.
///
/// # Errors
///
/// Returns an error if PDF rendering is unsupported on this platform, called off the main thread
/// on macOS, or if WebKit fails or times out while rendering the page.
pub async fn render_html_to_pdf(html: &str) -> std::result::Result<Vec<u8>, String> {
    imp::render_pdf(html).await
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::Cell;
    use std::time::Duration;

    use block2::{DynBlock, RcBlock};
    use dispatch2::{DispatchQoS, DispatchQueue, DispatchTime, GlobalQueueIdentifier};
    use futures::channel::oneshot;
    use futures::future::Either;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_foundation::{NSData, NSError, NSPoint, NSRect, NSSize, NSString};
    use objc2_web_kit::{
        WKNavigation, WKNavigationActionPolicy, WKNavigationDelegate, WKWebView,
        WKWebViewConfiguration, WKWebsiteDataStore,
    };

    use super::{harden_html_for_pdf, is_allowed_pdf_navigation_url};

    type Pdf = Result<Vec<u8>, String>;

    /// How wide WebKit lays the page out: Letter paper's 8.5 inches at CSS's 96 px per inch.
    const PAGE_WIDTH: f64 = 816.0;

    /// Upper bound on waiting for WebKit to finish loading and rasterizing a PDF page.
    const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(15);

    const NO_PDF: &str = "WebKit made no PDF";
    const PDF_TIMEOUT_ERR: &str = "PDF rendering timed out";

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements, and `PdfPage` does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = Cell<Option<oneshot::Sender<Pdf>>>]
        struct PdfPage;

        // SAFETY: `NSObjectProtocol` asks for nothing beyond what `NSObject` already implements.
        unsafe impl NSObjectProtocol for PdfPage {}

        // SAFETY: each method has the selector and signature `WKNavigationDelegate` declares.
        unsafe impl WKNavigationDelegate for PdfPage {
            #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
            fn decide_policy_for_navigation_action(
                &self,
                _web_view: &WKWebView,
                action: &AnyObject,
                decision_handler: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
            ) {
                // SAFETY: `action` is the live `WKNavigationAction` WebKit passes on the main
                // thread; `shouldPerformDownload` returns `BOOL`, `request` returns
                // `NSURLRequest*`, `URL` returns nullable `NSURL*`, and `absoluteString` returns
                // nullable `NSString*`.
                let allowed = unsafe {
                    let download: bool = msg_send![action, shouldPerformDownload];
                    if download {
                        false
                    } else {
                        let request: Option<Retained<AnyObject>> = msg_send![action, request];
                        let url: Option<Retained<AnyObject>> = match request {
                            Some(req) => msg_send![&*req, URL],
                            None => None,
                        };
                        let abs: Option<Retained<NSString>> = match url {
                            Some(u) => msg_send![&*u, absoluteString],
                            None => None,
                        };
                        abs.is_some_and(|s| is_allowed_pdf_navigation_url(&s.to_string()))
                    }
                };
                decision_handler.call((if allowed {
                    WKNavigationActionPolicy::Allow
                } else {
                    WKNavigationActionPolicy::Cancel
                },));
            }

            #[unsafe(method(webView:didFinishNavigation:))]
            fn did_finish_navigation(
                &self,
                web_view: &WKWebView,
                _navigation: Option<&WKNavigation>,
            ) {
                let Some(done) = self.ivars().take() else {
                    return;
                };
                let done = Cell::new(Some(done));
                let made = RcBlock::new(move |data: *mut NSData, error: *mut NSError| {
                    // SAFETY: WebKit passes the PDF or the error, each null or valid for this call.
                    let pdf = match unsafe { (data.as_ref(), error.as_ref()) } {
                        (Some(data), _) => Ok(data.to_vec()),
                        (None, Some(error)) => Err(error.localizedDescription().to_string()),
                        (None, None) => Err(NO_PDF.to_owned()),
                    };
                    deliver(done.take(), pdf);
                });
                // SAFETY: `web_view` is the live view WebKit reports on, on the main thread, where
                // WebKit also calls `made`. Without a configuration it draws the whole page.
                unsafe { web_view.createPDFWithConfiguration_completionHandler(None, &made) };
            }

            #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
            fn did_fail_provisional_navigation(
                &self,
                _web_view: &WKWebView,
                _navigation: Option<&WKNavigation>,
                error: &NSError,
            ) {
                deliver(
                    self.ivars().take(),
                    Err(error.localizedDescription().to_string()),
                );
            }

            #[unsafe(method(webView:didFailNavigation:withError:))]
            fn did_fail_navigation(
                &self,
                _web_view: &WKWebView,
                _navigation: Option<&WKNavigation>,
                error: &NSError,
            ) {
                deliver(
                    self.ivars().take(),
                    Err(error.localizedDescription().to_string()),
                );
            }

            #[unsafe(method(webViewWebContentProcessDidTerminate:))]
            fn web_content_process_did_terminate(&self, _web_view: &WKWebView) {
                deliver(
                    self.ivars().take(),
                    Err("WebKit's page process quit".to_owned()),
                );
            }
        }
    );

    impl PdfPage {
        fn new(mtm: MainThreadMarker, done: oneshot::Sender<Pdf>) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(Cell::new(Some(done)));
            // SAFETY: `NSObject`'s `init` on a freshly allocated subclass instance.
            unsafe { msg_send![super(this), init] }
        }
    }

    /// RAII cleanup guard ensuring `stopLoading()` and `setNavigationDelegate(None)` always run
    /// on completion, timeout, or future cancellation/drop.
    struct WebViewGuard {
        web_view: Retained<WKWebView>,
        page: Retained<PdfPage>,
    }

    impl Drop for WebViewGuard {
        fn drop(&mut self) {
            let _ = self.page.ivars().take();
            // SAFETY: `WebViewGuard` is `!Send` (`WKWebView` is `MainThreadOnly`), so `drop`
            // runs on the main thread while `web_view` and `page` are live.
            unsafe {
                self.web_view.stopLoading();
                self.web_view.setNavigationDelegate(None);
            }
        }
    }

    fn deliver(done: Option<oneshot::Sender<Pdf>>, pdf: Pdf) {
        if let Some(done) = done {
            let _ = done.send(pdf);
        }
    }

    pub(super) async fn await_pdf_with_timeout(
        pdf: oneshot::Receiver<Pdf>,
        timeout: Duration,
    ) -> Pdf {
        let (timeout_tx, timeout_rx) = oneshot::channel::<()>();
        let delta_ns = i64::try_from(timeout.as_nanos()).unwrap_or(i64::MAX);
        let when = DispatchTime::NOW.time(delta_ns);
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::Utility,
        ));
        let _ = queue.after(when, move || {
            let _ = timeout_tx.send(());
        });
        match futures::future::select(pdf, timeout_rx).await {
            Either::Left((pdf, _)) => pdf.unwrap_or_else(|_| Err(NO_PDF.to_owned())),
            Either::Right((_, _)) => Err(PDF_TIMEOUT_ERR.to_owned()),
        }
    }

    pub(super) async fn render_pdf(html: &str) -> Pdf {
        let mtm = MainThreadMarker::new().ok_or("WebKit only runs on the main thread")?;
        let hardened_html = harden_html_for_pdf(html);
        let (done, pdf) = oneshot::channel();
        let page = PdfPage::new(mtm, done);
        // SAFETY: WebKit set up on the main thread (`mtm`), with live objects of the types each call
        // expects. The view holds `page` weakly; `guard` keeps both alive until completion,
        // timeout, or cancellation and calls `stopLoading()` + `setNavigationDelegate(None)`.
        let guard = unsafe {
            let configuration = WKWebViewConfiguration::new(mtm);
            configuration.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
            let prefs: Option<Retained<AnyObject>> =
                msg_send![&*configuration, defaultWebpagePreferences];
            if let Some(prefs) = prefs {
                let _: () = msg_send![&*prefs, setAllowsContentJavaScript: false];
                let _: () = msg_send![&*configuration, setDefaultWebpagePreferences: &*prefs];
            }
            let frame = NSRect::new(NSPoint::ZERO, NSSize::new(PAGE_WIDTH, 1.0));
            let web_view =
                WKWebView::initWithFrame_configuration(mtm.alloc(), frame, &configuration);
            web_view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*page)));
            web_view.loadHTMLString_baseURL(&NSString::from_str(&hardened_html), None);
            WebViewGuard { web_view, page }
        };
        let result = await_pdf_with_timeout(pdf, PDF_RENDER_TIMEOUT).await;
        drop(guard);
        result
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub(super) async fn render_pdf(_html: &str) -> Result<Vec<u8>, String> {
        Err("PDF export is not supported on this platform".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_capability_and_off_main_thread_guard() {
        assert_eq!(is_supported(), cfg!(target_os = "macos"));
        // Running on a freshly spawned worker thread is never the main thread on macOS,
        // and returns unsupported on non-macOS — either way it fails cleanly without panicking.
        let res = std::thread::spawn(|| {
            futures::executor::block_on(render_html_to_pdf("<html><body>hi</body></html>"))
        })
        .join()
        .expect("worker thread");
        let err = res.expect_err("off-main-thread / unsupported render must error");
        assert!(!err.is_empty());
    }

    #[test]
    fn csp_hardening_injects_strict_policy_without_breaking_inline_css_or_data_images() {
        // Matches `canvas_to_printable_html`'s layout (including `<header>` in `<body>`).
        let printable = "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\" />\n\
            <style>body { color: #1d1c1d; }</style>\n</head>\n<body>\n\
            <header class=\"doc-header\"><h1>Plan</h1></header>\n\
            <img src=\"data:image/png;base64,AA==\" />\n\
            <img src=\"https://evil.example/track.png\" />\n</body>\n</html>";
        let hardened = harden_html_for_pdf(printable);
        let head_end = hardened.find("</head>").expect("closing </head>");
        let csp_pos = hardened.find(PDF_CSP_META).expect("injected CSP meta tag");
        let style_pos = hardened.find("<style>").expect("inline style preserved");
        assert!(
            csp_pos < style_pos && style_pos < head_end,
            "CSP must sit inside <head> before <style>: {hardened}"
        );
        assert!(hardened.contains("default-src 'none';"));
        assert!(hardened.contains("style-src 'unsafe-inline';"));
        assert!(hardened.contains("img-src data:;"));
        assert!(hardened.contains("font-src data:;"));
        assert!(hardened.contains("<img src=\"data:image/png;base64,AA==\" />"));
        assert!(hardened.contains("<header class=\"doc-header\"><h1>Plan</h1></header>"));

        // Uppercase `<HEAD>` with attributes.
        let upper = "<HTML><HEAD data-a=\"1\"><title>T</title></HEAD><BODY>ok</BODY></HTML>";
        let hardened_upper = harden_html_for_pdf(upper);
        assert!(
            hardened_upper.starts_with(&format!("<HTML><HEAD data-a=\"1\">\n{PDF_CSP_META}")),
            "got: {hardened_upper}"
        );

        // Commented `<head>` at both offset 0 and non-zero offset (and adjacent `<!-- --><head>`).
        let commented = "<!-- <head> --><html><head><title>x</title></head><body>ok</body></html>";
        let hardened_commented = harden_html_for_pdf(commented);
        let comment_end = hardened_commented.find("-->").expect("comment terminator");
        let real_csp = hardened_commented
            .find(PDF_CSP_META)
            .expect("CSP injected outside comment");
        assert!(
            real_csp > comment_end,
            "CSP must be injected after HTML comment: {hardened_commented}"
        );
        let offset_comment = "  <!-- <head> --><html><!-- --><head></head><body>ok</body></html>";
        assert_eq!(
            harden_html_for_pdf(offset_comment),
            format!(
                "  <!-- <head> --><html><!-- --><head>\n{PDF_CSP_META}</head><body>ok</body></html>"
            )
        );
        let short_comment = "  <!--a--><head></head>";
        assert_eq!(
            harden_html_for_pdf(short_comment),
            format!("  <!--a--><head>\n{PDF_CSP_META}</head>")
        );
        let tight_comment = "<!--<head>--><head></head>";
        assert_eq!(
            harden_html_for_pdf(tight_comment),
            format!("<!--<head>--><head>\n{PDF_CSP_META}</head>")
        );

        // Tag-name prefix collisions (`<header>` before `<head>`, `<bodyguard>` before `<head>`).
        let header_before_head =
            "<html><header>H</header><bodyguard></bodyguard><head></head></html>";
        assert_eq!(
            harden_html_for_pdf(header_before_head),
            format!(
                "<html><header>H</header><bodyguard></bodyguard><head>\n{PDF_CSP_META}</head></html>"
            )
        );

        // Unclosed tag at EOF does not panic and falls back to prepending `<head>`.
        assert_eq!(
            harden_html_for_pdf("<head"),
            format!("<head>{PDF_CSP_META}</head><head")
        );
        assert_eq!(
            harden_html_for_pdf("<html><head attr=\"unterminated"),
            format!("<html><head>{PDF_CSP_META}</head><head attr=\"unterminated")
        );

        // Document without `<head>` gets a synthesized `<head>` right after `<html>`.
        let no_head = "<html><body><header>H</header></body></html>";
        let hardened_no_head = harden_html_for_pdf(no_head);
        assert!(
            hardened_no_head.starts_with(&format!("<html><head>{PDF_CSP_META}</head><body>")),
            "got: {hardened_no_head}"
        );

        // `<head>` spoofed inside a quoted attribute or inside `<body>` must not trap CSP.
        let spoofed_attr = "<html data-x=\"<head>\"><body>hi</body></html>";
        assert_eq!(
            harden_html_for_pdf(spoofed_attr),
            format!("<html data-x=\"<head>\"><head>{PDF_CSP_META}</head><body>hi</body></html>")
        );
        let in_body = "<html><body><textarea><head></textarea></body></html>";
        assert_eq!(
            harden_html_for_pdf(in_body),
            format!(
                "<html><head>{PDF_CSP_META}</head><body><textarea><head></textarea></body></html>"
            )
        );

        // Bare fragment without `<html>` or `<head>` gets a prepended `<head>`.
        let fragment = "<p>hello</p>";
        assert_eq!(
            harden_html_for_pdf(fragment),
            format!("<head>{PDF_CSP_META}</head><p>hello</p>")
        );
    }

    #[test]
    fn navigation_url_allowlist_allows_local_and_rejects_remote_or_script_urls() {
        for allowed in ["about:blank", "ABOUT:BLANK", "  about:blank  "] {
            assert!(
                is_allowed_pdf_navigation_url(allowed),
                "expected allowed PDF navigation URL: {allowed:?}"
            );
        }

        for rejected in [
            "data:text/html,<h1>hi</h1>",
            "DATA:image/png;base64,AAAA",
            "http://example.com",
            "https://example.com/pixel.png",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "ftp://example.com/file",
            "slack://open",
            "about:blank/extra",
            "about:srcdoc",
            "data",
            "",
            "   ",
        ] {
            assert!(
                !is_allowed_pdf_navigation_url(rejected),
                "expected rejected PDF navigation URL: {rejected:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pdf_render_await_times_out_promptly_and_returns_completed_bytes() {
        use std::time::{Duration, Instant};

        // Fast completion returns PDF bytes immediately.
        let (tx, rx) = futures::channel::oneshot::channel();
        tx.send(Ok(b"%PDF-1.4".to_vec())).expect("send pdf");
        let bytes =
            futures::executor::block_on(imp::await_pdf_with_timeout(rx, Duration::from_secs(2)))
                .expect("completed PDF must succeed");
        assert_eq!(bytes, b"%PDF-1.4");

        // Hung channel times out promptly instead of blocking forever.
        let (_tx, rx) = futures::channel::oneshot::channel();
        let started = Instant::now();
        let err =
            futures::executor::block_on(imp::await_pdf_with_timeout(rx, Duration::from_millis(50)))
                .expect_err("hung PDF render must time out");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            started.elapsed()
        );
    }
}
