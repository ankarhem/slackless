//! Secondary windows the app keeps at most one of: Preferences, the huddle pop-out and the
//! floating huddle controls.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

/// One such window. GPUI builds a window on a later tick, so between the request and the build
/// the slot is `Opening`, tagged with its request, and a repeated request waits for that window
/// instead of opening another.
#[derive(Clone, Copy, Default)]
pub(super) enum WindowSlot {
    #[default]
    Closed,
    Opening(u64),
    Open(gpui::AnyWindowHandle),
}

impl App {
    /// Bring the window in `slot` to the front, or open it with `open` (which returns `None` when
    /// there is nothing to show) unless it is already opening. Only the latest request keeps its
    /// window: one that finishes after its slot was cleared or requested again is closed.
    pub(super) fn show_window_slot(
        &mut self,
        name: &'static str,
        slot: fn(&mut Self) -> &mut WindowSlot,
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(
            &mut Self,
            &mut Window,
            &mut Context<Self>,
        ) -> Option<gpui::Task<anyhow::Result<gpui::AnyWindowHandle>>>,
    ) {
        static NEXT_REQUEST: AtomicU64 = AtomicU64::new(0);
        match *slot(self) {
            WindowSlot::Open(handle) => {
                if handle.update(cx, |_, win, _| win.activate_window()).is_ok() {
                    return;
                }
            }
            WindowSlot::Opening(_) => return,
            WindowSlot::Closed => {}
        }
        *slot(self) = WindowSlot::Closed;
        let Some(opening) = open(self, window, cx) else {
            return;
        };
        let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
        *slot(self) = WindowSlot::Opening(request);
        cx.spawn(async move |this, cx| {
            let opened = opening.await;
            let kept = this
                .update(cx, |this, _| {
                    let latest = matches!(*slot(this), WindowSlot::Opening(id) if id == request);
                    if latest {
                        *slot(this) = match &opened {
                            Ok(handle) => WindowSlot::Open(*handle),
                            Err(_) => WindowSlot::Closed,
                        };
                    }
                    latest
                })
                // The app is gone (quitting), so nothing keeps the window.
                .unwrap_or(false);
            match opened {
                Ok(_) if kept => {}
                Ok(handle) => {
                    let _ = handle.update(cx, |_, win, _| win.remove_window());
                }
                Err(err) => tracing::error!(window = name, "failed to open a window: {err:#}"),
            }
        })
        .detach();
    }
}
