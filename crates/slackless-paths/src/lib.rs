//! Single source of truth for Slackless OS directory resolution across every workspace crate.
//!
//! Leaf crate depending only on `dirs` (no GUI, AppKit, or async runtime dependencies).
//!
//! # Test builds
//!
//! A test build (this crate's own tests, or the `test-support` feature that every crate's test
//! build enables) never resolves a folder holding the person's own data: the data, config and
//! cache directories all live in one scratch folder per process, and an environment override is
//! accepted only when it names a temporary location itself.

use std::path::PathBuf;

#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "slackless-paths `test-support` redirects every data folder to a scratch directory: \
     it must never be compiled into an optimized binary (a release-profile test run would leave \
     such a binary where the bundle script picks it up)"
);

/// Where a test build keeps what a real build keeps in the person's folders.
#[cfg(any(test, feature = "test-support"))]
mod scratch {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    fn root() -> PathBuf {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        let create = || std::env::temp_dir().join(format!("slackless-test-{}", std::process::id()));
        ROOT.get_or_init(create).clone()
    }

    /// The scratch counterpart of a real folder, e.g. `dir(&["cache", "slackless"])`.
    pub(super) fn dir(parts: &[&str]) -> PathBuf {
        parts.iter().fold(root(), |dir, part| dir.join(part))
    }

    /// The scratch counterpart of a folder that, like the real one, exists.
    pub(super) fn existing(parts: &[&str]) -> PathBuf {
        let dir = dir(parts);
        std::fs::create_dir_all(&dir).expect("scratch test dir");
        dir
    }

    /// The data folder.
    pub(super) fn data() -> PathBuf {
        existing(&["data"])
    }

    /// Whether `dir` is a temporary location: the only kind an override may name in a test
    /// build, so an exported variable can never point a test at real data.
    pub(super) fn is_temporary(dir: &Path) -> bool {
        let temp = std::env::temp_dir();
        [temp.as_path(), Path::new("/tmp"), Path::new("/private/tmp")]
            .iter()
            .any(|root| dir.starts_with(root))
    }
}

fn parse_env_dir(raw: Option<&str>) -> Option<PathBuf> {
    let trimmed = raw?.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// The directory an environment variable names, if it is set and non-empty.
///
/// # Panics
///
/// In a test build, when the variable names anything but a temporary location.
fn override_dir(name: &str) -> Option<PathBuf> {
    let dir = parse_env_dir(std::env::var(name).ok().as_deref())?;
    #[cfg(any(test, feature = "test-support"))]
    assert!(
        scratch::is_temporary(&dir),
        "{name}={dir:?} is not a temporary directory: a test build refuses to use it"
    );
    Some(dir)
}

/// Current user's home directory (`$HOME` on Unix/macOS, `%USERPROFILE%` on Windows).
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Current user's Downloads directory (`~/Downloads` on macOS, XDG downloads dir on Linux,
/// `FOLDERID_Downloads` on Windows), falling back to `<home>/Downloads`. A test build resolves a
/// scratch folder (see the crate docs).
pub fn downloads_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        Some(scratch::existing(&["downloads"]))
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        dirs::download_dir().or_else(|| home_dir().map(|h| h.join("Downloads")))
    }
}

/// Slackless configuration directory, holding the stored sessions and the file fallback for
/// secrets: `$SLACKLESS_CONFIG_DIR` when set and non-empty, otherwise
/// `~/Library/Application Support/slackless` on macOS, `$XDG_CONFIG_HOME/slackless` or
/// `~/.config/slackless` on Linux, `%APPDATA%\slackless` on Windows. Secrets kept in the OS
/// keyring are not per directory: another config directory shares them.
///
/// A test build without the variable resolves a scratch folder (see the crate docs).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = override_dir("SLACKLESS_CONFIG_DIR") {
        return Some(dir);
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        Some(scratch::dir(&["config", "slackless"]))
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        dirs::config_dir().map(|dir| dir.join("slackless"))
    }
}

/// Durable Slackless application data directory (`$SLACKLESS_DATA_DIR` when set and non-empty;
/// otherwise `~/Library/Application Support/slackless` on macOS, `$XDG_DATA_HOME/slackless` or
/// `~/.local/share/slackless` on Linux, `%APPDATA%\slackless` on Windows).
///
/// A test build without the variable resolves a scratch folder (see the crate docs).
pub fn app_data_dir() -> Option<PathBuf> {
    if let Some(dir) = override_dir("SLACKLESS_DATA_DIR") {
        return Some(dir);
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        Some(scratch::data())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        dirs::data_dir().map(|dir| dir.join("slackless"))
    }
}

/// Slackless application cache directory (`~/Library/Caches/slackless` on macOS,
/// `$XDG_CACHE_HOME/slackless` or `~/.cache/slackless` on Linux, `%LOCALAPPDATA%\slackless` on
/// Windows). A test build resolves a scratch folder (see the crate docs).
pub fn app_cache_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        Some(scratch::dir(&["cache", "slackless"]))
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        dirs::cache_dir().map(|dir| dir.join("slackless"))
    }
}

/// Directory storing Slackless diagnostic logs and huddle flight-recorder traces:
/// - macOS: `~/Library/Logs/Slackless`
/// - Linux / other Unix: `$XDG_STATE_HOME/slackless` or `~/.local/state/slackless`
/// - Windows: `%LOCALAPPDATA%\slackless\logs`
///
/// A test build resolves a scratch folder (see the crate docs).
pub fn logs_dir() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        Some(scratch::dir(&["logs"]))
    }
    #[cfg(all(not(any(test, feature = "test-support")), target_os = "macos"))]
    {
        home_dir().map(|h| h.join("Library").join("Logs").join("Slackless"))
    }
    #[cfg(all(
        not(any(test, feature = "test-support")),
        not(target_os = "macos"),
        unix
    ))]
    {
        dirs::state_dir()
            .or_else(|| home_dir().map(|h| h.join(".local").join("state")))
            .map(|d| d.join("slackless"))
    }
    #[cfg(all(not(any(test, feature = "test-support")), windows))]
    {
        dirs::data_local_dir().map(|d| d.join("slackless").join("logs"))
    }
}

/// Data root for local huddle transcription models (`Parakeet`, `Whisper`).
///
/// Preserves existing `~/.local/share/slackless` installs on Unix/macOS (and `$SLACKLESS_DATA_DIR` /
/// `$XDG_DATA_HOME`), uses `%APPDATA%\slackless` on Windows, and falls back to the OS temp dir.
/// A test build without `$SLACKLESS_DATA_DIR` resolves the scratch data folder (see the crate
/// docs).
pub fn huddle_data_dir() -> PathBuf {
    if let Some(dir) = override_dir("SLACKLESS_DATA_DIR") {
        return dir;
    }
    #[cfg(any(test, feature = "test-support"))]
    {
        scratch::data()
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        if let Some(xdg) = parse_env_dir(std::env::var("XDG_DATA_HOME").ok().as_deref()) {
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
}

/// Cache directory for downloaded official Slack huddle chimes and lounge music MP3s. A test
/// build resolves a scratch folder (see the crate docs).
pub fn huddle_sound_cache_dir() -> PathBuf {
    let app_dir = if cfg!(target_os = "macos") {
        "Slackless"
    } else {
        "slackless"
    };
    #[cfg(any(test, feature = "test-support"))]
    {
        scratch::dir(&["cache", app_dir, "sounds"])
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        if let Some(cache) = dirs::cache_dir() {
            return cache.join(app_dir).join("sounds");
        }
        std::env::temp_dir().join("slackless-sounds")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test build resolves no folder that holds the person's own data: every data, config,
    /// cache, downloads and logs directory is a temporary one.
    #[test]
    fn a_test_build_resolves_only_temporary_data_config_and_cache_folders() {
        let home = home_dir().expect("home_dir");

        let data = app_data_dir().expect("app_data_dir");
        assert!(data.is_dir(), "{data:?}");
        let config = config_dir().expect("config_dir");
        let cache = app_cache_dir().expect("app_cache_dir");
        let sounds = huddle_sound_cache_dir();
        let downloads = downloads_dir().expect("downloads_dir");
        assert!(downloads.is_dir(), "{downloads:?}");
        let logs = logs_dir().expect("logs_dir");
        let resolved = [
            &data,
            &huddle_data_dir(),
            &config,
            &cache,
            &sounds,
            &downloads,
            &logs,
        ];
        let os_dirs = [
            dirs::data_dir(),
            dirs::config_dir(),
            dirs::cache_dir(),
            dirs::download_dir(),
        ];
        let real: Vec<PathBuf> = os_dirs
            .into_iter()
            .flatten()
            .chain([home.join("Library/Logs")])
            .collect();
        for dir in resolved {
            assert!(scratch::is_temporary(dir), "{dir:?}");
            for real in &real {
                assert!(!dir.starts_with(real), "{dir:?} is under {real:?}");
            }
        }
        if std::env::var_os("SLACKLESS_DATA_DIR").is_none() {
            assert_eq!(huddle_data_dir(), data);
        }
        if std::env::var_os("SLACKLESS_CONFIG_DIR").is_none() {
            assert_eq!(
                config.file_name().and_then(|s| s.to_str()),
                Some("slackless")
            );
        }
        assert_eq!(
            cache.file_name().and_then(|s| s.to_str()),
            Some("slackless")
        );
        assert_eq!(sounds.file_name().and_then(|s| s.to_str()), Some("sounds"));
    }

    /// An override naming the person's own folder is refused; a temporary one is accepted.
    #[test]
    fn an_override_in_a_test_build_must_name_a_temporary_directory() {
        let home = home_dir().expect("home_dir");
        for (dir, temporary) in [
            (
                std::env::temp_dir().join("slackless-e2e-1").join("data"),
                true,
            ),
            (PathBuf::from("/tmp/slackless-custom"), true),
            (home.join("Library/Application Support/slackless"), false),
            (home.join(".local/share/slackless"), false),
            (PathBuf::from("relative/data"), false),
        ] {
            assert_eq!(scratch::is_temporary(&dir), temporary, "{dir:?}");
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
