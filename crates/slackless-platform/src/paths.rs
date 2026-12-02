//! Platform-aware standard user directories (home, Downloads, logs) without raw `$HOME` lookups.

use std::path::PathBuf;

/// Current user's home directory (`$HOME` on Unix/macOS, `FOLDERID_Profile` / `%USERPROFILE%` on Windows).
pub fn home_dir() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Current user's Downloads directory (`~/Downloads` on macOS, XDG downloads dir on Linux,
/// `FOLDERID_Downloads` on Windows), falling back to `<home>/Downloads`.
pub fn downloads_dir() -> Option<PathBuf> {
    dirs::download_dir().or_else(|| home_dir().map(|h| h.join("Downloads")))
}

/// Directory storing Slackless diagnostic logs:
/// - macOS: `~/Library/Logs/Slackless`
/// - Linux: `$XDG_STATE_HOME/slackless` or `~/.local/state/slackless`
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_user_directories_resolve_without_panicking() {
        let home = home_dir();
        if let Some(ref h) = home {
            assert!(!h.as_os_str().is_empty());
            let dl = downloads_dir().expect("downloads_dir should resolve when home_dir resolves");
            assert!(!dl.as_os_str().is_empty());
            let logs = logs_dir().expect("logs_dir should resolve when home_dir resolves");
            #[cfg(target_os = "macos")]
            assert!(logs.ends_with("Library/Logs/Slackless"));
            #[cfg(not(target_os = "macos"))]
            assert!(logs.to_string_lossy().to_lowercase().contains("slackless"));
        }
    }
}
