//! OS integration behind traits; macOS first (ARCHITECTURE: slackless-platform).
//!
//! One trait per OS capability, composed under [`DesktopPlatform`] and selected at compile time
//! through [`current`]:
//!
//! | trait | capability | macOS backend |
//! |---|---|---|
//! | [`Notifier`] | post a system notification | unbundled: Notification Center via `osascript`; bundled: left to GPUI's `SystemNotification` (guide §14) |
//! | [`BadgeSetter`] | dock unread badge | `NSApplication.dockTile.setBadgeLabel` via `objc2` (GPUI has no dock-badge API) |
//! | [`IconSetter`] | app icon | `NSApplication.setApplicationIconImage` via `objc2` |
//! | [`AboutPanel`] | the app's About window | `NSApplication.orderFrontStandardAboutPanel` |
//! | [`FullScreenItem`] | the menu bar's full-screen item | `NSFullScreenMenuItemEverywhere` registered off |
//! | [`SoundPlayer`] | play a sound (notification sounds) | `NSSound` from the sound's bytes |
//! | [`StatusBarItem`] | macOS menu-bar status item & quick menu | `NSStatusBar` / `NSStatusItem` / `NSMenu` via `objc2` |
//! | [`AttentionRequester`] | dock / taskbar user attention bounce | `NSApplication.requestUserAttention` |
//! | [`SpellChecker`] | native OS spellchecker | `NSSpellChecker.sharedSpellChecker` |
//!
//! Other platforms get a compiling, non-OS fallback backend whose capabilities are no-ops.
//! Deep-link parsing lives in the pure [`parse_deep_link`] / [`DeepLink`] module.

mod deep_link;
mod fallback;
pub mod logging;
#[cfg(target_os = "macos")]
mod macos;
mod macos_overlay;
pub use slackless_paths as paths;
pub mod pdf;

pub use deep_link::{DeepLink, SlackLink, SlackLinkKind, WebClientLink, parse_deep_link};
pub use logging::{default_log_path, init_file_logging};
pub use macos_overlay::{
    DesktopDrawOverlay, OverlayCursorState, OverlayDrawStroke, OverlayPenEvent, OverlayPenHandler,
    configure_floating_panel,
};

/// Raises the process's soft open-file limit to its hard limit, capped at macOS's `OPEN_MAX`
/// (10 240), and returns the soft limit now in force. macOS starts apps at 256, which a burst of
/// image loads on top of a huddle's sockets can exhaust.
#[cfg(unix)]
pub fn raise_open_file_limit() -> Option<u64> {
    const OPEN_MAX: libc::rlim_t = 10_240;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes the struct it is handed.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return None;
    }
    let wanted = limit.rlim_max.min(OPEN_MAX);
    if limit.rlim_cur < wanted {
        let raised = libc::rlimit {
            rlim_cur: wanted,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: setrlimit only reads the struct it is handed.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) } == 0 {
            limit.rlim_cur = wanted;
        }
    }
    Some(limit.rlim_cur)
}

/// Raises the process's soft open-file limit (a no-op without Unix resource limits).
#[cfg(not(unix))]
pub fn raise_open_file_limit() -> Option<u64> {
    None
}

/// Direction of a hardware mouse Back/Forward navigation gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseNavDirection {
    Back,
    Forward,
}

/// Install a macOS local `NSEvent` monitor for swipe-based mouse Back/Forward events that
/// GPUI's macOS backend drops (`NSEventType::Swipe` with `phase == None`, sent by Logitech
/// Options+ / Magic Mouse / 3-finger swipe). Safe to call once at app startup; no-op on
/// non-macOS platforms.
pub fn install_mouse_nav_monitor(on_nav: impl Fn(MouseNavDirection) + Send + Sync + 'static) {
    #[cfg(target_os = "macos")]
    macos::install_mouse_nav_monitor(on_nav);
    #[cfg(not(target_os = "macos"))]
    fallback::install_mouse_nav_monitor(on_nav);
}

/// Install a macOS distributed notification observer for `com.apple.screenIsLocked`
/// (`F-COLLAB-059`, auto-leave active huddle when the computer locks). Safe to call once at app
/// startup; no-op on non-macOS platforms.
pub fn install_screen_lock_monitor(on_lock: impl Fn() + Send + Sync + 'static) {
    #[cfg(target_os = "macos")]
    macos::install_screen_lock_monitor(on_lock);
    #[cfg(not(target_os = "macos"))]
    fallback::install_screen_lock_monitor(on_lock);
}

/// Install a macOS `NSWorkspace` notification observer for system and display wake
/// (`NSWorkspaceDidWakeNotification` / `NSWorkspaceScreensDidWakeNotification`) so realtime
/// connections can reset backoff or probe liveness as soon as the laptop lid opens. Safe to call
/// once at app startup; no-op on non-macOS platforms.
pub fn install_system_wake_monitor(on_wake: impl Fn() + Send + Sync + 'static) {
    #[cfg(target_os = "macos")]
    macos::install_system_wake_monitor(on_wake);
    #[cfg(not(target_os = "macos"))]
    fallback::install_system_wake_monitor(on_wake);
}

/// Install an event-driven listener for clicks on the OS menu-bar / tray status item so the GUI
/// never needs a background polling timer. Safe to call once at app startup.
pub fn install_status_bar_action_monitor(
    on_action: impl Fn(StatusBarAction) + Send + Sync + 'static,
) {
    #[cfg(target_os = "macos")]
    macos::install_status_bar_action_monitor(on_action);
    #[cfg(not(target_os = "macos"))]
    fallback::install_status_bar_action_monitor(on_action);
}

/// Seconds since the last OS keyboard/mouse/HID input event (`F-SHELL-026`, automatic idle
/// presence). Uses CoreGraphics on macOS (zero permissions required); returns `None` on platforms
/// without an OS idle probe.
pub fn system_idle_seconds() -> Option<f64> {
    #[cfg(target_os = "macos")]
    {
        macos::system_idle_seconds()
    }
    #[cfg(not(target_os = "macos"))]
    {
        fallback::system_idle_seconds()
    }
}

/// Install a POSIX `SIGTERM`/`SIGINT` signal monitor that invokes `on_terminate` on a helper
/// thread so the application can run graceful quit cleanup (e.g. leaving active huddles before
/// exiting). A second signal falls back to the OS default action so termination can never hang.
/// Safe to call once at app startup; no-op on non-Unix platforms.
pub fn install_termination_monitor(on_terminate: impl Fn() + Send + Sync + 'static) {
    #[cfg(unix)]
    unix_termination::install(on_terminate);
    #[cfg(not(unix))]
    let _ = on_terminate;
}

#[cfg(unix)]
mod unix_termination {
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, Ordering};

    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
    static INSTALL_ONCE: Once = Once::new();

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }

    #[cfg(target_os = "linux")]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__errno_location() }
    }

    extern "C" fn handle_signal(sig: libc::c_int) {
        // Save and restore `errno` so an interrupted syscall on any thread never observes a
        // clobbered `errno` from our pipe write.
        let saved_errno = unsafe { *errno_ptr() };
        // Reset BOTH SIGTERM and SIGINT to SIG_DFL so a second signal (even cross-signal,
        // e.g. SIGTERM followed by SIGINT) always triggers OS default termination.
        unsafe {
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&raw mut dfl.sa_mask);
            libc::sigaction(libc::SIGTERM, &raw const dfl, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &raw const dfl, std::ptr::null_mut());
        }
        let fd = WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = sig as u8;
            // SAFETY: `write` is async-signal-safe, `fd` is a valid non-blocking pipe write end,
            // and `&byte` points to 1 readable byte on the stack.
            unsafe {
                let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
            }
        }
        unsafe {
            *errno_ptr() = saved_errno;
        }
    }

    fn set_cloexec(fd: libc::c_int) {
        // SAFETY: `fcntl(F_GETFD / F_SETFD)` on a freshly created pipe descriptor.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }

    fn set_nonblock(fd: libc::c_int) {
        // SAFETY: `fcntl(F_GETFL / F_SETFL)` on a freshly created pipe descriptor.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    pub(crate) fn install(on_terminate: impl Fn() + Send + Sync + 'static) {
        INSTALL_ONCE.call_once(|| {
            let mut fds = [-1 as libc::c_int; 2];
            // SAFETY: `fds` is a valid 2-element array for `pipe`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return;
            }
            let read_fd = fds[0];
            let write_fd = fds[1];
            set_cloexec(read_fd);
            set_cloexec(write_fd);
            set_nonblock(write_fd);

            WRITE_FD.store(write_fd, Ordering::Release);

            // Spawn the reader thread BEFORE installing signal handlers so a spawn failure
            // cannot leave a dangling handler pointing at closed descriptors.
            let spawned = std::thread::Builder::new()
                .name("slackless-signal".into())
                .spawn(move || {
                    let mut buf = [0u8; 8];
                    loop {
                        // SAFETY: `read_fd` is owned by this thread and `buf` is valid for writes.
                        let n = unsafe {
                            libc::read(read_fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                        };
                        if n > 0 {
                            on_terminate();
                            break;
                        }
                        if n == 0 {
                            break;
                        }
                        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        break;
                    }
                    // SAFETY: `read_fd` is exclusively owned by this thread and no longer needed.
                    unsafe {
                        libc::close(read_fd);
                    }
                });
            if spawned.is_err() {
                WRITE_FD.store(-1, Ordering::Release);
                // SAFETY: thread failed to spawn so nobody else holds either pipe end.
                unsafe {
                    libc::close(read_fd);
                    libc::close(write_fd);
                }
                return;
            }

            // SAFETY: `sigaction` is a C POD struct zero-initialized before setting fields;
            // `handle_signal` has the required `extern "C" fn(c_int)` ABI.
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
                sa.sa_flags = libc::SA_RESETHAND;
                libc::sigemptyset(&raw mut sa.sa_mask);
                libc::sigaction(libc::SIGTERM, &raw const sa, std::ptr::null_mut());
                libc::sigaction(libc::SIGINT, &raw const sa, std::ptr::null_mut());
            }
        });
    }
}

/// Error surfaced by the fallible platform capabilities.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    /// The input is not a URL this crate handles.
    #[error("not a recognized deep link: {0}")]
    BadLink(String),
}

/// Result alias for the platform crate.
pub type Result<T> = std::result::Result<T, PlatformError>;

/// Post a system notification (title + body).
///
/// macOS note: GPUI's `SystemNotification` (gpui-kit guide §14) delivers
/// through `UNUserNotificationCenter`, which only works from an app bundle.
/// The GUI posts every notification through both GPUI and this trait; the
/// macOS backend stays silent when bundled (GPUI delivers) and posts via
/// Notification Center (`osascript`) when unbundled (GPUI cannot), so each
/// notification shows exactly once either way.
pub trait Notifier {
    fn notify(&self, title: &str, body: &str);
}

/// Set the dock/taskbar unread badge; `None` clears it.
///
/// macOS note: GPUI has no dock-tile API (gpui-kit guide §14), so this is
/// implemented with `objc2`:
/// `NSApplication.sharedApplication().dockTile().setBadgeLabel()`.
/// Calls from non-main threads are dispatched onto the main queue.
pub trait BadgeSetter {
    /// Whether this platform supports setting a dock/taskbar badge.
    fn supports_badge(&self) -> bool {
        false
    }

    fn set_badge(&self, label: Option<&str>);
}

/// Set the app's dock/taskbar icon from PNG bytes.
///
/// macOS: `NSApplication.setApplicationIconImage` (dispatched to the main queue when called off
/// the main thread). Unbundled runs have no bundle icon, so this is where they get one.
pub trait IconSetter {
    fn set_icon(&self, png: &[u8]);
}

/// Show the system About window: the app's icon, name and version.
///
/// macOS: `NSApplication.orderFrontStandardAboutPanel` (dispatched to the main queue when called
/// off the main thread), reading name and version from the app's Info.plist.
pub trait AboutPanel {
    fn show_about(&self);
}

/// Leave the menu bar's full-screen item to the app, whose menus carry their own (Slack's
/// Toggle Full Screen). Call it before the menus are set.
///
/// macOS: AppKit adds "Enter Full Screen" to the View menu unless the
/// `NSFullScreenMenuItemEverywhere` default is off; it is registered off, not persisted.
pub trait FullScreenItem {
    fn drop_system_full_screen_item(&self);
}

/// Play a sound from its encoded bytes (an mp3), replacing one still playing. Call it on
/// the main thread.
pub trait SoundPlayer {
    fn play_sound(&self, data: &[u8]);
}

/// User actions triggered from the OS menu-bar / tray status item (`F-SHELL-168`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarAction {
    /// Bring the main window to the front (unhiding if hidden in tray).
    ShowWindow,
    /// Switch to the workspace at `index` in the workspace rail.
    SwitchWorkspace(usize),
    /// Toggle Do Not Disturb / pause notifications.
    ToggleDnd,
    /// Quit the application cleanly.
    Quit,
}

/// Snapshot rendered into the OS menu-bar / tray status item and its menu.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusBarState {
    /// Whether the status item is shown in the OS menu bar.
    pub visible: bool,
    /// Total unread mentions/DMs across workspaces.
    pub unread_mentions: u32,
    /// Whether any workspace has unread messages.
    pub has_unreads: bool,
    /// Whether notifications are currently paused / DND is active.
    pub dnd_active: bool,
    /// Workspaces listed in the menu: `(name, mentions, has_unreads)`.
    pub workspaces: Vec<(String, u32, bool)>,
}

/// Persistent OS menu-bar / system-tray status item (`F-SHELL-168`, `F-SHELL-141`).
///
/// macOS: `NSStatusBar::systemStatusBar()` status item + `NSMenu`, updated on the main thread.
pub trait StatusBarItem {
    /// Whether this platform provides a menu-bar / system-tray status item.
    fn supports_status_bar(&self) -> bool {
        false
    }

    /// Create, update, or hide the menu-bar status item according to `state`.
    fn update_status_bar(&self, icon_png: Option<&[u8]>, state: &StatusBarState);

    /// Pop the next user action clicked in the status-bar menu, if any.
    fn take_status_bar_action(&self) -> Option<StatusBarAction>;
}

/// Request user attention in the OS dock / taskbar (`F-SHELL-175`).
///
/// macOS: `NSApplication.requestUserAttention` (informational bounce once, or critical bounce
/// until activated).
pub trait AttentionRequester {
    /// Whether this platform supports dock/taskbar attention requests.
    fn supports_attention(&self) -> bool {
        false
    }

    fn request_attention(&self, critical: bool);
}

/// A misspelled word span returned by [`SpellChecker`] (UTF-8 byte offsets into the checked text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Misspelling {
    pub range: std::ops::Range<usize>,
}

/// Native OS spellchecker (`F-SHELL-098`, `F-SHELL-099`).
///
/// macOS: `NSSpellChecker.sharedSpellChecker`.
pub trait SpellChecker {
    /// Return UTF-8 byte ranges of misspelled words in `text`. `language` is an optional Apple /
    /// BCP-47 language code (e.g. `"en_US"`, `"sv"`); `None` uses OS automatic detection.
    fn check_spelling(&self, text: &str, language: Option<&str>) -> Vec<Misspelling>;

    /// Suggested replacements for a misspelled word.
    fn spelling_guesses(&self, word: &str, language: Option<&str>) -> Vec<String>;

    /// Add `word` to the user's OS dictionary ("Learn Spelling").
    fn learn_word(&self, word: &str);
}

/// A specific web browser requested by the user in Preferences -> Advanced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserApp {
    Safari,
    Firefox,
}

/// Launch local files, reveal paths in the OS file manager, or open URLs in a chosen browser.
///
/// macOS: `open -- <path>`, `open -R -- <path>`, `open -a <app> -- <url>`.
pub trait ShellOpener {
    /// Open `path` with the OS default application (non-blocking).
    fn open_file(&self, path: &std::path::Path) -> std::result::Result<(), String>;

    /// Whether [`Self::reveal_in_file_manager`] is supported on the current platform.
    fn supports_reveal_in_file_manager(&self) -> bool {
        false
    }

    /// Reveal `path` in the OS file manager (Finder on macOS, parent dir via `xdg-open` on Unix).
    fn reveal_in_file_manager(&self, path: &std::path::Path) -> std::result::Result<(), String>;

    /// Open `url` in a specific browser application. Returns `true` if the launch was accepted,
    /// or `false` if unsupported / failed so the caller can fall back to the default handler.
    fn open_url_in_browser(&self, url: &str, browser: BrowserApp) -> bool;

    /// Stamp a newly downloaded file with OS internet-download provenance metadata
    /// (macOS `com.apple.quarantine` xattr so Gatekeeper inspects downloaded installers).
    fn quarantine_download(&self, _path: &std::path::Path) {}
}

/// Register or unregister the app to start automatically on OS login (`F-SHELL-154`).
///
/// macOS: writes/removes `~/Library/LaunchAgents/dev.slackless.gui.plist`.
pub trait LaunchAtLogin {
    /// Whether this platform supports registering launch-at-login automatically.
    fn supports_launch_at_login(&self) -> bool {
        false
    }

    fn set_launch_at_login(&self, enabled: bool);
}

/// Read-only OS calendar busy probe for automatic `"In a meeting"` status sync (`F-SHELL-024`).
///
/// macOS: probes Calendar.app via `osascript` only when Calendar is running.
pub trait CalendarProvider {
    /// Whether this platform implements live OS calendar probing.
    fn is_calendar_supported(&self) -> bool {
        false
    }

    /// Returns `Some(true)` if a non-all-day event is active right now, `Some(false)` if free,
    /// or `None` if unavailable or permission denied.
    fn is_calendar_busy(&self) -> Option<bool>;
}

/// Speak short accessibility / incoming-message announcements aloud using OS text-to-speech.
///
/// macOS: `/usr/bin/say`, terminating and reaping any prior in-flight utterance so announcements
/// never overlap.
pub trait SpeechAnnouncer {
    /// Whether this platform supports native spoken announcements.
    fn supports_announcements(&self) -> bool {
        false
    }

    fn announce(&self, text: &str);
}

/// Cohesive desktop OS integration supertrait combining every platform capability.
///
/// Front-ends can accept `impl DesktopPlatform` or `dyn DesktopPlatform` instead of listing
/// individual capability bounds.
pub trait DesktopPlatform:
    Notifier
    + BadgeSetter
    + IconSetter
    + AboutPanel
    + FullScreenItem
    + SoundPlayer
    + StatusBarItem
    + AttentionRequester
    + SpellChecker
    + ShellOpener
    + LaunchAtLogin
    + CalendarProvider
    + SpeechAnnouncer
    + Send
    + Sync
    + 'static
{
}

impl<T> DesktopPlatform for T where
    T: Notifier
        + BadgeSetter
        + IconSetter
        + AboutPanel
        + FullScreenItem
        + SoundPlayer
        + StatusBarItem
        + AttentionRequester
        + SpellChecker
        + ShellOpener
        + LaunchAtLogin
        + CalendarProvider
        + SpeechAnnouncer
        + Send
        + Sync
        + 'static
{
}

#[cfg(target_os = "macos")]
type Platform = macos::MacPlatform;
#[cfg(not(target_os = "macos"))]
type Platform = fallback::FallbackPlatform;

/// Whether this is a test build (this crate's tests, or the `test-support` feature every test
/// build of the app enables): it opens nothing, posts no notification, speaks nothing, asks no
/// other app, and writes no login item, on any OS.
pub(crate) const TEST_BUILD: bool = cfg!(any(test, feature = "test-support"));

/// Why a test build refused an action with an effect outside the process.
pub(crate) fn off_limits(action: &str) -> String {
    format!("{action} is off limits to a test build")
}

/// The platform integration for the current OS.
///
/// Cheap to construct and `Send + Sync`; construct it once and share it.
/// Nothing touches AppKit until a capability actually needs it, so this is
/// safe on headless threads too.
pub fn current() -> impl DesktopPlatform {
    Platform::new()
}

/// An in-memory, no-op platform backend that never touches OS APIs (notifications, dock badges,
/// or AppKit). Intended for headless tests on all operating systems.
pub fn noop() -> impl DesktopPlatform {
    fallback::FallbackPlatform::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_open_file_limit_is_raised_from_the_app_default_up_to_open_max() {
        let soft_limit = || {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit only writes the struct it is handed.
            let status = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) };
            assert_eq!(status, 0);
            limit
        };
        let hard = soft_limit().rlim_max;
        // Start where a launched macOS app starts.
        let app_default = libc::rlimit {
            rlim_cur: hard.min(256),
            rlim_max: hard,
        };
        // SAFETY: setrlimit only reads the struct it is handed.
        let status = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const app_default) };
        assert_eq!(status, 0);

        let raised = raise_open_file_limit().expect("getrlimit works");
        assert_eq!(raised, hard.min(10_240));
        assert_eq!(soft_limit().rlim_cur, raised);
        assert_eq!(
            raise_open_file_limit(),
            Some(raised),
            "a raised limit stays"
        );
    }

    /// `current()` and `noop()` must construct on every platform, satisfy `DesktopPlatform`
    /// (including object safety), and allow safe headless calls without panicking.
    #[test]
    fn current_and_noop_satisfy_desktop_platform() {
        let platform: Box<dyn DesktopPlatform> = Box::new(current());
        assert_eq!(platform.take_status_bar_action(), None);

        let noop_platform: Box<dyn DesktopPlatform> = Box::new(noop());
        assert_eq!(noop_platform.take_status_bar_action(), None);
        assert!(noop_platform.check_spelling("helo", None).is_empty());
        assert!(!noop_platform.supports_badge());
        assert!(!noop_platform.supports_status_bar());
        assert!(!noop_platform.supports_attention());
        assert!(!noop_platform.supports_launch_at_login());
        assert!(!noop_platform.is_calendar_supported());
        assert!(!noop_platform.supports_announcements());

        #[cfg(target_os = "macos")]
        {
            assert!(platform.supports_badge());
            assert!(platform.supports_status_bar());
            assert!(platform.supports_attention());
            assert!(platform.supports_launch_at_login());
            assert!(platform.is_calendar_supported());
            assert!(platform.supports_announcements());
            assert!(platform.supports_reveal_in_file_manager());
        }
    }

    #[test]
    fn platform_error_and_status_bar_types_format_and_default_cleanly() {
        let err = PlatformError::BadLink("ftp://example.com".into());
        assert_eq!(
            err.to_string(),
            "not a recognized deep link: ftp://example.com"
        );
        assert_eq!(StatusBarState::default(), StatusBarState::default());
        assert_ne!(StatusBarAction::ShowWindow, StatusBarAction::Quit);
    }
}
