//! Authenticated file downloads, session download history (`Cmd+Shift+J`), and OS file/folder
//! reveal helpers.

use std::fs::OpenOptions;
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use gpui_kit::gpui::{App, AsyncApp, AsyncWindowContext, Global, PathPromptOptions, Window};
use slackless_core::Fetcher;
use slackless_platform::ShellOpener as _;

/// Saves message files into the user's Downloads folder, as Slack's app does, through the
/// core's signed-in client (Slack's file hosts need the session cookie).
pub(super) struct Downloader(pub(super) Fetcher);

impl Global for Downloader {}

/// Live mode: let [`download`] fetch through `fetcher`.
pub fn enable_downloads(fetcher: Fetcher, cx: &mut App) {
    cx.set_global(Downloader(fetcher));
}

/// Remove the active authenticated [`Fetcher`] (e.g. when switching to an offline/sample workspace)
/// so outgoing Slack session cookies are never retained globally.
pub fn disable_downloads(cx: &mut App) {
    if cx.has_global::<Downloader>() {
        cx.remove_global::<Downloader>();
    }
}

/// Clone the active authenticated [`Fetcher`] if signed in.
fn active_fetcher(cx: &App) -> Option<Fetcher> {
    cx.try_global::<Downloader>().map(|d| d.0.clone())
}

/// Resolve the authenticated [`Fetcher`] for `url`: when `url` is a Slack private file URL whose
/// embedded `team_id` matches a live registered workspace, route through that workspace's fetcher
/// (so pop-out windows and multi-workspace media/downloads never use another workspace's cookie);
/// otherwise fall back to the active workspace's [`Downloader`].
pub(crate) fn fetcher_for_url(url: &str, cx: &App) -> Option<Fetcher> {
    super::http::workspace_fetcher_for_url(url).or_else(|| active_fetcher(cx))
}

/// Fetch `url` through the core's client (live mode; `None` with nothing to fetch with).
pub fn fetch(
    url: String,
    cx: &App,
) -> Option<impl Future<Output = Result<Vec<u8>, String>> + Send + 'static + use<>> {
    let body = fetcher_for_url(&url, cx)?.get(url);
    Some(async move { body.await.map(Vec::from) })
}

/// Status of one file download initiated in this session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadStatus {
    InProgress,
    Completed(PathBuf),
    Failed(String),
}

/// One entry in the in-app Downloads list (`Cmd+Shift+J`).
#[derive(Clone, Debug)]
pub struct DownloadRecord {
    pub id: usize,
    pub name: String,
    pub url: String,
    pub bytes: Option<u64>,
    pub status: DownloadStatus,
}

/// Maximum number of finished (`Completed` / `Failed`) records kept in [`DownloadRegistry`].
/// Active (`InProgress`) downloads are never evicted.
const MAX_FINISHED_DOWNLOADS: usize = 200;

#[derive(Default)]
struct DownloadRegistry {
    next_id: usize,
    items: Vec<DownloadRecord>,
    custom_dir: Option<PathBuf>,
    ask_each_time: bool,
}

impl Global for DownloadRegistry {}

impl DownloadRegistry {
    fn register(&mut self, name: String, url: String) -> usize {
        self.next_id += 1;
        let id = self.next_id;
        self.items.push(DownloadRecord {
            id,
            name,
            url,
            bytes: None,
            status: DownloadStatus::InProgress,
        });
        id
    }

    fn complete(&mut self, id: usize, path: PathBuf, len: u64) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.bytes = Some(len);
            item.status = DownloadStatus::Completed(path);
        }
        self.prune_finished();
    }

    fn fail(&mut self, id: usize, err: String) {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.status = DownloadStatus::Failed(err);
        }
        self.prune_finished();
    }

    fn prune_finished(&mut self) {
        let finished = self
            .items
            .iter()
            .filter(|item| !matches!(item.status, DownloadStatus::InProgress))
            .count();
        if finished <= MAX_FINISHED_DOWNLOADS {
            return;
        }
        let mut excess = finished - MAX_FINISHED_DOWNLOADS;
        self.items.retain(|item| {
            if excess > 0 && !matches!(item.status, DownloadStatus::InProgress) {
                excess -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// Override the folder used by [`download`] (`None` reverts to `~/Downloads`).
pub fn set_download_dir(dir: Option<PathBuf>, cx: &mut App) {
    let reg = cx.default_global::<DownloadRegistry>();
    reg.custom_dir = dir;
}

/// Whether clicking Download prompts for a save location per file (`F-SHELL-190`).
pub fn set_ask_download_location(ask: bool, cx: &mut App) {
    let reg = cx.default_global::<DownloadRegistry>();
    reg.ask_each_time = ask;
}

/// Active download directory (custom preference if set, else `~/Downloads`).
pub fn effective_download_dir(cx: &App) -> Option<PathBuf> {
    if let Some(dir) = cx
        .try_global::<DownloadRegistry>()
        .and_then(|reg| reg.custom_dir.clone())
    {
        return Some(dir);
    }
    slackless_platform::paths::downloads_dir()
}

/// All downloads recorded in this session, newest first.
pub fn downloads(cx: &App) -> Vec<DownloadRecord> {
    cx.try_global::<DownloadRegistry>()
        .map(|reg| reg.items.iter().rev().cloned().collect())
        .unwrap_or_default()
}

/// Seed one InProgress, one Completed, and one Failed download record for headless UI tests.
#[cfg(test)]
pub(crate) fn seed_downloads_for_test(cx: &mut App) {
    let reg = cx.default_global::<DownloadRegistry>();
    reg.items.clear();
    let _in_prog = reg.register("archive.tar.gz".into(), "https://ex/a".into());
    let done = reg.register("spec.pdf".into(), "https://ex/b".into());
    let fail = reg.register("video.mp4".into(), "https://ex/c".into());
    reg.complete(done, std::env::temp_dir().join("spec.pdf"), 4096);
    reg.fail(fail, "connection reset".into());
}

/// Remove completed and failed entries from the in-app Downloads list.
pub fn clear_finished_downloads(cx: &mut App) {
    let reg = cx.default_global::<DownloadRegistry>();
    reg.items
        .retain(|item| matches!(item.status, DownloadStatus::InProgress));
}

/// Sanitize a remote or user-supplied filename into a single safe basename with no path
/// separators (`/` or `\`), parent-directory traversal (`..`), or NUL bytes. Falls back to
/// `"download"` when empty or unsafe.
pub(crate) fn sanitize_download_name(name: &str) -> String {
    let cleaned = name.replace('\0', "");
    let candidate = cleaned
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .map(str::trim)
        .unwrap_or("");
    if candidate.is_empty()
        || candidate == "."
        || candidate == ".."
        || candidate.trim_matches('.').is_empty()
    {
        return "download".to_owned();
    }
    Path::new(candidate)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty() && s != "." && s != ".." && !s.trim_matches('.').is_empty())
        .unwrap_or_else(|| "download".to_owned())
}

/// Reveal `path` in Finder (macOS) or the OS file manager.
pub fn reveal_in_finder(path: &Path) {
    if let Err(err) = slackless_platform::current().reveal_in_file_manager(path) {
        tracing::warn!(path = %path.display(), %err, "Failed to reveal file in file manager");
    }
}

/// Open `path` with the OS default application.
pub fn open_local_file(path: &Path) {
    if let Err(err) = slackless_platform::current().open_file(path) {
        tracing::warn!(path = %path.display(), %err, "Failed to open local file");
    }
}

enum DownloadDestination {
    /// Save into `dir` (or `~/Downloads`) with collision-avoiding numbering.
    DefaultFolder { dir: Option<PathBuf>, name: String },
    /// Write directly to the user-chosen path from a Save As dialog.
    ExplicitPath(PathBuf),
}

impl DownloadDestination {
    /// The path to download into: a new numbered file in the folder, created empty so no other
    /// download takes the name, or the path picked in the Save dialog.
    fn reserve(&self) -> Result<PathBuf, String> {
        match self {
            DownloadDestination::DefaultFolder { dir, name } => reserve_download(dir.clone(), name),
            DownloadDestination::ExplicitPath(dest) => Ok(dest.clone()),
        }
    }

    /// Quarantines a finished download, or gives back the name a failed one reserved (a failed
    /// download never touches the path itself).
    fn finish(
        &self,
        path: PathBuf,
        written: Result<u64, String>,
    ) -> Result<(PathBuf, u64), String> {
        match written {
            Ok(len) => {
                slackless_platform::current().quarantine_download(&path);
                Ok((path, len))
            }
            Err(err) => {
                if matches!(self, DownloadDestination::DefaultFolder { .. })
                    && let Err(remove_err) = std::fs::remove_file(&path)
                {
                    tracing::warn!(
                        path = %path.display(),
                        error = %remove_err,
                        "could not remove a failed download's empty file"
                    );
                }
                Err(err)
            }
        }
    }

    fn success_notification(&self, path: &Path) -> (&'static str, String) {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        match self {
            DownloadDestination::DefaultFolder { .. } => {
                let folder = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Downloads".to_owned());
                ("Downloaded", format!("{file} saved to {folder}."))
            }
            DownloadDestination::ExplicitPath(_) => ("Saved", file.into_owned()),
        }
    }

    fn failure_title(&self) -> &'static str {
        match self {
            DownloadDestination::DefaultFolder { .. } => "Download failed",
            DownloadDestination::ExplicitPath(_) => "Save failed",
        }
    }
}

/// Shared download execution pipeline used by [`download`], [`download_as`] and
/// `save_download`: from the background executor, `write` fills the file reserved for
/// `destination` and resolves to its length; then the listed download `id` is updated in
/// `DownloadRegistry`, the user notified, and the window refreshed.
async fn execute_download<F>(
    write: impl FnOnce(PathBuf) -> F + Send + 'static,
    id: Option<usize>,
    destination: DownloadDestination,
    cx: &mut AsyncWindowContext,
) where
    F: Future<Output = Result<u64, String>> + Send + 'static,
{
    let fail_title = destination.failure_title();
    let saved = cx
        .background_executor()
        .spawn(async move {
            let res = match destination.reserve() {
                Ok(path) => {
                    let written = write(path.clone()).await;
                    destination.finish(path, written)
                }
                Err(e) => Err(e),
            };
            let success_msg = res
                .as_ref()
                .ok()
                .map(|(path, _)| destination.success_notification(path));
            (res, success_msg)
        })
        .await;
    let mut saved = Some(saved);
    let updated = cx.update(|window, cx| {
        let Some(saved) = saved.take() else {
            return;
        };
        let reg = cx.default_global::<DownloadRegistry>();
        match saved {
            (Ok((path, len)), Some((title, message))) => {
                if let Some(id) = id {
                    reg.complete(id, path, len);
                }
                crate::actions::notify(title, message, window, cx);
            }
            (Ok((path, len)), None) => {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                let message = file.into_owned();
                if let Some(id) = id {
                    reg.complete(id, path, len);
                }
                crate::actions::notify("Saved", message, window, cx);
            }
            (Err(e), _) => {
                if let Some(id) = id {
                    reg.fail(id, e.clone());
                }
                crate::actions::notify(fail_title, e, window, cx);
            }
        }
        window.refresh();
    });
    if updated.is_err()
        && let Some((res, _)) = saved.take()
    {
        // Originating window closed while the download was in flight: still transition the
        // `DownloadRecord` out of `InProgress` and refresh remaining windows.
        AsyncApp::update(cx, |cx| {
            if let Some(id) = id {
                let reg = cx.default_global::<DownloadRegistry>();
                match res {
                    Ok((path, len)) => reg.complete(id, path, len),
                    Err(e) => reg.fail(id, e),
                }
            }
            cx.refresh_windows();
        });
    }
}

fn start_download_to_dir(
    fetcher: Fetcher,
    url: String,
    name: String,
    dir: Option<PathBuf>,
    window: &mut Window,
    cx: &mut App,
) {
    let id = cx
        .default_global::<DownloadRegistry>()
        .register(name.clone(), url.clone());
    window.refresh();
    let destination = DownloadDestination::DefaultFolder { dir, name };
    window
        .spawn(cx, async move |cx| {
            let write = move |path| fetcher.download_to_path(url, path);
            execute_download(write, Some(id), destination, cx).await;
        })
        .detach();
}

/// Download `url` into ~/Downloads as `name` (`name (1).png` when that is taken), track it in
/// the in-app Downloads list, and notify when it finishes.
pub fn download(url: String, name: String, window: &mut Window, cx: &mut App) {
    if cx
        .try_global::<DownloadRegistry>()
        .is_some_and(|reg| reg.ask_each_time)
    {
        download_as(url, name, window, cx);
        return;
    }
    let Some(fetcher) = fetcher_for_url(&url, cx) else {
        crate::actions::notify(
            "Download",
            "Downloads need a signed-in workspace.",
            window,
            cx,
        );
        return;
    };
    let dir = effective_download_dir(cx);
    start_download_to_dir(fetcher, url, name, dir, window, cx);
}

/// Download a batch of `(url, name)` files (e.g. a gallery's "Download all"). When
/// `ask_each_time` is enabled and multiple files are queued, prompts ONCE for a target folder
/// instead of spawning N simultaneous Save As dialogs.
pub fn download_all(items: Vec<(String, String)>, window: &mut Window, cx: &mut App) {
    if items.len() <= 1 {
        if let Some((url, name)) = items.into_iter().next() {
            download(url, name, window, cx);
        }
        return;
    }
    let resolved: Vec<(Fetcher, String, String)> = items
        .into_iter()
        .filter_map(|(url, name)| {
            let fetcher = fetcher_for_url(&url, cx)?;
            Some((fetcher, url, name))
        })
        .collect();
    if resolved.is_empty() {
        crate::actions::notify(
            "Download",
            "Downloads need a signed-in workspace.",
            window,
            cx,
        );
        return;
    }
    let ask_each_time = cx
        .try_global::<DownloadRegistry>()
        .is_some_and(|reg| reg.ask_each_time);
    if ask_each_time {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose folder for downloads".into()),
        });
        window
            .spawn(cx, async move |cx| {
                let Ok(Ok(Some(paths))) = rx.await else {
                    return;
                };
                let Some(dir) = paths.into_iter().next() else {
                    return;
                };
                let _ = cx.update(|window, cx| {
                    for (fetcher, url, name) in resolved {
                        start_download_to_dir(fetcher, url, name, Some(dir.clone()), window, cx);
                    }
                });
            })
            .detach();
        return;
    }
    let dir = effective_download_dir(cx);
    for (fetcher, url, name) in resolved {
        start_download_to_dir(fetcher, url, name, dir.clone(), window, cx);
    }
}

/// Prompt for a destination path ("Save as…"), then download `url` directly to that path.
pub fn download_as(url: String, name: String, window: &mut Window, cx: &mut App) {
    let Some(fetcher) = fetcher_for_url(&url, cx) else {
        crate::actions::notify(
            "Save as",
            "Downloads need a signed-in workspace.",
            window,
            cx,
        );
        return;
    };
    let start_dir = effective_download_dir(cx).unwrap_or_else(|| PathBuf::from("."));
    let safe_name = sanitize_download_name(&name);
    let rx = cx.prompt_for_new_path(&start_dir, Some(&safe_name));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let disp = dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| safe_name.clone());
            let id = match cx.update(|window, cx| {
                let id = cx
                    .default_global::<DownloadRegistry>()
                    .register(disp.clone(), url.clone());
                window.refresh();
                id
            }) {
                Ok(id) => Some(id),
                Err(_) => Some(AsyncApp::update(cx, |cx| {
                    let id = cx
                        .default_global::<DownloadRegistry>()
                        .register(disp, url.clone());
                    cx.refresh_windows();
                    id
                })),
            };
            let write = move |path| fetcher.download_to_path(url, path);
            execute_download(write, id, DownloadDestination::ExplicitPath(dest), cx).await;
        })
        .detach();
}

/// Save `bytes` the app made itself (the canvas PDF) into Downloads as `name` (`name (1).pdf`
/// when that is taken), with the toast a finished download shows. It stays out of the in-app
/// Downloads list, whose Retry fetches a URL again.
pub fn save_download(name: String, bytes: Vec<u8>, window: &mut Window, cx: &mut App) {
    let dir = effective_download_dir(cx);
    let destination = DownloadDestination::DefaultFolder { dir, name };
    let write = move |path: PathBuf| async move {
        std::fs::write(&path, &bytes)
            .map(|()| bytes.len() as u64)
            .map_err(|e| e.to_string())
    };
    window
        .spawn(cx, async move |cx| {
            execute_download(write, None, destination, cx).await;
        })
        .detach();
}

/// Creates an empty `dir`/`name` (or ~/Downloads/`name`) to download into, numbering the name
/// like a browser when it is taken, and returns its path.
fn reserve_download(dir: Option<PathBuf>, name: &str) -> Result<PathBuf, String> {
    let dir = match dir {
        Some(dir) => dir,
        None => slackless_platform::paths::downloads_dir().ok_or("no downloads folder")?,
    };
    let _ = std::fs::create_dir_all(&dir);
    // A name from Slack never reaches outside the folder.
    let name = sanitize_download_name(name);
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_owned(), format!(".{ext}")),
        _ => (name.clone(), String::new()),
    };
    let mut path = dir.join(&name);
    for n in 1.. {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                path = dir.join(format!("{stem} ({n}){ext}"));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    unreachable!("the numbering never runs out")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_registry_caps_finished_history_without_evicting_in_progress() {
        let mut reg = DownloadRegistry::default();
        let active_early = reg.register("still-running-1.bin".into(), "https://ex/active1".into());
        let mut finished_ids = Vec::new();
        for i in 0..(MAX_FINISHED_DOWNLOADS + 25) {
            let id = reg.register(format!("file-{i}.bin"), format!("https://ex/{i}"));
            if i % 5 == 0 {
                reg.fail(id, "timeout".into());
            } else {
                reg.complete(id, PathBuf::from(format!("/tmp/file-{i}.bin")), i as u64);
            }
            finished_ids.push(id);
        }
        let active_late = reg.register("still-running-2.bin".into(), "https://ex/active2".into());

        let finished_count = reg
            .items
            .iter()
            .filter(|r| !matches!(r.status, DownloadStatus::InProgress))
            .count();
        assert_eq!(finished_count, MAX_FINISHED_DOWNLOADS);
        assert_eq!(reg.items.len(), MAX_FINISHED_DOWNLOADS + 2);
        assert!(
            reg.items.iter().any(|r| r.id == active_early),
            "early active InProgress download must never be evicted"
        );
        assert!(
            reg.items.iter().any(|r| r.id == active_late),
            "late active InProgress download must remain"
        );
        // Oldest 25 finished records must be evicted; newest 200 must remain.
        for &old_id in &finished_ids[..25] {
            assert!(!reg.items.iter().any(|r| r.id == old_id));
        }
        for &kept_id in &finished_ids[25..] {
            assert!(reg.items.iter().any(|r| r.id == kept_id));
        }
    }

    #[test]
    fn download_names_are_sanitized_numbered_and_freed_on_failure() {
        let dir = std::env::temp_dir().join(format!("slackless-dl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let p1 = reserve_download(Some(dir.clone()), "../../secret/report.pdf").unwrap();
        assert_eq!(p1, dir.join("report.pdf"));
        assert!(p1.is_file(), "the name is held while the download runs");

        let p2 = reserve_download(Some(dir.clone()), "report.pdf").unwrap();
        assert_eq!(p2, dir.join("report (1).pdf"));

        let p3 = reserve_download(Some(dir.clone()), "report.pdf").unwrap();
        assert_eq!(p3, dir.join("report (2).pdf"));

        let no_ext = reserve_download(Some(dir.clone()), "README").unwrap();
        assert_eq!(no_ext, dir.join("README"));
        let no_ext_2 = reserve_download(Some(dir.clone()), "README").unwrap();
        assert_eq!(no_ext_2, dir.join("README (1)"));

        // A failed download gives its name back instead of leaving an empty file.
        let failing = DownloadDestination::DefaultFolder {
            dir: Some(dir.clone()),
            name: "report.pdf".to_owned(),
        };
        let reserved = failing.reserve().unwrap();
        assert_eq!(reserved, dir.join("report (3).pdf"));
        assert!(
            failing
                .finish(reserved.clone(), Err("connection reset".to_owned()))
                .is_err()
        );
        assert!(!reserved.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_preserves_saved_files_for_default_and_explicit_destinations() {
        let dir =
            std::env::temp_dir().join(format!("slackless-dl-finish-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let saved: Vec<PathBuf> = [
            DownloadDestination::DefaultFolder {
                dir: Some(dir.clone()),
                name: "Installer.zip".to_owned(),
            },
            DownloadDestination::ExplicitPath(dir.join("Chosen.zip")),
        ]
        .iter()
        .map(|destination| {
            let path = destination.reserve().unwrap();
            std::fs::write(&path, b"PK").unwrap();
            destination.finish(path, Ok(2)).unwrap().0
        })
        .collect();

        assert_eq!(saved.len(), 2);
        for path in saved {
            assert_eq!(std::fs::read(&path).unwrap(), b"PK");
            #[cfg(target_os = "macos")]
            {
                let out = std::process::Command::new("/usr/bin/xattr")
                    .args(["-p", "com.apple.quarantine"])
                    .arg(&path)
                    .output()
                    .expect("run /usr/bin/xattr");
                assert!(
                    out.status.success(),
                    "finished download must carry com.apple.quarantine xattr"
                );
                let val = String::from_utf8_lossy(&out.stdout);
                assert!(val.contains(";Slackless;"), "unexpected xattr: {val}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn downloads_registry_clear_and_save_download_write_to_configured_temp_dir(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui_kit::gpui::AppContext as _;

        let dir =
            std::env::temp_dir().join(format!("slackless-dl-gpui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dl dir");

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            gpui_kit::base::Root::new(cx.new(|_| gpui::Empty), window, cx)
        });

        let expected_dir = dir.clone();
        vcx.update(|window, cx| {
            set_download_dir(Some(expected_dir.clone()), cx);
            assert_eq!(effective_download_dir(cx), Some(expected_dir.clone()));

            // Register three entries: one stays InProgress, one Completed, one Failed.
            let (id_prog, id_done, id_fail) = {
                let reg = cx.default_global::<DownloadRegistry>();
                let a = reg.register("in_progress.bin".into(), "https://ex/1".into());
                let b = reg.register("done.txt".into(), "https://ex/2".into());
                let c = reg.register("fail.txt".into(), "https://ex/3".into());
                reg.complete(b, expected_dir.join("done.txt"), 12);
                reg.fail(c, "network timeout".into());
                (a, b, c)
            };

            let snap = downloads(cx);
            assert_eq!(snap.len(), 3);
            assert!(
                snap.iter()
                    .any(|r| r.id == id_done && matches!(r.status, DownloadStatus::Completed(_)))
            );
            assert!(
                snap.iter()
                    .any(|r| r.id == id_fail && matches!(r.status, DownloadStatus::Failed(_)))
            );

            // Clearing finished removes Completed and Failed while keeping InProgress.
            clear_finished_downloads(cx);
            let remaining = downloads(cx);
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].id, id_prog);

            // `save_download` writes bytes directly into the configured download dir.
            save_download(
                "canvas-export.pdf".into(),
                b"%PDF-1.4\n".to_vec(),
                window,
                cx,
            );
        });
        vcx.run_until_parked();

        let saved_path = dir.join("canvas-export.pdf");
        assert_eq!(
            std::fs::read(&saved_path).expect("save_download must write file"),
            b"%PDF-1.4\n"
        );

        use gpui_kit::component::WindowExt as _;

        // Offline download & download_as notify without crashing, and ask_each_time delegates cleanly.
        let before_n = vcx.update(|window, cx| {
            disable_downloads(cx);
            window.notifications(cx).len()
        });
        vcx.update(|window, cx| {
            download("https://ex/f".into(), "f.bin".into(), window, cx);
            set_ask_download_location(true, cx);
            download("https://ex/g".into(), "g.bin".into(), window, cx);
            set_ask_download_location(false, cx);
        });
        let after_n = vcx.update(|window, cx| window.notifications(cx).len());
        assert!(after_n >= before_n + 2);

        // execute_download covers DefaultFolder failure cleanup and ExplicitPath success/failure.
        let (id_fail_def, id_ok_exp, id_fail_exp) = vcx.update(|window, cx| {
            let reg = cx.default_global::<DownloadRegistry>();
            let a = reg.register("broken.bin".into(), "https://ex/broken".into());
            let b = reg.register("explicit.txt".into(), "https://ex/exp".into());
            let c = reg.register("explicit-fail.txt".into(), "https://ex/expf".into());
            let dir_fail = dir.clone();
            let exp_ok = dir.join("explicit.txt");
            let exp_fail = dir.join("explicit-fail.txt");
            window
                .spawn(cx, async move |cx| {
                    execute_download(
                        |_| async { Err("upstream 500".to_owned()) },
                        Some(a),
                        DownloadDestination::DefaultFolder {
                            dir: Some(dir_fail),
                            name: "broken.bin".into(),
                        },
                        cx,
                    )
                    .await;
                    execute_download(
                        |path| async move {
                            std::fs::write(&path, b"hello").map_err(|e| e.to_string())?;
                            Ok(5)
                        },
                        Some(b),
                        DownloadDestination::ExplicitPath(exp_ok),
                        cx,
                    )
                    .await;
                    execute_download(
                        |_| async { Err("disk full".to_owned()) },
                        Some(c),
                        DownloadDestination::ExplicitPath(exp_fail),
                        cx,
                    )
                    .await;
                })
                .detach();
            (a, b, c)
        });
        vcx.run_until_parked();
        assert!(!dir.join("broken.bin").exists());
        assert_eq!(std::fs::read(dir.join("explicit.txt")).unwrap(), b"hello");
        vcx.update(|_, cx| {
            let list = downloads(cx);
            assert!(list.iter().any(|r| {
                r.id == id_fail_def
                    && matches!(&r.status, DownloadStatus::Failed(e) if e == "upstream 500")
            }));
            assert!(list.iter().any(|r| {
                r.id == id_ok_exp
                    && matches!(r.status, DownloadStatus::Completed(_))
                    && r.bytes == Some(5)
            }));
            assert!(list.iter().any(|r| {
                r.id == id_fail_exp
                    && matches!(&r.status, DownloadStatus::Failed(e) if e == "disk full")
            }));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_download_name_strips_traversal_separators_and_nul() {
        assert_eq!(sanitize_download_name("../../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_download_name("../../secret/report.pdf"),
            "report.pdf"
        );
        assert_eq!(
            sanitize_download_name(r"..\..\Windows\System32\cmd.exe"),
            "cmd.exe"
        );
        assert_eq!(sanitize_download_name(".."), "download");
        assert_eq!(sanitize_download_name("."), "download");
        assert_eq!(sanitize_download_name("..."), "download");
        assert_eq!(sanitize_download_name("foo/.."), "download");
        assert_eq!(sanitize_download_name("///"), "download");
        assert_eq!(sanitize_download_name("   "), "download");
        assert_eq!(sanitize_download_name("evil\0name.txt"), "evilname.txt");
        assert_eq!(
            sanitize_download_name("normal-report.v2.pdf"),
            "normal-report.v2.pdf"
        );
    }

    #[gpui::test]
    fn closed_window_download_completes_and_fails_without_sticking_in_progress(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!(
            "slackless-dl-closed-win-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dl dir");

        let _main_win = cx.add_window(|_, _| gpui::Empty);
        let popout_win = cx.add_window(|_, _| gpui::Empty);

        let (ok_id, fail_id) = {
            let mut vcx = gpui::VisualTestContext::from_window(popout_win.into(), cx);
            let ids = vcx.update(|window, cx| {
                let (ok_id, fail_id) = {
                    let reg = cx.default_global::<DownloadRegistry>();
                    (
                        reg.register("popout-ok.txt".into(), "https://ex/ok".into()),
                        reg.register("popout-fail.txt".into(), "https://ex/fail".into()),
                    )
                };
                let ok_dir = dir.clone();
                let fail_dir = dir.clone();
                window
                    .spawn(cx, async move |cx| {
                        execute_download(
                            |path| async move {
                                std::fs::write(&path, b"payload").map_err(|e| e.to_string())?;
                                Ok(7)
                            },
                            Some(ok_id),
                            DownloadDestination::DefaultFolder {
                                dir: Some(ok_dir),
                                name: "popout-ok.txt".into(),
                            },
                            cx,
                        )
                        .await;
                        execute_download(
                            |_| async { Err("connection dropped".to_owned()) },
                            Some(fail_id),
                            DownloadDestination::DefaultFolder {
                                dir: Some(fail_dir),
                                name: "popout-fail.txt".into(),
                            },
                            cx,
                        )
                        .await;
                    })
                    .detach();
                // Close the originating pop-out window immediately while downloads are in flight.
                window.remove_window();
                (ok_id, fail_id)
            });
            vcx.run_until_parked();
            ids
        };

        cx.update(|cx| {
            let list = downloads(cx);
            assert!(
                list.iter().any(|r| {
                    r.id == ok_id
                        && matches!(r.status, DownloadStatus::Completed(_))
                        && r.bytes == Some(7)
                }),
                "closed-window download must transition to Completed via AsyncApp fallback"
            );
            assert!(
                list.iter().any(|r| {
                    r.id == fail_id
                        && matches!(&r.status, DownloadStatus::Failed(e) if e == "connection dropped")
                }),
                "closed-window failed download must transition to Failed via AsyncApp fallback"
            );
        });
        assert_eq!(
            std::fs::read(dir.join("popout-ok.txt")).expect("read saved file"),
            b"payload"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn download_all_notifies_once_when_offline(cx: &mut gpui::TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::gpui::AppContext as _;

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let (_root, vcx) = cx.add_window_view(|window, cx| {
            gpui_kit::base::Root::new(cx.new(|_| gpui::Empty), window, cx)
        });
        vcx.update(|window, cx| {
            disable_downloads(cx);
            set_ask_download_location(true, cx);
            let before = window.notifications(cx).len();
            download_all(
                vec![
                    ("https://ex/1.png".into(), "1.png".into()),
                    ("https://ex/2.png".into(), "2.png".into()),
                    ("https://ex/3.png".into(), "3.png".into()),
                ],
                window,
                cx,
            );
            assert_eq!(
                window.notifications(cx).len(),
                before + 1,
                "offline batch download must emit a single notification instead of N"
            );
            set_ask_download_location(false, cx);
        });
    }

    #[gpui::test]
    fn fetcher_for_url_routes_to_owning_workspace_even_when_other_workspace_or_offline_active(
        cx: &mut gpui::TestAppContext,
    ) {
        let make_fetcher = |team: &str, cookie: &str| {
            let session = slackless_core::auth::Session {
                team_id: slackless_core::types::TeamId::from(team),
                user_id: slackless_core::types::UserId::from("U0DL"),
                workspace_url: "https://acme.slack.com".into(),
                xoxc_token: "xoxc-test".into(),
                d_cookie: cookie.into(),
            };
            let store = slackless_core::store::Store::open_in_memory().expect("store");
            let handle = slackless_core::Client::start_with_endpoints(
                session,
                store,
                "http://127.0.0.1:1/api/",
                "ws://127.0.0.1:1/",
            )
            .expect("start core");
            let fetcher = handle.fetcher();
            let _ = handle.shutdown();
            fetcher
        };

        let team_a = "T0DLA1";
        let team_b = "T0DLB2";
        let fetcher_a = make_fetcher(team_a, "xoxd-dl-a");
        let fetcher_b = make_fetcher(team_b, "xoxd-dl-b");
        let url_a = format!("https://files.slack.com/files-pri/{team_a}-F1/report.pdf");
        let url_b = format!("https://files.slack.com/files-pri/{team_b}-F2/spec.pdf");
        let url_other = "https://files.slack.com/files-pri/T0DLOTHER-F3/other.pdf";

        let tok_a = super::super::http::register_workspace_fetcher(team_a.to_owned(), fetcher_a);

        cx.update(|cx| {
            // Active workspace is B, while A is registered in the workspace fetcher table.
            enable_downloads(fetcher_b, cx);

            let picked_a = fetcher_for_url(&url_a, cx).expect("team A download fetcher");
            assert_eq!(
                picked_a.file_cookie_header(&url_a).as_deref(),
                Some("d=xoxd-dl-a")
            );
            let picked_b = fetcher_for_url(&url_b, cx).expect("team B fallback fetcher");
            assert_eq!(
                picked_b.file_cookie_header(&url_b).as_deref(),
                Some("d=xoxd-dl-b")
            );
            let picked_other = fetcher_for_url(url_other, cx).expect("active fallback fetcher");
            assert_eq!(
                picked_other.file_cookie_header(url_other).as_deref(),
                Some("d=xoxd-dl-b")
            );

            // Switching to an offline workspace clears Downloader, yet team A's pop-out download
            // still resolves via its registered live fetcher while unregistered URLs return None.
            disable_downloads(cx);
            let offline_a = fetcher_for_url(&url_a, cx).expect("live team A while offline");
            assert_eq!(
                offline_a.file_cookie_header(&url_a).as_deref(),
                Some("d=xoxd-dl-a")
            );
            assert!(
                fetcher_for_url(url_other, cx).is_none(),
                "unregistered team must never borrow another workspace's cookie while offline"
            );
        });

        super::super::http::unregister_workspace_fetcher(team_a, Some(tok_a));
    }
}
