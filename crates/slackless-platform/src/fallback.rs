//! Non-macOS fallback backend: compiles everywhere, touches no OS API.
//!
//! All capabilities are true no-ops until platform ports begin.

use std::path::Path;

use crate::{
    AboutPanel, AttentionRequester, BadgeSetter, BrowserApp, CalendarProvider, FullScreenItem,
    IconSetter, LaunchAtLogin, Misspelling, Notifier, ShellOpener, SoundPlayer, SpeechAnnouncer,
    SpellChecker, StatusBarAction, StatusBarItem, StatusBarState,
};

/// No-op backend for platforms without a port yet (and for headless tests).
#[derive(Default)]
pub struct FallbackPlatform;

impl FallbackPlatform {
    pub fn new() -> Self {
        Self
    }
}

impl Notifier for FallbackPlatform {
    /// No-op: surface notifications through the target front-end's own
    /// notification system once a port exists.
    fn notify(&self, _title: &str, _body: &str) {}
}

impl BadgeSetter for FallbackPlatform {
    /// No-op: no taskbar badge API is wired for this platform yet.
    fn set_badge(&self, _label: Option<&str>) {}
}

impl IconSetter for FallbackPlatform {
    /// No-op: no app icon API is wired for this platform yet.
    fn set_icon(&self, _png: &[u8]) {}
}

impl AboutPanel for FallbackPlatform {
    /// No-op: no About window is wired for this platform yet.
    fn show_about(&self) {}
}

impl FullScreenItem for FallbackPlatform {
    /// No-op: no system menu items to hold back on this platform yet.
    fn drop_system_full_screen_item(&self) {}
}

impl SoundPlayer for FallbackPlatform {
    /// No-op: no audio output is wired for this platform yet.
    fn play_sound(&self, _data: &[u8]) {}
}

impl StatusBarItem for FallbackPlatform {
    fn update_status_bar(&self, _icon_png: Option<&[u8]>, _state: &StatusBarState) {}

    fn take_status_bar_action(&self) -> Option<StatusBarAction> {
        None
    }
}

impl AttentionRequester for FallbackPlatform {
    fn request_attention(&self, _critical: bool) {}
}

impl SpellChecker for FallbackPlatform {
    fn check_spelling(&self, _text: &str, _language: Option<&str>) -> Vec<Misspelling> {
        Vec::new()
    }

    fn spelling_guesses(&self, _word: &str, _language: Option<&str>) -> Vec<String> {
        Vec::new()
    }

    fn learn_word(&self, _word: &str) {}
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn reveal_target_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(path)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_xdg_open(target: &Path) -> Result<(), String> {
    if crate::TEST_BUILD {
        return Err(crate::off_limits("opening a file"));
    }
    let mut child = std::process::Command::new("xdg-open")
        .arg(target)
        .spawn()
        .map_err(|err| format!("failed to spawn `xdg-open`: {err}"))?;
    std::thread::spawn(move || {
        if let Ok(status) = child.wait()
            && !status.success()
        {
            tracing::warn!(%status, "Detached `xdg-open` exited with non-zero status");
        }
    });
    Ok(())
}

impl ShellOpener for FallbackPlatform {
    fn open_file(&self, path: &Path) -> Result<(), String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            spawn_xdg_open(path)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = path;
            Err("shell open is not supported on this platform".to_owned())
        }
    }

    fn supports_reveal_in_file_manager(&self) -> bool {
        cfg!(all(unix, not(target_os = "macos")))
    }

    fn reveal_in_file_manager(&self, path: &Path) -> Result<(), String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            spawn_xdg_open(reveal_target_dir(path))
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = path;
            Err("reveal in file manager is not supported on this platform".to_owned())
        }
    }

    fn open_url_in_browser(&self, _url: &str, _browser: BrowserApp) -> bool {
        false
    }
}

impl LaunchAtLogin for FallbackPlatform {
    fn set_launch_at_login(&self, _enabled: bool) {}
}

impl CalendarProvider for FallbackPlatform {
    fn is_calendar_busy(&self) -> Option<bool> {
        None
    }
}

impl SpeechAnnouncer for FallbackPlatform {
    fn announce(&self, _text: &str) {}
}

#[cfg(any(test, not(target_os = "macos")))]
pub(crate) fn install_mouse_nav_monitor(
    _on_nav: impl Fn(crate::MouseNavDirection) + Send + Sync + 'static,
) {
}

#[cfg(any(test, not(target_os = "macos")))]
pub(crate) fn install_screen_lock_monitor(_on_lock: impl Fn() + Send + Sync + 'static) {}

#[cfg(any(test, not(target_os = "macos")))]
pub(crate) fn install_system_wake_monitor(_on_wake: impl Fn() + Send + Sync + 'static) {}

#[cfg(any(test, not(target_os = "macos")))]
pub(crate) fn install_status_bar_action_monitor(
    _on_action: impl Fn(StatusBarAction) + Send + Sync + 'static,
) {
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn system_idle_seconds() -> Option<f64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_noop_capabilities_work_safely() {
        let p = FallbackPlatform::new();

        p.notify("title", "body");
        p.set_badge(Some("3"));
        p.set_badge(None);
        p.set_icon(&[]);
        p.show_about();
        p.drop_system_full_screen_item();
        p.play_sound(&[]);
        p.update_status_bar(None, &StatusBarState::default());
        assert_eq!(p.take_status_bar_action(), None);
        p.request_attention(false);
        p.request_attention(true);
        assert!(p.check_spelling("helo", Some("en_US")).is_empty());
        assert!(p.spelling_guesses("helo", None).is_empty());
        p.learn_word("slackless");
        assert_eq!(
            reveal_target_dir(Path::new("/tmp/downloads/report.pdf")),
            Path::new("/tmp/downloads")
        );
        assert_eq!(
            reveal_target_dir(Path::new("report.pdf")),
            Path::new("report.pdf")
        );
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            assert!(p.open_file(Path::new("/tmp/test.txt")).is_err());
            assert!(
                p.reveal_in_file_manager(Path::new("/tmp/test.txt"))
                    .is_err()
            );
        }
        assert!(!p.open_url_in_browser("https://example.com", BrowserApp::Safari));
        assert!(!p.open_url_in_browser("https://example.com", BrowserApp::Firefox));
        p.quarantine_download(Path::new("/tmp/test.zip"));
        assert!(!p.supports_badge());
        assert!(!p.supports_status_bar());
        assert!(!p.supports_attention());
        assert!(!p.supports_launch_at_login());
        assert!(!p.supports_announcements());
        p.set_launch_at_login(true);
        p.set_launch_at_login(false);
        assert!(!p.is_calendar_supported());
        assert_eq!(p.is_calendar_busy(), None);
        p.announce("Hello from Slackless");

        install_mouse_nav_monitor(|_| {});
        install_screen_lock_monitor(|| {});
        install_system_wake_monitor(|| {});
        install_status_bar_action_monitor(|_| {});
    }
}
