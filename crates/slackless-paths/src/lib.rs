//! Single source of truth for Slackless OS directory resolution across every workspace crate.
//!
//! Leaf crate depending only on `dirs` (no GUI, AppKit, or async runtime dependencies).

use std::path::PathBuf;
#[cfg(any(test, feature = "test-support"))]
use std::sync::OnceLock;

#[cfg(any(test, feature = "test-support"))]
static DATA_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Pins the application and huddle data directory for this process (first call wins); test
/// builds only, so a test never reads or writes the person's real data folder.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn pin_data_dir(dir: PathBuf) {
    DATA_DIR_OVERRIDE.get_or_init(|| dir);
}

fn parse_env_dir(raw: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw?.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

fn env_dir(name: &str) -> Option<PathBuf> {
    parse_env_dir(std::env::var(name).ok().as_deref())
}

/// Current user's home directory (`$HOME` on Unix/macOS, `%USERPROFILE%` on Windows).
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Current user's Downloads directory (`~/Downloads` on macOS, XDG downloads dir on Linux,
/// `FOLDERID_Downloads` on Windows), falling back to `<home>/Downloads`.
pub fn downloads_dir() -> Option<PathBuf> {
    dirs::download_dir().or_else(|| home_dir().map(|h| h.join("Downloads")))
}

/// Slackless configuration directory (`~/Library/Application Support/slackless` on macOS,
/// `$XDG_CONFIG_HOME/slackless` or `~/.config/slackless` on Linux, `%APPDATA%\slackless` on
/// Windows).
pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("slackless"))
}

/// Durable Slackless application data directory (`$SLACKLESS_DATA_DIR` when set and non-empty;
/// otherwise `~/Library/Application Support/slackless` on macOS, `$XDG_DATA_HOME/slackless` or
/// `~/.local/share/slackless` on Linux, `%APPDATA%\slackless` on Windows).
pub fn app_data_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(pinned) = DATA_DIR_OVERRIDE.get() {
        return Some(pinned.clone());
    }
    if let Some(override_dir) = env_dir("SLACKLESS_DATA_DIR") {
        return Some(override_dir);
    }
    dirs::data_dir().map(|dir| dir.join("slackless"))
}

/// Slackless application cache directory (`~/Library/Caches/slackless` on macOS,
/// `$XDG_CACHE_HOME/slackless` or `~/.cache/slackless` on Linux, `%LOCALAPPDATA%\slackless` on
/// Windows).
pub fn app_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("slackless"))
}

/// Directory storing Slackless diagnostic logs and huddle flight-recorder traces:
/// - macOS: `~/Library/Logs/Slackless`
/// - Linux / other Unix: `$XDG_STATE_HOME/slackless` or `~/.local/state/slackless`
/// - Windows: `%LOCALAPPDATA%\slackless\logs`
pub fn logs_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|h| h.join("Library").join("Logs").join("Slackless"))
    }
    #[cfg(all(not(target_os = "macos"), unix))]
    {
        dirs::state_dir()
            .or_else(|| home_dir().map(|h| h.join(".local").join("state")))
            .map(|d| d.join("slackless"))
    }
    #[cfg(windows)]
    {
        dirs::data_local_dir().map(|d| d.join("slackless").join("logs"))
    }
}

/// Data root for local huddle transcription models (`Parakeet`, `Whisper`).
///
/// Preserves existing `~/.local/share/slackless` installs on Unix/macOS (and `$SLACKLESS_DATA_DIR` /
/// `$XDG_DATA_HOME`), uses `%APPDATA%\slackless` on Windows, and falls back to the OS temp dir.
pub fn huddle_data_dir() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(pinned) = DATA_DIR_OVERRIDE.get() {
        return pinned.clone();
    }
    if let Some(override_dir) = env_dir("SLACKLESS_DATA_DIR") {
        return override_dir;
    }
    if let Some(xdg) = env_dir("XDG_DATA_HOME") {
        return xdg.join("slackless");
    }
    #[cfg(unix)]
    if let Some(home) = home_dir() {
        return home.join(".local").join("share").join("slackless");
    }
    #[cfg(not(unix))]
    if let Some(data) = dirs::data_dir() {
        return data.join("slackless");
    }
    std::env::temp_dir().join("slackless")
}

/// Cache directory for downloaded official Slack huddle chimes and lounge music MP3s.
pub fn huddle_sound_cache_dir() -> PathBuf {
    let app_dir = if cfg!(target_os = "macos") {
        "Slackless"
    } else {
        "slackless"
    };
    if let Some(cache) = dirs::cache_dir() {
        return cache.join(app_dir).join("sounds");
    }
    std::env::temp_dir().join("slackless-sounds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_directories_resolve_consistently() {
        if let Some(home) = home_dir() {
            assert!(!home.as_os_str().is_empty());
            let dl = downloads_dir().expect("downloads_dir");
            assert!(!dl.as_os_str().is_empty());

            let cfg = config_dir().expect("config_dir");
            assert_eq!(cfg.file_name().and_then(|s| s.to_str()), Some("slackless"));

            let data = app_data_dir().expect("app_data_dir");
            assert!(!data.as_os_str().is_empty());

            let cache = app_cache_dir().expect("app_cache_dir");
            assert_eq!(
                cache.file_name().and_then(|s| s.to_str()),
                Some("slackless")
            );

            let logs = logs_dir().expect("logs_dir");
            #[cfg(target_os = "macos")]
            assert!(logs.ends_with("Library/Logs/Slackless"));
            #[cfg(not(target_os = "macos"))]
            assert!(logs.to_string_lossy().to_lowercase().contains("slackless"));

            let sounds = huddle_sound_cache_dir();
            assert_eq!(sounds.file_name().and_then(|s| s.to_str()), Some("sounds"));
            #[cfg(target_os = "macos")]
            assert!(sounds.ends_with("Library/Caches/Slackless/sounds"));

            let huddle_data = huddle_data_dir();
            assert!(!huddle_data.as_os_str().is_empty());
        }
    }

    #[test]
    fn parse_env_dir_trims_and_rejects_blank_overrides() {
        assert_eq!(parse_env_dir(None), None);
        assert_eq!(parse_env_dir(Some("")), None);
        assert_eq!(parse_env_dir(Some("   \t\n ")), None);
        assert_eq!(
            parse_env_dir(Some("  /tmp/slackless-custom  ")),
            Some(PathBuf::from("/tmp/slackless-custom"))
        );
    }
}
