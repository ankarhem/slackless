use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use slackless_core::embeddings::{
    Embedder, EmbeddingDownloadProgress, EmbeddingModel, OnnxEmbedder, delete_embedding_model,
    detect_embedding_model_setup, download_embedding_model_async,
};
use slackless_core::read_synced_spans;
use slackless_core::semantic_index::{
    SemanticIndexReport, default_semantic_index_stats, index_disk_archives,
    open_default_semantic_index,
};
use slackless_core::store::SemanticIndex;
use slackless_core::types::time::format_bytes;
use slackless_core::types::{ChannelId, TeamId};

use super::all_workspace_ids;
use crate::archive::{self, Archive, format_channel_name};
use crate::cli::{ArchiveIndexSemanticArgs, ArchivePruneArgs, SemanticModelCommand};
use crate::output::{archive_hint, empty_local, fail_no_archive, fail_no_workspace};
use crate::{Ctx, fail, output};
use slackless_core::maintenance::{
    MediaCachePolicy, PruneReport, prune_default_media_caches, prune_default_semantic_index,
};
use slackless_core::store::IntegrityMode;

/// Parameters for formatting archive stats in human-readable form.
pub(crate) struct StatsSummary<'a> {
    pub workspace: &'a str,
    pub db_path: Option<&'a Path>,
    pub db_bytes: u64,
    pub messages: u64,
    pub revisions: u64,
    pub conversations: u64,
    pub users: u64,
    pub offline_queued: u64,
}

pub(crate) fn cmd_stats(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    breakdown: bool,
) -> Result<ExitCode> {
    let Some(workspace) = workspace else {
        return Ok(empty_local(
            ctx,
            serde_json::json!({
                "workspace": null,
                "db_path": null,
                "archive_exists": false,
                "db_bytes": 0,
                "messages": 0,
                "revisions": 0,
                "conversations": 0,
                "users": 0,
                "offline_queued": 0,
            }),
            "reading archive stats",
        ));
    };
    let db_path = archive::store_path(workspace);
    let Some(archive) = Archive::open(workspace)
        .with_context(|| format!("opening local archive for {workspace}"))?
    else {
        if ctx.json {
            output::emit_json(&serde_json::json!({
                "workspace": workspace.as_str(),
                "db_path": db_path.as_ref().map(|p| p.display().to_string()),
                "archive_exists": false,
                "db_bytes": 0,
                "messages": 0,
                "revisions": 0,
                "conversations": 0,
                "users": 0,
                "offline_queued": 0,
            }));
        } else {
            archive_hint(workspace);
        }
        return Ok(ExitCode::SUCCESS);
    };
    let (json, human) = build_stats_report(workspace, db_path.as_deref(), &archive, breakdown)?;
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn build_stats_report(
    workspace: &TeamId,
    db_path: Option<&Path>,
    archive: &Archive,
    breakdown: bool,
) -> Result<(serde_json::Value, String)> {
    let store = archive.store();
    let stats = store
        .stats(workspace)
        .with_context(|| format!("reading local archive stats for {workspace}"))?;
    let detail = if breakdown {
        Some(
            store
                .storage_breakdown(workspace, 10)
                .with_context(|| format!("reading archive breakdown for {workspace}"))?,
        )
    } else {
        None
    };
    let mut json = serde_json::json!({
        "workspace": workspace.as_str(),
        "db_path": db_path.map(|p| p.display().to_string()),
        "archive_exists": true,
        "db_bytes": stats.db_bytes(),
        "messages": stats.messages,
        "revisions": stats.revisions,
        "conversations": stats.conversations,
        "users": stats.users,
        "offline_queued": stats.offline_queued,
    });
    let mut human = format_stats_human(&StatsSummary {
        workspace: workspace.as_str(),
        db_path,
        db_bytes: stats.db_bytes(),
        messages: stats.messages,
        revisions: stats.revisions,
        conversations: stats.conversations,
        users: stats.users,
        offline_queued: stats.offline_queued,
    });
    if let Some(detail) = detail {
        if let Some(obj) = json.as_object_mut() {
            obj.insert(
                "tables".to_owned(),
                serde_json::json!(
                    detail
                        .tables
                        .iter()
                        .map(|(name, rows)| serde_json::json!({"table": name, "rows": rows}))
                        .collect::<Vec<_>>()
                ),
            );
            obj.insert(
                "top_channels".to_owned(),
                serde_json::json!(detail
                    .top_channels
                    .iter()
                    .map(|(id, name, rows)| serde_json::json!({"id": id, "name": name, "messages": rows}))
                    .collect::<Vec<_>>()),
            );
        }
        human.push_str("\nTables:\n");
        for (name, rows) in &detail.tables {
            human.push_str(&format!("  {name:<18} {rows}\n"));
        }
        if !detail.top_channels.is_empty() {
            human.push_str("\nTop channels by message count:\n");
            for (id, name, rows) in &detail.top_channels {
                let label = name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .map(format_channel_name)
                    .unwrap_or_else(|| id.clone());
                human.push_str(&format!("  {label:<28} {rows} ({id})\n"));
            }
        }
    }
    Ok((json, human))
}

pub(crate) fn cmd_vacuum(ctx: &Ctx, workspace: Option<&TeamId>) -> Result<ExitCode> {
    let Some(workspace) = workspace else {
        return Ok(fail_no_workspace(ctx, "compacting the archive"));
    };
    let Some(mut archive) = Archive::open_rw(workspace)
        .with_context(|| format!("opening local archive for {workspace}"))?
    else {
        return Ok(fail_no_archive(ctx, workspace));
    };
    let (json, human) = vacuum_store_report(workspace, archive.store_mut())?;
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn vacuum_store_report(
    workspace: &TeamId,
    store: &mut slackless_core::store::Store,
) -> Result<(serde_json::Value, String)> {
    let before = store
        .stats(workspace)
        .with_context(|| format!("reading pre-vacuum archive stats for {workspace}"))?
        .db_bytes();
    store
        .vacuum()
        .with_context(|| format!("compacting local archive for {workspace}"))?;
    let after = store
        .stats(workspace)
        .with_context(|| format!("reading post-vacuum archive stats for {workspace}"))?
        .db_bytes();
    let reclaimed = before.saturating_sub(after);
    let json = serde_json::json!({
        "ok": true,
        "workspace": workspace.as_str(),
        "before_bytes": before,
        "after_bytes": after,
        "reclaimed_bytes": reclaimed,
    });
    let human = format!(
        "Compacted {workspace}: {} -> {} (reclaimed {})\n",
        format_bytes(before),
        format_bytes(after),
        format_bytes(reclaimed),
    );
    Ok((json, human))
}

pub(crate) fn format_stats_human(summary: &StatsSummary<'_>) -> String {
    let path = summary
        .db_path
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "(unknown)".to_owned());
    let size = format_bytes(summary.db_bytes);
    format!(
        "Workspace:\t{}\nDatabase:\t{path} ({size})\nMessages:\t{} ({} revisions)\nConversations:\t{}\nUsers:\t\t{}\nOffline queue:\t{}\n",
        summary.workspace,
        summary.messages,
        summary.revisions,
        summary.conversations,
        summary.users,
        summary.offline_queued,
    )
}

/// `archive check`: run `PRAGMA quick_check` (or `integrity_check` with `--full`) on the local
/// archive. Exits non-zero when SQLite reports problems.
pub(crate) fn cmd_archive_check(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    full: bool,
) -> Result<ExitCode> {
    let Some(workspace) = workspace else {
        return Ok(fail_no_workspace(ctx, "checking archive integrity"));
    };
    let Some(path) = archive::store_path(workspace).filter(|p| p.is_file()) else {
        return Ok(fail_no_archive(ctx, workspace));
    };
    let mode = if full {
        IntegrityMode::Full
    } else {
        IntegrityMode::Quick
    };
    let (json, human, ok) = archive_check_report(workspace, &path, mode);
    output::emit(ctx.json, &json, &human);
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Integrity report for the archive at `path` as `(json, human, ok)`. An archive SQLite cannot
/// even open counts as a failed check rather than a command error.
pub(crate) fn archive_check_report(
    workspace: &TeamId,
    path: &Path,
    mode: IntegrityMode,
) -> (serde_json::Value, String, bool) {
    let outcome = Archive::open_read_only_path(path)
        .map_err(|e| e.to_string())
        .and_then(|a| a.ok_or_else(|| "archive file not found".to_owned()))
        .and_then(|archive| {
            let store = archive.store();
            let report = store
                .integrity_check_with(mode)
                .map_err(|e| e.to_string())?;
            let info = store.file_info().unwrap_or_default();
            Ok((report, info))
        });
    let (ok, problems, elapsed_ms, info) = match outcome {
        Ok((report, info)) => (report.ok, report.problems, report.elapsed_ms, info),
        Err(err) => (false, vec![err], 0, Default::default()),
    };
    let json = serde_json::json!({
        "ok": ok,
        "workspace": workspace.as_str(),
        "db_path": path.display().to_string(),
        "mode": mode,
        "check": mode.pragma(),
        "problems": problems,
        "elapsed_ms": elapsed_ms,
        "db_bytes": info.db_bytes,
        "wal_bytes": info.wal_bytes,
        "freelist_bytes": info.freelist_bytes,
    });
    let mut human = format!(
        "Workspace:\t{}\nDatabase:\t{} ({}, WAL {}, {} reclaimable)\nIntegrity:\t{} ({}, {} ms)\n",
        workspace.as_str(),
        path.display(),
        format_bytes(info.db_bytes),
        format_bytes(info.wal_bytes),
        format_bytes(info.freelist_bytes),
        if ok { "ok" } else { "FAILED" },
        mode.pragma(),
        elapsed_ms,
    );
    for problem in &problems {
        human.push_str(&format!("  - {problem}\n"));
    }
    if !ok {
        human.push_str(
            "Back up the archive (`slackless archive backup <path>`), then clear the local cache in the app to re-sync.\n",
        );
    }
    (json, human, ok)
}

/// `archive backup <output_path>`: consistent online snapshot of the local archive.
pub(crate) fn cmd_archive_backup(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    output: &Path,
) -> Result<ExitCode> {
    let Some(workspace) = workspace else {
        return Ok(fail_no_workspace(ctx, "backing up the archive"));
    };
    let Some(path) = archive::store_path(workspace).filter(|p| p.is_file()) else {
        return Ok(fail_no_archive(ctx, workspace));
    };
    let (json, human) = archive_backup_report(workspace, &path, output)?;
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

/// Back up the archive at `source` to `dest`, returning `(json, human)`.
pub(crate) fn archive_backup_report(
    workspace: &TeamId,
    source: &Path,
    dest: &Path,
) -> Result<(serde_json::Value, String)> {
    let archive = Archive::open_path(source)
        .with_context(|| format!("opening local archive {}", source.display()))?
        .with_context(|| format!("local archive {} not found", source.display()))?;
    let started = std::time::Instant::now();
    let bytes = archive
        .store()
        .backup_to(dest)
        .with_context(|| format!("backing up {workspace} to {}", dest.display()))?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let written = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    let json = serde_json::json!({
        "ok": true,
        "workspace": workspace.as_str(),
        "source": source.display().to_string(),
        "output": written.display().to_string(),
        "bytes": bytes,
        "elapsed_ms": elapsed_ms,
    });
    let human = format!(
        "Backed up {workspace} to {} ({}, {elapsed_ms} ms)\n",
        written.display(),
        format_bytes(bytes),
    );
    Ok((json, human))
}

/// `archive prune`: apply size/age retention to every media cache directory.
pub(crate) fn cmd_archive_prune(ctx: &Ctx, args: &ArchivePruneArgs) -> Result<ExitCode> {
    let policy = MediaCachePolicy::from_mb_days(args.max_mb, args.max_days);
    let report = prune_default_media_caches(policy);
    let semantic = if args.semantic {
        Some(prune_default_semantic_index().map_err(|e| anyhow::anyhow!(e))?)
    } else {
        None
    };
    let (json, human) = prune_report_output(policy, &report, semantic);
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn prune_report_output(
    policy: MediaCachePolicy,
    report: &PruneReport,
    semantic_pruned: Option<usize>,
) -> (serde_json::Value, String) {
    let json = serde_json::json!({
        "ok": true,
        "policy": policy,
        "media": report,
        "semantic_vectors_pruned": semantic_pruned,
    });
    let mut human = format!(
        "Media cache:\tremoved {} file(s) ({}); {} file(s) ({}) remain\n",
        report.removed_files,
        format_bytes(report.removed_bytes),
        report.remaining_files,
        format_bytes(report.remaining_bytes),
    );
    if let Some(n) = semantic_pruned {
        human.push_str(&format!("Semantic index:\tpruned {n} orphaned vector(s)\n"));
    }
    (json, human)
}

/// Per-channel archive backfill coverage row for `slackless archive status`.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ArchiveChannelStatusRow {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub messages: u64,
    pub complete: bool,
    pub oldest_ts: Option<String>,
    pub newest_ts: Option<String>,
}

/// `archive status`: show per-channel local backfill progress and archive coverage.
pub(crate) fn cmd_archive_status(ctx: &Ctx, workspace: Option<&TeamId>) -> Result<ExitCode> {
    let Some(workspace) = workspace else {
        return Ok(empty_local(
            ctx,
            serde_json::json!({
                "workspace": null,
                "archive_exists": false,
                "total_channels": 0,
                "completed_channels": 0,
                "synced_channels": 0,
                "total_messages": 0,
                "db_bytes": 0,
                "channels": [],
            }),
            "reading archive backfill status",
        ));
    };
    let archive = Archive::open(workspace)
        .with_context(|| format!("opening local archive for {workspace}"))?;
    if archive.is_none() && !ctx.json {
        archive_hint(workspace);
        return Ok(ExitCode::SUCCESS);
    }
    cmd_archive_status_in_archive(ctx, workspace, archive.as_ref())
}

pub(crate) fn cmd_archive_status_in_archive(
    ctx: &Ctx,
    workspace: &TeamId,
    archive: Option<&Archive>,
) -> Result<ExitCode> {
    let Some(archive) = archive else {
        output::emit(
            ctx.json,
            &serde_json::json!({
                "workspace": workspace.as_str(),
                "archive_exists": false,
                "total_channels": 0,
                "completed_channels": 0,
                "synced_channels": 0,
                "total_messages": 0,
                "db_bytes": 0,
                "channels": [],
            }),
            "",
        );
        return Ok(ExitCode::SUCCESS);
    };

    let (json, human) = build_archive_status_report(workspace, archive)?;
    output::emit(ctx.json, &json, &human);
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn build_archive_status_report(
    workspace: &TeamId,
    archive: &Archive,
) -> Result<(serde_json::Value, String)> {
    let store = archive.store();
    let stats = store
        .stats(workspace)
        .with_context(|| format!("reading local archive stats for {workspace}"))?;
    // A failed read is reported rather than shown as "nothing synced yet".
    let spans = read_synced_spans(store, workspace).unwrap_or_else(|err| {
        eprintln!(
            "slackless: could not read the stored backfill progress of {workspace} ({err}); showing no synced spans"
        );
        HashMap::new()
    });
    let counts = store
        .channel_message_counts(workspace)
        .with_context(|| format!("reading channel message counts for {workspace}"))?;
    let channels = archive
        .channels(workspace)
        .with_context(|| format!("listing channels for {workspace}"))?;
    let dms = archive
        .dms(workspace)
        .with_context(|| format!("listing dms for {workspace}"))?;

    let mut by_id: HashMap<ChannelId, (String, String)> = HashMap::new();
    for ch in channels.into_iter().chain(dms) {
        by_id.insert(ch.id.clone(), (ch.label(), ch.kind));
    }

    let mut all_ids: BTreeMap<String, ChannelId> = BTreeMap::new();
    for id in by_id.keys() {
        all_ids.insert(id.as_str().to_owned(), id.clone());
    }
    for id in spans.keys() {
        all_ids.insert(id.as_str().to_owned(), id.clone());
    }
    for id in counts.keys() {
        all_ids.insert(id.as_str().to_owned(), id.clone());
    }

    let mut rows: Vec<ArchiveChannelStatusRow> = all_ids
        .into_values()
        .map(|id| {
            let (label, kind) = by_id
                .get(&id)
                .cloned()
                .unwrap_or_else(|| (id.as_str().to_owned(), "unknown".to_owned()));
            let span = spans.get(&id);
            let messages = counts.get(&id).copied().unwrap_or(0);
            ArchiveChannelStatusRow {
                id: id.as_str().to_owned(),
                label,
                kind,
                messages,
                complete: span.is_some_and(|s| s.complete()),
                oldest_ts: span
                    .and_then(|s| s.oldest())
                    .map(|ts| ts.as_str().to_owned()),
                newest_ts: span
                    .and_then(|s| s.newest())
                    .map(|ts| ts.as_str().to_owned()),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.complete
            .cmp(&a.complete)
            .then_with(|| b.messages.cmp(&a.messages))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });

    let total_channels = rows.len();
    let completed_channels = rows.iter().filter(|r| r.complete).count();
    let synced_channels = rows
        .iter()
        .filter(|r| r.complete || r.messages > 0 || r.oldest_ts.is_some())
        .count();

    let mut human = format!(
        "Workspace:\t{}\nArchive size:\t{}\nMessages:\t{}\nBackfilled:\t{completed_channels}/{total_channels} complete ({synced_channels} with local history)\n",
        workspace.as_str(),
        format_bytes(stats.db_bytes()),
        stats.messages,
    );
    if !rows.is_empty() {
        human.push('\n');
        for row in &rows {
            let status = if row.complete {
                "complete"
            } else if row.messages > 0 || row.oldest_ts.is_some() {
                "partial"
            } else {
                "idle"
            };
            human.push_str(&format!(
                "{}\t{}\t{status}\t{} msgs\toldest={}\n",
                row.id,
                row.label,
                row.messages,
                row.oldest_ts.as_deref().unwrap_or("-"),
            ));
        }
    }

    let json = serde_json::json!({
        "workspace": workspace.as_str(),
        "archive_exists": true,
        "total_channels": total_channels,
        "completed_channels": completed_channels,
        "synced_channels": synced_channels,
        "total_messages": stats.messages,
        "db_bytes": stats.db_bytes(),
        "channels": rows,
    });
    Ok((json, human))
}

/// Reports embedding-model download progress on stderr for humans; `--json` output stays clean.
pub(crate) fn download_progress(json_mode: bool) -> impl Fn(EmbeddingDownloadProgress) {
    move |p| {
        if json_mode {
            return;
        }
        let pct = p
            .total_bytes
            .filter(|&t| t > 0)
            .map(|t| format!(" ({}%)", (p.downloaded_bytes * 100 / t).min(100)))
            .unwrap_or_default();
        eprintln!(
            "[{}/{}] {} {}{}",
            p.file_index,
            p.file_count,
            p.file_name,
            format_bytes(p.downloaded_bytes),
            pct
        );
    }
}

/// `archive semantic-model status | download | delete`.
pub(crate) async fn cmd_archive_semantic_model(
    ctx: &Ctx,
    command: SemanticModelCommand,
) -> Result<ExitCode> {
    match command {
        SemanticModelCommand::Status { model } => emit_semantic_model_status(ctx, model.into()),
        SemanticModelCommand::Download { model } => {
            let model = EmbeddingModel::from(model);
            let dir = download_embedding_model_async(model, download_progress(ctx.json))
                .await
                .map_err(|e| anyhow::anyhow!("downloading embedding model: {e}"))?;
            let status = detect_embedding_model_setup(model);
            let human = format!(
                "Downloaded {} to {} ({})\n",
                model.slug(),
                dir.display(),
                format_bytes(status.disk_bytes)
            );
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "model": model.slug(),
                    "model_ready": status.model_ready,
                    "model_path": status.model_path.display().to_string(),
                    "disk_bytes": status.disk_bytes,
                    "dims": status.dims,
                }),
                &human,
            );
            Ok(ExitCode::SUCCESS)
        }
        SemanticModelCommand::Delete { model } => {
            let model = EmbeddingModel::from(model);
            let reclaimed = delete_embedding_model(model)
                .map_err(|e| anyhow::anyhow!("deleting embedding model: {e}"))?;
            let human = format!(
                "Removed {} (reclaimed {})\n",
                model.slug(),
                format_bytes(reclaimed)
            );
            output::emit(
                ctx.json,
                &serde_json::json!({
                    "ok": true,
                    "model": model.slug(),
                    "reclaimed_bytes": reclaimed,
                }),
                &human,
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn emit_semantic_model_status(ctx: &Ctx, model: EmbeddingModel) -> Result<ExitCode> {
    let setup = detect_embedding_model_setup(model);
    let idx_stats = default_semantic_index_stats();
    let idx_path = slackless_core::paths::semantic_index_path();
    let human = format!(
        "Model:\t\t{} ({})\nModel path:\t{} ({})\nIndex path:\t{} ({})\nIndexed docs:\t{} total ({} messages, {} snippets, {} canvases, {} file transcripts, {} huddle transcripts)\nWorkspaces:\t{}\n",
        model.slug(),
        if setup.model_ready {
            "ready"
        } else {
            "not downloaded"
        },
        setup.model_path.display(),
        if setup.model_ready {
            format_bytes(setup.disk_bytes)
        } else {
            setup.download_size_hint.clone()
        },
        idx_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(unknown)".to_owned()),
        format_bytes(idx_stats.db_bytes),
        idx_stats.total_docs,
        idx_stats.messages,
        idx_stats.snippets,
        idx_stats.canvases,
        idx_stats.file_transcripts,
        idx_stats.huddle_transcripts,
        idx_stats.workspaces,
    );
    output::emit(
        ctx.json,
        &serde_json::json!({
            "model": model.slug(),
            "model_ready": setup.model_ready,
            "model_path": setup.model_path.display().to_string(),
            "model_bytes": setup.disk_bytes,
            "download_size_hint": setup.download_size_hint,
            "dims": setup.dims,
            "index_path": idx_path.as_ref().map(|p| p.display().to_string()),
            "index": idx_stats,
        }),
        &human,
    );
    Ok(ExitCode::SUCCESS)
}

/// `archive index-semantic`: incrementally embed messages, snippets, canvases, and transcripts
/// into `semantic_index.sqlite`.
pub(crate) async fn cmd_archive_index_semantic(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    args: ArchiveIndexSemanticArgs,
) -> Result<ExitCode> {
    let model = EmbeddingModel::from(args.model);

    // Resolve existing archive files before downloading the model or clearing semantic_index.sqlite
    // so missing workspaces/archives fail fast without downloading 25-35 MB or wiping vectors.
    let archives: Vec<(TeamId, PathBuf)> = if args.single_workspace {
        let Some(ws) = workspace else {
            return Ok(fail_no_workspace(ctx, "indexing semantic vectors"));
        };
        let Some(path) = archive::store_path(ws).filter(|p| p.is_file()) else {
            return Ok(fail_no_archive(ctx, ws));
        };
        vec![(ws.clone(), path)]
    } else {
        all_workspace_ids(ctx.sessions(), archive::stored_team_ids())
            .into_iter()
            .filter_map(|ws| {
                archive::store_path(&ws)
                    .filter(|p| p.is_file())
                    .map(|p| (ws, p))
            })
            .collect()
    };

    if archives.is_empty() {
        return Ok(empty_local(
            ctx,
            serde_json::json!({
                "ok": true,
                "workspaces_indexed": [],
                "total_seen": 0,
                "embedded": 0,
                "skipped_unchanged": 0,
                "pruned": 0,
            }),
            "indexing semantic vectors",
        ));
    }

    let mut setup = detect_embedding_model_setup(model);
    if !setup.model_ready {
        if args.download {
            download_embedding_model_async(model, download_progress(ctx.json))
                .await
                .map_err(|e| anyhow::anyhow!("downloading embedding model: {e}"))?;
            setup = detect_embedding_model_setup(model);
        } else {
            return Ok(fail(
                ctx,
                "semantic_model_missing",
                &format!(
                    "local embedding model {} is not downloaded ({}). Re-run with `--download` or run `slackless archive semantic-model download --model {}`.",
                    model.slug(),
                    setup.download_size_hint,
                    model.slug()
                ),
            ));
        }
    }

    let embedder = OnnxEmbedder::load_from_dir(model, &setup.model_path)
        .map_err(|e| anyhow::anyhow!("loading ONNX embedding model: {e}"))?;
    let mut index = open_default_semantic_index().map_err(|e| anyhow::anyhow!("{e}"))?;
    if args.rebuild {
        if args.single_workspace {
            for (ws, _) in &archives {
                index.delete_workspace(ws).with_context(|| {
                    format!("clearing semantic vectors for {ws} before rebuild")
                })?;
            }
        } else {
            index
                .clear()
                .context("clearing semantic_index.sqlite before rebuild")?;
        }
    }
    let report = index_semantic_archives_with_embedder(ctx, &archives, &mut index, &embedder)?;
    emit_semantic_index_report(ctx, &report, &index)?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn index_semantic_archives_with_embedder(
    ctx: &Ctx,
    archives: &[(TeamId, PathBuf)],
    index: &mut SemanticIndex,
    embedder: &dyn Embedder,
) -> Result<SemanticIndexReport> {
    let json_mode = ctx.json;
    index_disk_archives(archives, index, embedder, |prog| {
        if !json_mode && prog.total > 0 {
            eprintln!(
                "Indexing {} ({}/{} docs; {} embedded, {} unchanged)",
                prog.workspace, prog.processed, prog.total, prog.embedded, prog.skipped
            );
        }
    })
    .map_err(|e| anyhow::anyhow!("{e}"))
}

pub(crate) fn emit_semantic_index_report(
    ctx: &Ctx,
    report: &SemanticIndexReport,
    index: &SemanticIndex,
) -> Result<()> {
    let stats = index.stats().context("reading semantic index stats")?;
    let human = format!(
        "Indexed {} workspace(s) with {} ({} dims)\nDocuments:\t{} seen ({} embedded, {} skipped unchanged, {} pruned)\nTotal indexed:\t{} ({})\n",
        report.workspaces_indexed.len(),
        report.model_id,
        report.dims,
        report.total_seen,
        report.embedded,
        report.skipped_unchanged,
        report.pruned,
        stats.total_docs,
        format_bytes(stats.db_bytes),
    );
    output::emit(
        ctx.json,
        &serde_json::json!({
            "ok": true,
            "report": report,
            "index": stats,
        }),
        &human,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use slackless_core::store::Store;
    use slackless_core::types::{Conversation, Message, Ts};
    use slackless_core::{HistorySpan, Synced, write_synced_spans};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn archive_check_and_status_reports_cover_recovery_hint_and_channel_states() {
        let dir = std::env::temp_dir().join(format!(
            "slackless-cli-maint-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let ws = TeamId::from("T_MAINT");
        let ok_db = dir.join("ok.sqlite");
        let corrupt_db = dir.join("corrupt.sqlite");
        std::fs::write(&corrupt_db, b"not a valid sqlite file").expect("write corrupt");

        {
            let mut store = Store::open(&ok_db).expect("open store");
            store
                .upsert_conversations(
                    &ws,
                    &[
                        Conversation {
                            id: ChannelId::from("C_DONE"),
                            name: Some("done".into()),
                            is_channel: true,
                            is_member: true,
                            ..Conversation::default()
                        },
                        Conversation {
                            id: ChannelId::from("C_PARTIAL"),
                            name: Some("partial".into()),
                            is_channel: true,
                            is_member: true,
                            ..Conversation::default()
                        },
                        Conversation {
                            id: ChannelId::from("C_IDLE"),
                            name: Some("idle".into()),
                            is_channel: true,
                            is_member: true,
                            ..Conversation::default()
                        },
                        // A second idle channel, so "with local history" (complete + partial)
                        // cannot equal complete + idle by coincidence.
                        Conversation {
                            id: ChannelId::from("C_QUIET"),
                            name: Some("quiet".into()),
                            is_channel: true,
                            is_member: true,
                            ..Conversation::default()
                        },
                    ],
                )
                .expect("upsert conversations");
            store
                .upsert_messages(
                    &ws,
                    &ChannelId::from("C_PARTIAL"),
                    &[
                        Message {
                            ts: Ts::from("1700000100.000100"),
                            text: "one".into(),
                            ..Message::default()
                        },
                        Message {
                            ts: Ts::from("1700000200.000100"),
                            text: "two".into(),
                            ..Message::default()
                        },
                    ],
                )
                .expect("upsert partial messages");
            write_synced_spans(
                &mut store,
                &ws,
                &HashMap::from([(
                    ChannelId::from("C_DONE"),
                    Synced::from(HistorySpan {
                        oldest: Ts::from("1700000001.000000"),
                        newest: Ts::from("1700000002.000000"),
                        complete: true,
                    }),
                )]),
            )
            .expect("write synced spans");
        }

        // Healthy archive omits the recovery hint; corrupt archive prints it.
        let (ok_json, ok_human, ok) = archive_check_report(&ws, &ok_db, IntegrityMode::Quick);
        assert!(ok && ok_json["ok"] == true);
        assert!(
            !ok_human.contains("Back up the archive"),
            "healthy check must not print recovery hint: {ok_human}"
        );

        let (bad_json, bad_human, bad_ok) =
            archive_check_report(&ws, &corrupt_db, IntegrityMode::Quick);
        assert!(!bad_ok && bad_json["ok"] == false);
        assert!(
            bad_human.contains("Back up the archive"),
            "failed check must print recovery hint: {bad_human}"
        );

        // Status distinguishes complete (1), partial via messages > 0 without span (1), and idle (2).
        let archive = Archive::open_path(&ok_db)
            .expect("open")
            .expect("archive exists");
        let (status_json, status_human) =
            build_archive_status_report(&ws, &archive).expect("status report");
        assert_eq!(status_json["total_channels"], 4);
        assert_eq!(status_json["completed_channels"], 1);
        assert_eq!(status_json["synced_channels"], 2);
        assert!(
            status_human.contains("C_DONE\t#done\tcomplete\t0 msgs"),
            "{status_human}"
        );
        assert!(
            status_human.contains("C_PARTIAL\t#partial\tpartial\t2 msgs\toldest=-"),
            "{status_human}"
        );
        assert!(
            status_human.contains("C_IDLE\t#idle\tidle\t0 msgs\toldest=-"),
            "{status_human}"
        );

        drop(archive);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
