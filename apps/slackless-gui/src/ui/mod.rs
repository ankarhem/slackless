//! Shared UI widgets, platform-native copy constants, and window chrome helpers.

pub mod confirm;
pub mod forms;

pub use confirm::ConfirmDialog;

use gpui_kit::component::dialog::Dialog;
use gpui_kit::component::{TitleBar, WindowExt as _};
use gpui_kit::gpui::{App, FocusHandle, Pixels, Point, SharedString, TitlebarOptions, Window};

/// Open a dialog with `field` focused. The dialog remembers what had focus when it opened and
/// hands focus back to it on close, so the field is focused after opening, never before.
pub fn open_dialog_focused<F>(window: &mut Window, cx: &mut App, field: FocusHandle, build: F)
where
    F: Fn(Dialog, &mut Window, &mut App) -> Dialog + 'static,
{
    window.open_dialog(cx, build);
    field.focus(window, cx);
}

/// Platform-native tooltip for revealing a downloaded file in the OS file manager.
pub const SHOW_IN_FILE_MANAGER: &str = if cfg!(target_os = "macos") {
    "Show in Finder"
} else {
    "Show in folder"
};

/// Build GPUI [`TitlebarOptions`] using `mac_traffic_light_pos` only on macOS (where window
/// controls sit on the leading edge inside the custom titlebar) and `None` elsewhere.
pub fn titlebar_options(
    title: Option<SharedString>,
    mac_traffic_light_pos: Point<Pixels>,
) -> TitlebarOptions {
    TitlebarOptions {
        title,
        traffic_light_position: cfg!(target_os = "macos").then_some(mac_traffic_light_pos),
        ..TitleBar::title_bar_options()
    }
}
