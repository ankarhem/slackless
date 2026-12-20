//! `files` listing, `download`, and `transcribe` commands.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use slackless_core::api::{DownloadError, FilesFilter};
use slackless_core::huddle::{TranscriptionProvider, resolve_local_file_provider};
use slackless_core::types::{File, FileId, TeamId};

use crate::archive::Archive;
use crate::output;
use crate::{Ctx, fail};

use super::session::{api_fail, api_for, resolve_channel};

static TRANSCRIBE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn clamp_files_limit(limit: u32) -> u32 {
    limit.clamp(1, 200)
}

pub(crate) fn format_files_list(files: &[File]) -> (serde_json::Value, String) {
    let json_files: Vec<serde_json::Value> = files
        .iter()
        .map(|f| {
            serde_json::json!({
                "id": f.id.as_str(),
                "name": f.name,
                "title": f.title,
                "filetype": f.filetype,
                "size": f.size,
                "user": f.user.as_ref().map(|u| u.as_str()),
                "permalink": f.permalink,
            })
        })
        .collect();
    let mut human = String::new();
    for f in files {
        let name = f
            .title
            .as_deref()
            .or(f.name.as_deref())
            .unwrap_or(f.id.as_str());
        let kind = f.filetype.as_deref().unwrap_or("file");
        let size = f.size.map_or_else(|| "-".to_owned(), |s| s.to_string());
        human.push_str(&format!("{}\t{kind}\t{size}\t{name}\n", f.id));
    }
    let json = serde_json::json!({ "count": files.len(), "files": json_files });
    (json, human)
}

/// `files [--channel <ch>] [--types <csv>] [--limit N]`
pub async fn run_files(
    ctx: &Ctx,
    flag: Option<&str>,
    channel_arg: Option<&str>,
    types: Option<String>,
    limit: u32,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let channel = channel_arg.map(|ch| resolve_channel(&session.workspace, ch).0);
    let filter = FilesFilter {
        channel,
        types,
        ..FilesFilter::workspace()
    };
    let page = match session
        .api
        .files_list(&filter, clamp_files_limit(limit), 1)
        .await
    {
        Ok(page) => page,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let (json, human) = format_files_list(&page.items);
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

/// Select the preferred authenticated download URL for a Slack file.
pub(crate) fn select_download_url(file: &File) -> Option<&str> {
    file.url_private_download
        .as_deref()
        .or(file.url_private.as_deref())
}

/// Sanitize a Slack file's display/file name into a single safe filename component: the
/// uploader-chosen name never reaches outside the folder or becomes a dot-file (`.envrc`).
pub(crate) fn sanitize_download_name(
    file_id: &str,
    name: Option<&str>,
    title: Option<&str>,
) -> String {
    let has_explicit = name.is_some() || title.is_some();
    let candidate = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| title.map(str::trim).filter(|s| !s.is_empty()));
    if let Some(raw) = candidate
        && let Some(clean) = Path::new(raw)
            .file_name()
            .map(|s| s.to_string_lossy().trim_start_matches('.').to_owned())
            .filter(|s| !s.is_empty())
    {
        return clean;
    }
    let safe_id: String = file_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let stem = if safe_id.is_empty() {
        "download"
    } else {
        safe_id.as_str()
    };
    if has_explicit || safe_id.is_empty() {
        format!("{stem}.bin")
    } else {
        stem.to_owned()
    }
}

/// Creates an empty file named `name` in `dir` to download into, numbering the name like a
/// browser (`report (1).pdf`) while it is taken, so a download never replaces or writes through
/// an existing file or symlink. Returns the path created.
pub(crate) fn create_numbered_file(dir: &Path, name: &str) -> std::io::Result<PathBuf> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut path = dir.join(name);
    let mut n: u64 = 0;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                n += 1;
                path = dir.join(format!("{stem} ({n}){ext}"));
            }
            Err(err) => return Err(err),
        }
    }
}

/// `download <FILE_ID> [--out PATH]`
pub async fn run_download(
    ctx: &Ctx,
    flag: Option<&str>,
    file_id: &str,
    out: Option<&Path>,
) -> Result<ExitCode> {
    let session = match api_for(ctx, flag) {
        Ok(s) => s,
        Err(exit) => return Ok(exit),
    };
    let file = match session.api.files_info(file_id).await {
        Ok(f) => f,
        Err(err) => return Ok(api_fail(ctx, &err)),
    };
    let Some(url) = select_download_url(&file) else {
        return Ok(fail(
            ctx,
            "no_download_url",
            "file has no downloadable private URL",
        ));
    };
    let safe_name = sanitize_download_name(file_id, file.name.as_deref(), file.title.as_deref());
    // `--out` names the exact destination; otherwise the uploader's name lands in the current
    // directory without replacing anything already there.
    let reserved = match out {
        Some(path) => Ok(path.to_path_buf()),
        None => create_numbered_file(Path::new(""), &safe_name),
    };
    let dest = match reserved {
        Ok(dest) => dest,
        Err(err) => {
            let target = out.unwrap_or(Path::new(&safe_name));
            return Ok(fail(
                ctx,
                "write_failed",
                &format!("writing {}: {err}", target.display()),
            ));
        }
    };
    let written = match session.api.download_file_to_path(url, &dest).await {
        Ok(written) => written,
        Err(err) => {
            // The numbered name was only held for this download: give it back.
            if out.is_none()
                && let Err(remove_err) = std::fs::remove_file(&dest)
            {
                eprintln!(
                    "slackless: could not remove the empty {} ({remove_err})",
                    dest.display()
                );
            }
            return Ok(download_fail(ctx, &err, &dest));
        }
    };
    output::emit(
        ctx.json,
        &serde_json::json!({
            "ok": true,
            "file_id": file_id,
            "name": safe_name,
            "bytes": written,
            "path": dest.display().to_string(),
        }),
        &format!("downloaded {} ({written} bytes)\n", dest.display()),
    );
    Ok(ExitCode::SUCCESS)
}

/// Reports a failed streamed download: a refusal from Slack or the network as [`api_fail`], a
/// local write failure as `write_failed`.
fn download_fail(ctx: &Ctx, err: &DownloadError, dest: &Path) -> ExitCode {
    match err {
        DownloadError::Api(err) => api_fail(ctx, err),
        DownloadError::Write(err) => fail(
            ctx,
            "write_failed",
            &format!("writing {}: {err}", dest.display()),
        ),
    }
}

/// Select the preferred authenticated media URL for transcribing a Slack video/audio file:
/// `extra["mp4"]` -> `url_private` -> `url_private_download`.
pub(crate) fn select_transcribe_media_url(file: &File) -> Option<&str> {
    file.extra
        .get("mp4")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            file.url_private
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            file.url_private_download
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

fn clean_media_ext(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('.');
    if !trimmed.is_empty()
        && trimmed.len() <= 8
        && trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

/// Infer a safe lowercase file extension for a downloaded Slack media file so native decoders
/// (e.g. `AVAssetReader`) recognize its container format.
pub(crate) fn infer_media_extension(file: &File, selected_url: &str) -> String {
    if file
        .extra
        .get("mp4")
        .and_then(|v| v.as_str())
        .map(str::trim)
        == Some(selected_url)
    {
        return "mp4".to_owned();
    }
    if let Some(ext) = file
        .name
        .as_deref()
        .or(file.title.as_deref())
        .and_then(|n| Path::new(n).extension())
        .and_then(|e| e.to_str())
        .and_then(clean_media_ext)
    {
        return ext;
    }
    if let Some(ext) = file.filetype.as_deref().and_then(clean_media_ext) {
        return ext;
    }
    let url_path = selected_url
        .split(['?', '#'])
        .next()
        .unwrap_or(selected_url);
    if let Some(ext) = Path::new(url_path)
        .extension()
        .and_then(|e| e.to_str())
        .and_then(clean_media_ext)
    {
        return ext;
    }
    "mp4".to_owned()
}

/// Format JSON and human output for `slackless transcribe`.
pub(crate) fn format_transcribe_result(
    file_id: &str,
    provider: TranscriptionProvider,
    indexed_messages: usize,
    text: &str,
) -> (serde_json::Value, String) {
    let provider_tag = provider.source_tag();
    let json = serde_json::json!({
        "ok": true,
        "file_id": file_id,
        "provider": provider_tag,
        "indexed_messages": indexed_messages,
        "text": text,
    });
    let human = format!(
        "transcribed {file_id} ({provider_tag}, indexed {indexed_messages} message(s)):\n{text}\n"
    );
    (json, human)
}

/// Private (`0700` on Unix) temporary directory removed recursively when dropped.
pub(crate) struct PrivateTempDir {
    path: PathBuf,
}

impl PrivateTempDir {
    /// Creates a uniquely named private subdirectory inside `parent` using atomic `mkdir`
    /// (`0700` on Unix) so downloaded media never lands directly in shared `/tmp`.
    pub(crate) fn create_in(parent: &Path, prefix: &str) -> std::io::Result<Self> {
        const MAX_ATTEMPTS: u32 = 32;
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut b = std::fs::DirBuilder::new();
            b.mode(0o700);
            b
        };
        #[cfg(not(unix))]
        let builder = std::fs::DirBuilder::new();
        let pid = std::process::id();
        for _ in 0..MAX_ATTEMPTS {
            let seq = TRANSCRIBE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = parent.join(format!("{prefix}-{pid}-{nanos}-{seq}"));
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            format!(
                "could not create private temporary directory in {} after {MAX_ATTEMPTS} attempts",
                parent.display()
            ),
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `transcribe <FILE_ID> [--file PATH] [--provider parakeet|whisper] [--workspace TEAM_ID]`
pub async fn run_transcribe(
    ctx: &Ctx,
    flag: Option<&str>,
    workspace: Option<&TeamId>,
    file_id: &str,
    local_file: Option<&Path>,
    preferred: TranscriptionProvider,
) -> Result<ExitCode> {
    let file_id = file_id.trim();
    if file_id.is_empty() {
        return Ok(fail(ctx, "invalid_args", "file_id cannot be empty"));
    }

    let (target_workspace, media_path, _temp_guard): (TeamId, PathBuf, Option<PrivateTempDir>) =
        if let Some(local_path) = local_file {
            if !local_path.is_file() {
                return Ok(fail(
                    ctx,
                    "file_not_found",
                    &format!("local file not found: {}", local_path.display()),
                ));
            }
            let Some(ws) = workspace else {
                return Ok(fail(
                    ctx,
                    "no_workspace",
                    "no workspace known for transcribing; pass --workspace TEAM_ID (or run `slackless auth login` first)",
                ));
            };
            (ws.clone(), local_path.to_path_buf(), None)
        } else {
            let session = match api_for(ctx, flag) {
                Ok(s) => s,
                Err(exit) => return Ok(exit),
            };
            if resolve_local_file_provider(preferred).is_none() {
                return Ok(fail(
                    ctx,
                    "transcribe_failed",
                    "No local transcription model is downloaded yet. Download Parakeet v3 or Whisper Turbo in Preferences → Audio & Video.",
                ));
            }
            let file = match session.api.files_info(file_id).await {
                Ok(f) => f,
                Err(err) => return Ok(api_fail(ctx, &err)),
            };
            let Some(url) = select_transcribe_media_url(&file) else {
                return Ok(fail(
                    ctx,
                    "no_media_url",
                    "file has no downloadable video/audio URL",
                ));
            };
            let ext = infer_media_extension(&file, url);
            let safe_id: String = file_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let temp_dir =
                match PrivateTempDir::create_in(&std::env::temp_dir(), "slackless-transcribe") {
                    Ok(dir) => dir,
                    Err(err) => {
                        return Ok(fail(
                            ctx,
                            "write_failed",
                            &format!("creating private temp directory: {err}"),
                        ));
                    }
                };
            let tmp_path = temp_dir.path().join(format!(
                "{}.{ext}",
                if safe_id.is_empty() { "file" } else { &safe_id },
            ));
            if let Err(err) = session.api.download_file_to_path(url, &tmp_path).await {
                return Ok(download_fail(ctx, &err, &tmp_path));
            }
            (session.workspace, tmp_path, Some(temp_dir))
        };

    let mut archive = Archive::open_or_create_rw(&target_workspace)?;
    let fid = FileId::from(file_id);
    let (used_provider, text, indexed_messages) = match slackless_core::transcribe_and_index_file(
        archive.store_mut(),
        &target_workspace,
        &fid,
        &media_path,
        preferred,
    ) {
        Ok(res) => res,
        Err(err) => return Ok(fail(ctx, "transcribe_failed", &err)),
    };

    let (json, human) = format_transcribe_result(file_id, used_provider, indexed_messages, &text);
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_temp_dir_creates_0700_dir_and_cleans_up_on_drop() {
        use std::os::unix::fs::PermissionsExt as _;

        let guard = PrivateTempDir::create_in(&std::env::temp_dir(), "slackless-transcribe-test")
            .expect("create private temp dir");
        let dir_path = guard.path().to_path_buf();
        assert!(dir_path.is_dir(), "private temp dir must exist");
        let mode = std::fs::metadata(&dir_path)
            .expect("temp dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "private temp dir must have 0700 permissions");

        let media_file = dir_path.join("F01.mp4");
        std::fs::write(&media_file, b"media-bytes").expect("write media inside private temp dir");
        assert!(media_file.is_file());

        drop(guard);

        assert!(
            !media_file.exists(),
            "dropping PrivateTempDir must remove files inside it"
        );
        assert!(
            !dir_path.exists(),
            "dropping PrivateTempDir must remove the directory itself"
        );
    }
}
