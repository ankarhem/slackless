//! Shared UI widgets, platform-native copy constants, and window chrome helpers.

pub mod confirm;
pub mod forms;

pub use confirm::ConfirmDialog;

use gpui_kit::component::TitleBar;
use gpui_kit::gpui::{Pixels, Point, SharedString, TitlebarOptions};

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
