//! Offscreen HTML-to-PDF rendering behind a platform capability boundary.
//!
//! - macOS: renders in an offscreen `WKWebView` (non-persistent data store; main thread only).
//! - Other platforms: reports [`is_supported`] as `false` and returns an error.

/// Whether the current platform supports native offscreen HTML-to-PDF rendering.
pub const fn is_supported() -> bool {
    cfg!(target_os = "macos")
}

/// Render `html` to PDF bytes using the OS web engine.
///
/// # Errors
///
/// Returns an error if PDF rendering is unsupported on this platform, called off the main thread
/// on macOS, or if WebKit fails to render the page.
pub async fn render_html_to_pdf(html: &str) -> std::result::Result<Vec<u8>, String> {
    imp::render_pdf(html).await
}

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::Cell;

    use block2::RcBlock;
    use futures::channel::oneshot;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_foundation::{NSData, NSError, NSPoint, NSRect, NSSize, NSString};
    use objc2_web_kit::{
        WKNavigation, WKNavigationDelegate, WKWebView, WKWebViewConfiguration, WKWebsiteDataStore,
    };

    type Pdf = Result<Vec<u8>, String>;

    /// How wide WebKit lays the page out: Letter paper's 8.5 inches at CSS's 96 px per inch.
    const PAGE_WIDTH: f64 = 816.0;

    const NO_PDF: &str = "WebKit made no PDF";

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

    fn deliver(done: Option<oneshot::Sender<Pdf>>, pdf: Pdf) {
        if let Some(done) = done {
            let _ = done.send(pdf);
        }
    }

    pub(super) async fn render_pdf(html: &str) -> Pdf {
        let mtm = MainThreadMarker::new().ok_or("WebKit only runs on the main thread")?;
        let (done, pdf) = oneshot::channel();
        let page = PdfPage::new(mtm, done);
        // SAFETY: WebKit set up on the main thread (`mtm`), with live objects of the types each call
        // expects. The view holds `page` weakly; both live until the PDF is made, below.
        let _web_view = unsafe {
            let configuration = WKWebViewConfiguration::new(mtm);
            configuration.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm));
            let frame = NSRect::new(NSPoint::ZERO, NSSize::new(PAGE_WIDTH, 1.0));
            let web_view =
                WKWebView::initWithFrame_configuration(mtm.alloc(), frame, &configuration);
            web_view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*page)));
            web_view.loadHTMLString_baseURL(&NSString::from_str(html), None);
            web_view
        };
        pdf.await.unwrap_or_else(|_| Err(NO_PDF.to_owned()))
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
}
