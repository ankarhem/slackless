//! In-app auto-updater (`F-SHELL-163`) backed by GitHub Releases (`ankarhem/slackless`).
//!
//! Delegates pure-Rust release checks (`reqwest`), streaming download + SHA-256 verification
//! (`sha2`), archive extraction, code-signature verification, the `.app` swap with rollback and
//! CLI symlink installation to [`slackless_core::domain::updater`], while handling the relaunch
//! of the running GUI app once it has quit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static INSTALL_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
#[cfg(any(target_os = "macos", test))]
static STAGE_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// RAII guard preventing concurrent in-process update installations.
struct InstallGuard;

impl InstallGuard {
    fn try_acquire() -> Result<Self, String> {
        if INSTALL_IN_PROGRESS
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("An update installation is already in progress.".to_owned());
        }
        Ok(Self)
    }
}

impl Drop for InstallGuard {
    fn drop(&mut self) {
        INSTALL_IN_PROGRESS.store(false, Ordering::Release);
    }
}

#[cfg(any(target_os = "macos", test))]
fn next_stage_dir(parent: &Path) -> PathBuf {
    let seq = STAGE_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".slackless-update-{}-{seq}", std::process::id()))
}

pub use slackless_core::domain::updater::{
    RELEASES_REPO, ReleaseInfo, UpdateChannel, current_app_bundle, dir_in_path, is_newer_version,
};
use slackless_core::domain::updater::{
    cli_candidate_dirs, fetch_latest_release_for_channel_blocking, install_cli_symlink_at,
    is_dev_version, resolve_cli_link_path,
};
#[cfg(test)]
pub use slackless_core::domain::updater::{
    find_sha256_entry, is_safe_asset_name, parse_release_highlights, parse_version,
};

/// Release version embedded at build time (`SLACKLESS_VERSION` in CI, falling back to Cargo.toml).
pub const CURRENT_VERSION: &str = match option_env!("SLACKLESS_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

/// UI state for the top update banner and `Slackless -> Check for Updates…`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Available(ReleaseInfo),
    Downloading(String),
    UpToDate,
    Error(String),
}

/// Installation status of the bundled `slackless` CLI symlink (`~/.local/bin/slackless`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliInstallStatus {
    /// Symlinked directly to this bundle's `Contents/MacOS/slackless`.
    Installed(PathBuf),
    /// Exists, but is a stale copy or points to a different bundle path.
    OutOfSync(PathBuf),
    /// Bundled CLI is present in `Slackless.app`, ready to symlink.
    NotInstalled,
    /// Running unbundled (e.g. `cargo run`) or without `Contents/MacOS/slackless`.
    Unavailable,
}

/// Best writable symlink path for the `slackless` CLI (`/usr/local/bin/slackless` when writable,
/// else `~/.local/bin/slackless`). Display-only fallback when the home directory cannot be
/// resolved; installation uses [`resolve_cli_link_path`] directly and fails rather than writing to
/// a relative path.
pub fn cli_link_path() -> PathBuf {
    resolve_cli_link_path().unwrap_or_else(|| PathBuf::from("~/.local/bin/slackless"))
}

/// Locate the matching `slackless` CLI executable embedded inside the running `Slackless.app`.
pub fn bundled_cli_path() -> Option<PathBuf> {
    let cli = current_app_bundle()?.join("Contents/MacOS/slackless");
    cli.is_file().then_some(cli)
}

/// Inspect whether `slackless` CLI is installed (checking `/usr/local/bin` and `~/.local/bin`)
/// and matches the running `Slackless.app`.
pub fn cli_install_status() -> CliInstallStatus {
    let Some(bundled) = bundled_cli_path() else {
        return CliInstallStatus::Unavailable;
    };
    let mut out_of_sync = None;
    for dir in cli_candidate_dirs() {
        let link = dir.join("slackless");
        match std::fs::symlink_metadata(&link) {
            Err(_) => continue,
            Ok(meta) if meta.file_type().is_symlink() => {
                if std::fs::read_link(&link).ok().as_deref() == Some(bundled.as_path()) {
                    return CliInstallStatus::Installed(link);
                }
                if out_of_sync.is_none() {
                    out_of_sync = Some(link);
                }
            }
            Ok(_) => {
                if out_of_sync.is_none() {
                    out_of_sync = Some(link);
                }
            }
        }
    }
    match out_of_sync {
        Some(path) => CliInstallStatus::OutOfSync(path),
        None => CliInstallStatus::NotInstalled,
    }
}

fn install_cli_symlink_in(
    bundle: Option<PathBuf>,
    link_path: Option<PathBuf>,
) -> Result<PathBuf, String> {
    let bundle = bundle
        .ok_or_else(|| "Slackless.app does not contain a bundled CLI executable".to_owned())?;
    let link = link_path
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "Cannot determine CLI install directory".to_owned())?;
    install_cli_symlink_at(&bundle, &link)
}

/// Create or refresh the `slackless` CLI symlink in the best writable `$PATH` directory
/// (`/usr/local/bin/slackless` or `~/.local/bin/slackless`), pointing directly to the bundled CLI
/// inside `Slackless.app`.
pub fn install_cli_symlink() -> Result<PathBuf, String> {
    install_cli_symlink_in(current_app_bundle(), resolve_cli_link_path())
}

fn looks_like_slackless_target(target: &Path) -> bool {
    let file_matches = target
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| {
            n.eq_ignore_ascii_case("slackless") || n.eq_ignore_ascii_case("slackless.exe")
        });
    let app_bundle_matches = target.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("Slackless.app"))
    });
    file_matches || app_bundle_matches
}

fn uninstall_cli_symlink_in(dirs: &[PathBuf]) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for dir in dirs {
        let link = dir.join("slackless");
        let Ok(meta) = std::fs::symlink_metadata(&link) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }
        if let Ok(target) = std::fs::read_link(&link)
            && !looks_like_slackless_target(&target)
        {
            continue;
        }
        if let Err(e) = std::fs::remove_file(&link)
            && first_err.is_none()
        {
            first_err = Some(format!("cannot remove {}: {e}", link.display()));
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Remove any installed `slackless` CLI symlink across standard bin directories.
pub fn uninstall_cli_symlink() -> Result<(), String> {
    uninstall_cli_symlink_in(&cli_candidate_dirs())
}

/// Returns `true` when running a local development build (`0.1.0` or `*-dev`) rather than a
/// stamped CalVer release (`YYYY.MM.DD-xx`). Startup auto-update checks are skipped on dev builds
/// so local development bundles never nag or overwrite themselves with older releases.
pub fn is_dev_build() -> bool {
    is_dev_version(&installed_version())
}

/// Return the installed app's version string (prefers `SLACKLESS_VERSION` compiled into the binary;
/// falls back to the platform bundle metadata once per process when running bundled).
pub fn installed_version() -> String {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            if CURRENT_VERSION != "0.1.0" {
                return CURRENT_VERSION.to_owned();
            }
            platform_install::installed_bundle_version()
                .unwrap_or_else(|| CURRENT_VERSION.to_owned())
        })
        .clone()
}

/// Query GitHub Releases for the latest release on `channel` (`Stable` or `Beta`, `F-SHELL-164`)
/// via pure-Rust `reqwest`. Returns `Ok(Some(info))` if a newer version is available, `Ok(None)`
/// if already up to date.
pub fn check_for_update_on(channel: UpdateChannel) -> Result<Option<ReleaseInfo>, String> {
    let ua = format!("Slackless/{CURRENT_VERSION}");
    let Some(info) = fetch_latest_release_for_channel_blocking(RELEASES_REPO, channel, &ua)? else {
        return Ok(None);
    };
    let current = installed_version();
    if !is_newer_version(&info.version, &current) {
        return Ok(None);
    }
    Ok(Some(info))
}

/// Download, verify, install, and schedule relaunch for `release` via the active OS installer.
///
/// Caller should quit the app (`cx.quit()`) upon `Ok(())`. On `Err` the swap was rolled back (or
/// never attempted), so the app keeps running and can show the error.
pub fn install_update(release: &ReleaseInfo) -> Result<(), String> {
    let _guard = InstallGuard::try_acquire()?;
    platform_install::install_update(release)
}

#[cfg(target_os = "macos")]
mod platform_install {
    use std::ffi::OsStr;
    use std::path::Path;
    use std::process::Command;

    use slackless_core::domain::updater::{
        current_app_bundle, download_and_verify_release_blocking, extract_tar_gz,
        resolve_target_app_bundle, swap_app_bundle, update_signature_reference,
        verify_update_signature,
    };

    use super::{CURRENT_VERSION, ReleaseInfo};

    /// LaunchServices registration tool, run after a swap so Spotlight / `open` see the new bundle.
    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

    pub(super) fn installed_bundle_version() -> Option<String> {
        let app = current_app_bundle()?;
        let plist = app.join("Contents/Info.plist");
        let out = Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", "Print :CFBundleShortVersionString"])
            .arg(&plist)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let v = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!v.is_empty()).then_some(v)
    }

    pub(super) fn install_update(release: &ReleaseInfo) -> Result<(), String> {
        let target_app = resolve_target_app_bundle()
            .ok_or_else(|| "cannot determine Applications directory".to_owned())?;
        let parent = target_app
            .parent()
            .ok_or_else(|| "cannot determine Applications directory".to_owned())?;
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot write to {}: {e}", parent.display()))?;

        // Stage next to the target so the swap is a same-volume rename.
        let stage_dir = super::next_stage_dir(parent);
        let _ = std::fs::remove_dir_all(&stage_dir);
        std::fs::create_dir_all(&stage_dir).map_err(|e| {
            format!(
                "cannot create staging directory in {}: {e}",
                parent.display()
            )
        })?;

        let swapped = stage_and_swap(release, &stage_dir, &target_app);
        let _ = std::fs::remove_dir_all(&stage_dir);
        swapped?;

        // From here on the new bundle is installed whatever happens below.
        if let Some(link) = slackless_core::domain::updater::install_cli_symlink(&target_app) {
            tracing::debug!(link = %link.display(), "CLI symlink refreshed after update");
        }
        let _ = Command::new(LSREGISTER)
            .args(["-f"])
            .arg(&target_app)
            .status();
        schedule_relaunch(&target_app).map_err(|e| {
            format!(
                "Slackless was updated but will not relaunch automatically ({e}); quit and reopen Slackless"
            )
        })
    }

    fn stage_and_swap(
        release: &ReleaseInfo,
        stage_dir: &Path,
        target_app: &Path,
    ) -> Result<(), String> {
        let ua = format!("Slackless/{CURRENT_VERSION}");
        let archive = download_and_verify_release_blocking(release, stage_dir, &ua)?;
        extract_tar_gz(&archive, stage_dir)?;

        let new_app = stage_dir.join("Slackless.app");
        if !new_app.join("Contents/MacOS/slackless-gui").is_file() {
            return Err("update archive did not contain Slackless.app".to_owned());
        }
        verify_update_signature(&new_app, update_signature_reference(target_app).as_deref())?;
        let _ = Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&new_app)
            .status();

        swap_app_bundle(&new_app, target_app)
    }

    fn schedule_relaunch(app: &Path) -> Result<(), String> {
        spawn_after_exit(
            std::process::id(),
            &[OsStr::new("/usr/bin/open"), app.as_os_str()],
        )
    }

    /// Spawn a detached `/bin/sh` helper that waits for `pid` to exit and then runs `command`
    /// (an argument list, never interpolated into the script). Gives up without running anything if
    /// `pid` is still alive after five minutes.
    pub(super) fn spawn_after_exit(pid: u32, command: &[&OsStr]) -> Result<(), String> {
        const SCRIPT: &str = r#"
PID="$1"
shift
i=0
# shortcut: poll the PID every 100 ms for up to 5 minutes, upgrade to a kqueue watcher if a bound ever matters
while kill -0 "$PID" 2>/dev/null && [ "$i" -lt 3000 ]; do
  sleep 0.1
  i=$((i + 1))
done
kill -0 "$PID" 2>/dev/null && exit 0
exec "$@"
"#;
        Command::new("/bin/sh")
            .arg("-c")
            .arg(SCRIPT)
            .arg("slackless-relaunch")
            .arg(pid.to_string())
            .args(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("failed to launch relaunch helper: {e}"))
    }
}

#[cfg(not(target_os = "macos"))]
mod platform_install {
    use super::ReleaseInfo;

    pub(super) fn installed_bundle_version() -> Option<String> {
        None
    }

    pub(super) fn install_update(_release: &ReleaseInfo) -> Result<(), String> {
        Err("in-app updates are currently supported on macOS only".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calver_and_semver_comparison_works() {
        assert_eq!(parse_version("2026.11.24-01"), Some((2026, 11, 24, 1)));
        assert_eq!(parse_version("2026.11.24-12"), Some((2026, 11, 24, 12)));
        assert_eq!(parse_version("0.1.0"), Some((0, 1, 0, 0)));

        assert!(is_newer_version("2026.11.24-01", "0.1.0"));
        assert!(is_newer_version("2026.11.24-02", "2026.11.24-01"));
        assert!(is_newer_version("2026.11.24-10", "2026.11.24-09"));
        assert!(is_newer_version("2026.11.25-01", "2026.11.24-99"));
        assert!(!is_newer_version("2026.11.24-01", "2026.11.24-01"));
        assert!(!is_newer_version("2026.11.24-01", "2026.11.24-02"));
    }

    #[test]
    fn validates_asset_names_and_sha256_entries() {
        assert!(is_safe_asset_name(
            "Slackless-2026.11.24-03-macos-arm64.app.tar.gz"
        ));
        assert!(!is_safe_asset_name(""));
        assert!(!is_safe_asset_name(".."));
        assert!(!is_safe_asset_name("../evil.tar.gz"));
        assert!(!is_safe_asset_name("sub/evil.tar.gz"));
        assert!(!is_safe_asset_name("sub\\evil.tar.gz"));

        let good_hash = "a".repeat(64);
        let sums = format!("{good_hash}  Slackless-2026.11.24-03-macos-arm64.app.tar.gz\n");
        assert_eq!(
            find_sha256_entry(&sums, "Slackless-2026.11.24-03-macos-arm64.app.tar.gz"),
            Some(good_hash)
        );
        assert_eq!(find_sha256_entry(&sums, "other.tar.gz"), None);
        assert_eq!(
            find_sha256_entry("notahash  Slackless.tar.gz\n", "Slackless.tar.gz"),
            None
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn relaunch_helper_runs_its_command_only_after_the_pid_exits() {
        use std::ffi::OsStr;
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::time::Duration;

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDir(
            std::env::temp_dir().join(format!("slackless-gui-relaunch-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).expect("create temp dir");

        // The helper reports through a FIFO, so the test blocks on the result instead of polling.
        let fifo = dir.0.join("result");
        let status = Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let reader_fifo = fifo.clone();
        let reader = std::thread::spawn(move || {
            let file = std::fs::File::open(&reader_fifo).expect("open fifo");
            let mut line = String::new();
            let _ = BufReader::new(file).read_line(&mut line);
            let _ = tx.send(line);
        });

        // A child whose exit the test controls: `cat` ends once its stdin closes. The helper's
        // command records whether that PID was still alive when the helper got to running it.
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cat");
        let pid = child.id();
        let script =
            "if kill -0 \"$2\" 2>/dev/null; then echo alive > \"$1\"; else echo gone > \"$1\"; fi";
        platform_install::spawn_after_exit(
            pid,
            &[
                OsStr::new("/bin/sh"),
                OsStr::new("-c"),
                OsStr::new(script),
                OsStr::new("sh"),
                fifo.as_os_str(),
                OsStr::new(&pid.to_string()),
            ],
        )
        .expect("spawn helper");
        drop(child.stdin.take());
        child.wait().expect("cat exits");

        let result = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("helper must run its command after the pid exits");
        assert_eq!(result.trim(), "gone");
        reader.join().expect("reader thread");
    }

    #[test]
    fn parses_release_highlights_and_skips_install_section() {
        let body = r#"
## What's Changed

### Features
- Add cross-workspace CLI search (`abc1234`)
* Show release notes preview in Preferences (`def5678`)

### Bug Fixes
- Keep message scrolling smooth over hover actions

## Install / Update (macOS Apple Silicon)
- Run `slackless update --restart`
"#;
        assert_eq!(
            parse_release_highlights(body),
            vec![
                "Add cross-workspace CLI search",
                "Show release notes preview in Preferences",
                "Keep message scrolling smooth over hover actions",
            ]
        );
    }

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "slackless-updater-test-{name}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn concurrent_install_guard_rejects_second_install_and_releases_on_drop() {
        let parent = TestTempDir::new("install-guard");
        let first_stage = next_stage_dir(&parent.0);
        let second_stage = next_stage_dir(&parent.0);
        assert_ne!(
            first_stage, second_stage,
            "staging directories must have monotonic unique suffixes"
        );
        std::fs::create_dir_all(&first_stage).expect("create staging dir");
        let sentinel = first_stage.join("archive.part");
        std::fs::write(&sentinel, b"in-flight-download").expect("write sentinel");

        let dummy_release = ReleaseInfo {
            version: "2026.12.18-01".to_owned(),
            html_url: "https://example.com/release".to_owned(),
            asset_name: "Slackless-2026.12.18-01-macos-arm64.app.tar.gz".to_owned(),
            download_url: "https://example.com/archive.tar.gz".to_owned(),
            sha256_url: None,
            notes: Vec::new(),
            is_prerelease: false,
        };

        let guard = InstallGuard::try_acquire().expect("first guard acquires cleanly");
        let err = install_update(&dummy_release)
            .expect_err("second concurrent install_update must be rejected");
        assert_eq!(err, "An update installation is already in progress.");
        assert_eq!(
            std::fs::read(&sentinel).expect("first staging dir must remain untouched"),
            b"in-flight-download"
        );

        drop(guard);
        let reacquired = InstallGuard::try_acquire()
            .expect("dropping the first guard must release the install lock");
        drop(reacquired);
    }

    #[test]
    fn uninstall_cli_symlink_never_deletes_regular_file() {
        let dir = TestTempDir::new("regular-file");
        let binary = dir.0.join("slackless");
        std::fs::write(&binary, b"user-installed-binary").expect("write regular binary");

        uninstall_cli_symlink_in(std::slice::from_ref(&dir.0)).expect("skip regular file cleanly");
        assert!(binary.is_file(), "regular binary must never be deleted");
        assert_eq!(
            std::fs::read(&binary).expect("read preserved binary"),
            b"user-installed-binary"
        );
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_cli_symlink_continues_past_missing_or_unwritable_dir_and_skips_unrelated_symlink()
    {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = TestTempDir::new("uninstall-multi");
        let missing_dir = root.0.join("missing");
        let unwritable_dir = root.0.join("unwritable");
        let unrelated_dir = root.0.join("unrelated");
        let user_dir = root.0.join("local-bin");
        std::fs::create_dir_all(&unwritable_dir).expect("create unwritable dir");
        std::fs::create_dir_all(&unrelated_dir).expect("create unrelated dir");
        std::fs::create_dir_all(&user_dir).expect("create user dir");

        let slackless_target = root.0.join("Slackless.app/Contents/MacOS/slackless");
        let other_target = root.0.join("other-tool/bin/cli");

        let blocked_link = unwritable_dir.join("slackless");
        symlink(&slackless_target, &blocked_link).expect("symlink in unwritable dir");

        let unrelated_link = unrelated_dir.join("slackless");
        symlink(&other_target, &unrelated_link).expect("unrelated symlink");

        let user_link = user_dir.join("slackless");
        symlink(&slackless_target, &user_link).expect("symlink in user dir");

        // Make first existing dir read-only so unlinking inside it fails for non-root users.
        std::fs::set_permissions(&unwritable_dir, std::fs::Permissions::from_mode(0o555))
            .expect("chmod 0o555");

        let result = uninstall_cli_symlink_in(&[
            missing_dir,
            unwritable_dir.clone(),
            unrelated_dir,
            user_dir,
        ]);

        // Restore write bit immediately so TestTempDir cleanup always succeeds.
        let _ = std::fs::set_permissions(&unwritable_dir, std::fs::Permissions::from_mode(0o755));

        assert!(
            std::fs::symlink_metadata(&user_link).is_err(),
            "slackless symlink in second writable dir must still be removed"
        );
        assert!(
            std::fs::symlink_metadata(&unrelated_link).is_ok(),
            "symlink targeting an unrelated binary must not be deleted"
        );
        // When the blocked symlink could not be removed (standard non-root runs), an error is
        // surfaced while still having cleaned up the later candidate directory.
        if std::fs::symlink_metadata(&blocked_link).is_ok() {
            assert!(
                result.is_err(),
                "unremovable slackless symlink should report an error"
            );
        } else {
            assert!(result.is_ok());
        }
    }

    #[test]
    fn install_cli_symlink_errors_when_install_dir_unavailable() {
        let root = TestTempDir::new("install-no-home");
        let bundle = root.0.join("Slackless.app");
        let bundled_cli = bundle.join("Contents/MacOS/slackless");
        std::fs::create_dir_all(bundled_cli.parent().expect("parent")).expect("create bundle");
        std::fs::write(&bundled_cli, b"#!/bin/sh\n").expect("write bundled cli");

        let err = install_cli_symlink_in(Some(bundle.clone()), None)
            .expect_err("missing install directory must return Err instead of relative fallback");
        assert_eq!(err, "Cannot determine CLI install directory");

        let rel_err =
            install_cli_symlink_in(Some(bundle), Some(PathBuf::from(".local/bin/slackless")))
                .expect_err("relative install path must be rejected");
        assert_eq!(rel_err, "Cannot determine CLI install directory");
    }
}
