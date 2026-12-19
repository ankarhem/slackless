//! Local archive reads: `search`, `read`, `thread`, and `export`. Every command builds a
//! [`Payload`] here; the CLI prints it and the MCP server returns the JSON.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use slackless_core::api::{HistoryOpts, SlackApi};
use slackless_core::auth::Session;
use slackless_core::domain::mrkdwn::mrkdwn_to_plain;
use slackless_core::embeddings::{
    Embedder, EmbeddingModel, OnnxEmbedder, detect_embedding_model_setup,
};
use slackless_core::export::{
    ChannelWindow, ExportArtifact, ExportFormat as CoreExportFormat, ExportOptions, ExportRequest,
    export_request, read_channel_window,
};
use slackless_core::search::{
    SearchHitKind, UnifiedSearchHit, UnifiedSearchResults, search_disk_archives,
};
use slackless_core::semantic_index::{hybrid_search_disk_archives, open_existing_semantic_index};
use slackless_core::store::{
    SearchMode, SearchQuery, SearchSort, SemanticIndex, Store, StoredMessage,
};
use slackless_core::types::time::now_epoch_secs;
use slackless_core::types::{ChannelId, FileId, TeamId, Ts, UserId};

use super::{CmdError, Payload, all_workspace_ids, parse_since_cutoff, raw_channel_id};
use crate::archive::{self, Archive, ConversationRow};
use crate::cli::ExportFormat;
use crate::live::session::resolve_channel_with;
use crate::output::{self, MessageView};
use crate::{Ctx, emit_payload, fail, run_local};

/// Every `(workspace, archive file)` a multi-workspace command reads: each workspace known
/// from `sessions` or from an archive on disk.
pub(crate) fn all_archives(sessions: &[Session]) -> Vec<(TeamId, PathBuf)> {
    all_workspace_ids(sessions, archive::stored_team_ids())
        .into_iter()
        .filter_map(|ws| {
            archive::store_path(&ws)
                .filter(|path| path.is_file())
                .map(|path| (ws, path))
        })
        .collect()
}

fn sort_name(sort: SearchSort) -> &'static str {
    match sort {
        SearchSort::Recent => "recent",
        SearchSort::Relevant => "relevant",
    }
}

// -----------------------------------------------------------------------------
// Search
// -----------------------------------------------------------------------------

pub(crate) struct SearchAllOpts<'a> {
    pub(crate) limit: usize,
    pub(crate) sort: SearchSort,
    pub(crate) format: Option<ExportFormat>,
    pub(crate) out: Option<&'a Path>,
    pub(crate) include_deleted: bool,
}

/// One unified hit as the all-workspace search rows: the message row plus its workspace and
/// what matched (snippet, canvas, or transcript).
pub(crate) fn unified_hit_to_json(hit: &UnifiedSearchHit) -> serde_json::Value {
    let inner = &hit.message;
    let reactions: Vec<output::ReactionRow> = inner
        .reactions
        .iter()
        .map(|r| output::ReactionRow {
            name: r.name.clone(),
            count: r.count,
        })
        .collect();
    let files: Vec<String> = inner
        .files
        .iter()
        .filter_map(|f| f.name.clone().or_else(|| f.title.clone()))
        .collect();
    let mut obj = serde_json::json!({
        "workspace": hit.workspace.as_str(),
        "workspace_name": hit.workspace_name,
        "channel": hit.channel.as_str(),
        "channel_name": hit.channel_name,
        "ts": inner.ts.as_str(),
        "user": inner.user.as_ref().map(|u| u.as_str()),
        "user_name": hit.user_name,
        "bot_id": inner.bot_id.as_ref().map(|b| b.as_str()),
        "text": inner.text,
        "thread_ts": inner.thread_ts.as_ref().map(|ts| ts.as_str()),
        "subtype": inner.subtype.as_ref().map(|s| s.as_str()),
        "deleted": hit.deleted,
        "edited": inner.edited.is_some(),
        "reply_count": inner.reply_count,
        "reactions": reactions,
        "files": files,
        "permalink": inner.permalink,
        "kind": hit.kind,
    });
    if let Some(map) = obj.as_object_mut() {
        let file_refs: Vec<output::FileRef> = inner
            .files
            .iter()
            .filter(|f| !f.id.as_str().is_empty())
            .map(|f| output::FileRef {
                id: f.id.as_str().to_owned(),
                name: f.name.clone(),
                title: f.title.clone(),
                filetype: f.filetype.clone(),
            })
            .collect();
        if !file_refs.is_empty() {
            map.insert("file_refs".to_owned(), serde_json::json!(file_refs));
        }
        if let Some(fid) = &hit.transcript_file_id {
            map.insert(
                "transcript_file_id".to_owned(),
                serde_json::json!(fid.as_str()),
            );
        }
        if let Some(excerpt) = &hit.transcript_excerpt {
            map.insert("transcript_excerpt".to_owned(), serde_json::json!(excerpt));
        }
        if let Some(rank) = hit.rank {
            map.insert("rank".to_owned(), serde_json::json!(rank));
        }
        if let Some(score) = hit.semantic_score {
            map.insert("semantic_score".to_owned(), serde_json::json!(score));
        }
    }
    obj
}

fn unified_hit_human_line(hit: &UnifiedSearchHit) -> String {
    let ws = hit.workspace.as_str();
    let ch = hit
        .channel_name
        .as_deref()
        .unwrap_or_else(|| hit.channel.as_str());
    let who = hit
        .user_name
        .as_deref()
        .or_else(|| hit.message.user.as_ref().map(|u| u.as_str()))
        .or_else(|| hit.message.bot_id.as_ref().map(|b| b.as_str()))
        .unwrap_or("unknown");
    let deleted = if hit.deleted { " (deleted)" } else { "" };
    let kind_tag = match hit.kind {
        SearchHitKind::Message => "",
        SearchHitKind::Snippet => " [snippet]",
        SearchHitKind::Canvas => " [canvas]",
        SearchHitKind::FileTranscript => " [transcript]",
    };
    let plain = mrkdwn_to_plain(&hit.message.text);
    let body = match (&hit.transcript_excerpt, plain.trim().is_empty()) {
        (Some(excerpt), true) => excerpt.clone(),
        (Some(excerpt), false) if hit.kind == SearchHitKind::FileTranscript => {
            format!("{plain} — {excerpt}")
        }
        _ => plain,
    };
    format!(
        "{ws}\t{ch}\t{}\t{who}:{deleted}{kind_tag} {body}\n",
        hit.message.ts.as_str()
    )
}

fn format_unified_markdown_export(
    query: &str,
    all_workspaces: bool,
    hits: &[UnifiedSearchHit],
) -> String {
    let mut out = if all_workspaces {
        format!("# Search (all workspaces): {query}\n\n")
    } else {
        format!("# Search: {query}\n\n")
    };
    for hit in hits {
        let ws = hit
            .workspace_name
            .as_deref()
            .map(|n| format!("{n} (`{}`)", hit.workspace.as_str()))
            .unwrap_or_else(|| format!("`{}`", hit.workspace.as_str()));
        let ch = hit
            .channel_name
            .as_deref()
            .unwrap_or_else(|| hit.channel.as_str());
        let author = hit
            .user_name
            .as_deref()
            .or_else(|| hit.message.user.as_ref().map(|u| u.as_str()))
            .or_else(|| hit.message.bot_id.as_ref().map(|b| b.as_str()))
            .unwrap_or("unknown");
        let deleted = if hit.deleted { " _(deleted)_" } else { "" };
        let kind = match hit.kind {
            SearchHitKind::Message => String::new(),
            other => format!(" _[{}]_ ", other.label()),
        };
        out.push_str(&format!(
            "**{author}** in {ch} · {ws} (`{}`){deleted}{kind}\n\n",
            hit.message.ts.as_str()
        ));
        if !hit.message.text.is_empty() {
            out.push_str(&hit.message.text);
            out.push_str("\n\n");
        }
        if let Some(excerpt) = &hit.transcript_excerpt {
            out.push_str(&format!("> _Transcript:_ {excerpt}\n\n"));
        }
        out.push_str("---\n\n");
    }
    out
}

/// The unified search document both surfaces return (plus `mode` and `model` for a
/// semantic search), with the tab-separated lines.
pub(crate) fn search_all_document(
    query: &str,
    all_workspaces: bool,
    semantic: Option<(&str, &str)>,
    sort: SearchSort,
    results: &UnifiedSearchResults,
) -> Payload {
    let searched: Vec<&str> = results
        .workspaces_searched
        .iter()
        .map(|(ws, _)| ws.as_str())
        .collect();
    let workspaces_meta: Vec<serde_json::Value> = results
        .workspaces_searched
        .iter()
        .map(|(ws, name)| serde_json::json!({"id": ws.as_str(), "name": name}))
        .collect();
    let json_rows: Vec<serde_json::Value> = results.hits.iter().map(unified_hit_to_json).collect();
    let mut json = serde_json::json!({
        "query": query,
        "all_workspaces": all_workspaces,
        "workspaces_searched": searched,
        "workspaces": workspaces_meta,
        "sort": sort_name(sort),
        "count": json_rows.len(),
        "messages": json_rows,
    });
    if let Some((mode, model)) = semantic {
        json["mode"] = serde_json::json!(mode);
        json["model"] = serde_json::json!(model);
    }
    let human: String = results.hits.iter().map(unified_hit_human_line).collect();
    (json, human)
}

/// Renders the search to `--out` (or stdout) when `--format`/`--out` ask for an export:
/// Markdown from `markdown`, otherwise pretty JSON. `false` when it should be emitted instead.
fn export_search_if_asked(
    ctx: &Ctx,
    format: Option<ExportFormat>,
    out: Option<&Path>,
    count: usize,
    json: &serde_json::Value,
    markdown: impl FnOnce() -> String,
) -> Result<bool, CmdError> {
    if format.is_none() && out.is_none() {
        return Ok(false);
    }
    let effective = match format {
        Some(explicit) if out.is_some() => explicit,
        Some(_) if ctx.json => ExportFormat::Json,
        Some(explicit) => explicit,
        None if ctx.json && out.is_none() => ExportFormat::Json,
        None => ExportFormat::Md,
    };
    let rendered = match effective {
        ExportFormat::Json => serde_json::to_string_pretty(json)?,
        ExportFormat::Md => markdown(),
    };
    output::write_or_print_export(ctx, &rendered, out, count, "search matches")?;
    Ok(true)
}

/// Keyword search across every archive in `archives`, merged rank- or recency-ordered.
pub(crate) fn search_all_in_archives(
    archives: &[(TeamId, PathBuf)],
    parsed: &SearchQuery,
    sort: SearchSort,
    limit: usize,
) -> Result<UnifiedSearchResults, CmdError> {
    search_disk_archives(archives, parsed, sort, limit)
        .map_err(|err| CmdError::store(err, "searching across local workspace archives"))
}

/// Semantic or hybrid search across every archive in `archives`, merged the same way.
pub(crate) fn semantic_search_in_archives(
    archives: &[(TeamId, PathBuf)],
    index: &SemanticIndex,
    embedder: &dyn Embedder,
    parsed: &SearchQuery,
    mode: SearchMode,
    sort: SearchSort,
    limit: usize,
) -> Result<UnifiedSearchResults, CmdError> {
    hybrid_search_disk_archives(archives, index, embedder, parsed, mode, sort, limit)
        .map_err(|err| CmdError::new("command_failed", err))
}

pub(crate) fn cmd_search_all_workspaces(
    ctx: &Ctx,
    query: &str,
    opts: SearchAllOpts<'_>,
) -> Result<ExitCode> {
    let archives = all_archives(ctx.sessions());
    if archives.is_empty() {
        return Ok(output::empty_local(
            ctx,
            serde_json::json!({
                "query": query,
                "all_workspaces": true,
                "workspaces_searched": [],
                "count": 0,
                "messages": [],
            }),
            "searching across workspaces",
        ));
    }
    cmd_search_all_in_archives(ctx, &archives, query, opts)
}

pub(crate) fn cmd_search_all_in_archives(
    ctx: &Ctx,
    archives: &[(TeamId, PathBuf)],
    query: &str,
    opts: SearchAllOpts<'_>,
) -> Result<ExitCode> {
    let mut parsed = SearchQuery::parse(query);
    parsed.filters.include_deleted = opts.include_deleted;
    let results = search_all_in_archives(archives, &parsed, opts.sort, opts.limit)?;
    let payload = search_all_document(query, true, None, opts.sort, &results);
    let hits = &results.hits;
    if export_search_if_asked(ctx, opts.format, opts.out, hits.len(), &payload.0, || {
        format_unified_markdown_export(query, true, hits)
    })? {
        return Ok(ExitCode::SUCCESS);
    }
    Ok(emit_payload(ctx, Ok(payload)))
}

pub(crate) struct SearchCmdOpts<'a> {
    pub(crate) limit: usize,
    pub(crate) sort: SearchSort,
    pub(crate) format: Option<ExportFormat>,
    pub(crate) out: Option<&'a Path>,
    pub(crate) include_deleted: bool,
}

/// Searches one workspace's archive (nothing without one): the single-workspace `search` document.
pub(crate) fn search_document(
    workspace: &TeamId,
    archive: Option<&Archive>,
    query: &str,
    parsed: &SearchQuery,
    sort: SearchSort,
    limit: usize,
) -> Result<(Payload, Vec<MessageView>), CmdError> {
    let (messages, names, user_names) = match archive {
        Some(archive) => (
            archive
                .store()
                .search_sorted(workspace, parsed, sort, limit)
                .map_err(|err| {
                    CmdError::store(err, format!("searching the local archive of {workspace}"))
                })?,
            archive.channel_names(workspace).map_err(|err| {
                CmdError::store(err, format!("reading channel names for {workspace}"))
            })?,
            archive.user_display_map(workspace)?,
        ),
        None => (Vec::new(), HashMap::new(), HashMap::new()),
    };
    let rows: Vec<MessageView> = messages
        .iter()
        .map(|message| {
            MessageView::from_stored(
                message,
                &user_names,
                names.get(message.channel.as_str()).map(String::as_str),
            )
        })
        .collect();
    let human: String = rows.iter().map(MessageView::human_line).collect();
    let json = serde_json::json!({"query": query, "count": rows.len(), "messages": rows});
    Ok(((json, human), rows))
}

/// Prints one workspace's search, or renders it to `--out`/stdout in the export format.
pub(crate) fn cmd_search_in_archive(
    ctx: &Ctx,
    workspace: &TeamId,
    archive: Option<&Archive>,
    query: &str,
    opts: SearchCmdOpts<'_>,
) -> Result<ExitCode> {
    let mut parsed = SearchQuery::parse(query);
    parsed.filters.include_deleted = opts.include_deleted;
    let (payload, rows) =
        search_document(workspace, archive, query, &parsed, opts.sort, opts.limit)?;
    if export_search_if_asked(ctx, opts.format, opts.out, rows.len(), &payload.0, || {
        format_markdown_export(&format!("Search: {query}"), &rows)
    })? {
        return Ok(ExitCode::SUCCESS);
    }
    Ok(emit_payload(ctx, Ok(payload)))
}

pub(crate) fn cmd_search(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    query: &str,
    opts: SearchCmdOpts<'_>,
) -> Result<ExitCode> {
    run_local(
        ctx,
        workspace,
        serde_json::json!({"query": query, "count": 0, "messages": []}),
        "searching",
        |workspace, archive| {
            cmd_search_in_archive(ctx, workspace, archive, query, opts).map_err(CmdError::from)
        },
    )
}

pub(crate) struct SemanticSearchCmdOpts<'a> {
    pub(crate) mode: SearchMode,
    pub(crate) model: EmbeddingModel,
    pub(crate) all_workspaces: bool,
    pub(crate) limit: usize,
    pub(crate) sort: SearchSort,
    pub(crate) format: Option<ExportFormat>,
    pub(crate) out: Option<&'a Path>,
    pub(crate) include_deleted: bool,
}

pub(crate) fn cmd_search_semantic(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    query: &str,
    opts: SemanticSearchCmdOpts<'_>,
) -> Result<ExitCode> {
    let model = opts.model;
    let setup = detect_embedding_model_setup(model);
    if !setup.model_ready {
        return Ok(fail(
            ctx,
            "semantic_model_missing",
            &format!(
                "local embedding model {} is not downloaded ({}). Run: slackless archive semantic-model download --model {}",
                model.slug(),
                setup.download_size_hint,
                model.slug()
            ),
        ));
    }
    let Some(index) = open_existing_semantic_index().map_err(|e| anyhow::anyhow!("{e}"))? else {
        return Ok(fail(
            ctx,
            "semantic_index_missing",
            "semantic_index.sqlite has not been built yet. Run: slackless archive index-semantic",
        ));
    };

    let archives: Vec<(TeamId, PathBuf)> = if opts.all_workspaces {
        all_archives(ctx.sessions())
    } else {
        match workspace {
            Some(ws) => archive::store_path(ws)
                .filter(|p| p.is_file())
                .map(|p| vec![(ws.clone(), p)])
                .unwrap_or_default(),
            None => {
                return Ok(output::empty_local(
                    ctx,
                    serde_json::json!({
                        "query": query,
                        "mode": opts.mode.as_str(),
                        "all_workspaces": false,
                        "count": 0,
                        "messages": [],
                    }),
                    "running semantic search",
                ));
            }
        }
    };

    if archives.is_empty() {
        return Ok(output::empty_local(
            ctx,
            serde_json::json!({
                "query": query,
                "mode": opts.mode.as_str(),
                "all_workspaces": opts.all_workspaces,
                "count": 0,
                "messages": [],
            }),
            "running semantic search",
        ));
    }

    let embedder = OnnxEmbedder::load_default(model)
        .map_err(|e| anyhow::anyhow!("loading local ONNX embedding model: {e}"))?;
    cmd_search_semantic_in_archives(ctx, &archives, &index, &embedder, query, opts)
}

/// Prints a semantic or hybrid search across `archives`, or renders it in the export format.
/// Semantic/hybrid ranks by relevance unless the caller explicitly asked for recent.
pub(crate) fn cmd_search_semantic_in_archives(
    ctx: &Ctx,
    archives: &[(TeamId, PathBuf)],
    index: &SemanticIndex,
    embedder: &dyn Embedder,
    query: &str,
    opts: SemanticSearchCmdOpts<'_>,
) -> Result<ExitCode> {
    let mut parsed = SearchQuery::parse(query);
    parsed.filters.include_deleted = opts.include_deleted;
    let results = semantic_search_in_archives(
        archives, index, embedder, &parsed, opts.mode, opts.sort, opts.limit,
    )?;
    let payload = search_all_document(
        query,
        opts.all_workspaces,
        Some((opts.mode.as_str(), embedder.model_id())),
        opts.sort,
        &results,
    );
    let hits = &results.hits;
    if export_search_if_asked(ctx, opts.format, opts.out, hits.len(), &payload.0, || {
        format_unified_markdown_export(query, opts.all_workspaces, hits)
    })? {
        return Ok(ExitCode::SUCCESS);
    }
    Ok(emit_payload(ctx, Ok(payload)))
}

// -----------------------------------------------------------------------------
// Read
// -----------------------------------------------------------------------------

/// One conversation read from the archive: what `read`, MCP `read_channel`, and the MCP
/// prompts render.
pub(crate) struct ChannelRead {
    pub(crate) channel: ChannelId,
    pub(crate) row: Option<ConversationRow>,
    pub(crate) label: Option<String>,
    pub(crate) messages: Vec<StoredMessage>,
    pub(crate) user_names: HashMap<UserId, String>,
}

/// Resolves `channel_arg` against `archive` and reads one window of its history (nothing
/// without an archive).
pub(crate) fn local_channel(
    workspace: &TeamId,
    archive: Option<&Archive>,
    channel_arg: &str,
    window: &ChannelWindow,
) -> Result<ChannelRead, CmdError> {
    let raw = raw_channel_id(channel_arg);
    let Some(archive) = archive else {
        return Ok(ChannelRead {
            channel: raw,
            row: None,
            label: None,
            messages: Vec::new(),
            user_names: HashMap::new(),
        });
    };
    let row = match archive
        .resolve_channel(workspace, channel_arg)
        .map_err(|err| CmdError::store(err, format!("resolving channel {channel_arg}")))?
    {
        Some(row) => Some(row),
        None => archive
            .conversation_by_id(workspace, &raw)
            .map_err(|err| CmdError::store(err, format!("looking up conversation {raw}")))?,
    };
    let channel = row.as_ref().map_or(raw, |row| row.id.clone());
    let messages = read_channel_window(archive.store(), workspace, &channel, window)
        .map_err(|err| CmdError::store(err, format!("reading the history of {channel}")))?;
    let label = row.as_ref().map(|row| row.label());
    let user_names = archive.user_display_map(workspace)?;
    Ok(ChannelRead {
        channel,
        row,
        label,
        messages,
        user_names,
    })
}

/// One thread read: its channel, the root and every reply oldest first, and the user names.
pub(crate) struct ThreadRead {
    pub(crate) channel: ChannelId,
    pub(crate) label: Option<String>,
    pub(crate) messages: Vec<StoredMessage>,
    pub(crate) user_names: HashMap<UserId, String>,
}

/// Reads the thread `thread_ts` of `channel_arg` from `archive` (nothing without one).
pub(crate) fn local_thread(
    workspace: &TeamId,
    archive: Option<&Archive>,
    channel_arg: &str,
    thread_ts: &Ts,
) -> Result<ThreadRead, CmdError> {
    let raw = raw_channel_id(channel_arg);
    let Some(archive) = archive else {
        return Ok(ThreadRead {
            channel: raw,
            label: None,
            messages: Vec::new(),
            user_names: HashMap::new(),
        });
    };
    let row = archive
        .resolve_channel(workspace, channel_arg)
        .map_err(|err| CmdError::store(err, format!("resolving channel {channel_arg}")))?;
    let channel = row.as_ref().map_or(raw, |row| row.id.clone());
    let messages = archive
        .store()
        .thread_replies(workspace, &channel, thread_ts)
        .map_err(|err| CmdError::store(err, format!("reading thread {thread_ts} in {channel}")))?;
    let user_names = archive.user_display_map(workspace)?;
    Ok(ThreadRead {
        channel,
        label: row.map(|row| row.label()),
        messages,
        user_names,
    })
}

/// The messages as rows and as tab-separated lines under `channel_name`.
fn message_lines(
    messages: &[StoredMessage],
    user_names: &HashMap<UserId, String>,
    channel_name: Option<&str>,
) -> (Vec<MessageView>, String) {
    let rows: Vec<MessageView> = messages
        .iter()
        .map(|message| MessageView::from_stored(message, user_names, channel_name))
        .collect();
    let human = rows.iter().map(MessageView::human_line).collect();
    (rows, human)
}

/// The `read` document: the channel as the archive knows it and the window's messages.
pub(crate) fn channel_payload(read: &ChannelRead) -> Payload {
    let channel = match (&read.row, &read.label) {
        (Some(row), _) => serde_json::json!({
            "id": read.channel.as_str(),
            "name": row.name,
            "label": row.label(),
            "kind": row.kind,
            "user": row.user.as_ref().map(|user| user.as_str()),
        }),
        (None, Some(label)) => serde_json::json!({"id": read.channel.as_str(), "label": label}),
        (None, None) => serde_json::json!({"id": read.channel.as_str()}),
    };
    let (rows, human) = message_lines(&read.messages, &read.user_names, read.label.as_deref());
    (
        serde_json::json!({"channel": channel, "count": rows.len(), "messages": rows}),
        human,
    )
}

/// The `thread` document for `read`, from the archive or live.
pub(crate) fn thread_payload(read: &ThreadRead, thread_ts: &Ts, live: bool) -> Payload {
    let (rows, human) = message_lines(&read.messages, &read.user_names, read.label.as_deref());
    (
        serde_json::json!({
            "channel": read.channel.as_str(),
            "thread_ts": thread_ts.as_str(),
            "live": live,
            "count": rows.len(),
            "messages": rows,
        }),
        human,
    )
}

/// Mirrors a live page into the archive. A failed mirror, including an archive that would not
/// open, is reported on stderr: stdout carries the `--json` output or the MCP protocol.
fn mirror_live(
    archive: &mut Result<Archive, String>,
    write: impl FnOnce(&mut Archive) -> slackless_core::store::Result<()>,
    what: &str,
) {
    let mirrored = archive
        .as_mut()
        .map_err(|err| err.clone())
        .and_then(|archive| write(archive).map_err(|err| err.to_string()));
    if let Err(err) = mirrored {
        eprintln!("slackless: could not mirror the live {what} into the local archive ({err})");
    }
}

/// Fetches a live thread from Slack (following `next_cursor` up to `limit` messages), mirrors
/// every fetched page into the local archive, and returns it like an archive read (to render
/// with `live: true`). `archive` may have failed to open.
pub(crate) async fn live_thread_read(
    api: &SlackApi,
    workspace: &TeamId,
    archive: &mut Result<Archive, String>,
    channel_arg: &str,
    thread_ts: &Ts,
    limit: u32,
) -> Result<ThreadRead, slackless_core::api::ApiError> {
    let (channel, label) = resolve_channel_with(archive.as_ref().ok(), workspace, channel_arg);
    let target = (limit.max(1)) as usize;
    let fetched_at = now_epoch_secs();
    let mut collected = Vec::new();
    let mut seen_ts = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
    for _ in 0..100 {
        let remaining = target.saturating_sub(collected.len());
        if remaining == 0 {
            break;
        }
        let page_limit = u32::try_from(remaining).unwrap_or(200).clamp(1, 200);
        let opts = HistoryOpts {
            limit: Some(page_limit),
            ..HistoryOpts::default()
        };
        let page = api
            .conversations_replies(&channel, thread_ts, &opts, cursor.clone())
            .await?;
        let items = &page.items;
        mirror_live(
            archive,
            |archive| {
                archive
                    .store_mut()
                    .upsert_replies_page(workspace, &channel, items, fetched_at)
            },
            "replies",
        );
        // Slack includes the thread root message on every paginated `conversations.replies` page;
        // deduplicate by `ts` so page 2+ neither inserts duplicate roots nor drops trailing replies.
        for msg in page.items {
            if seen_ts.insert(msg.ts.clone()) {
                collected.push(msg);
            }
        }
        if collected.len() >= target {
            collected.truncate(target);
            break;
        }
        match page.next_cursor {
            Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
                cursor = Some(next);
            }
            _ => break,
        }
    }
    let user_names = archive
        .as_ref()
        .ok()
        .and_then(|archive| archive.user_display_map(workspace).ok())
        .unwrap_or_default();
    Ok(ThreadRead {
        channel: channel.clone(),
        label,
        messages: collected
            .into_iter()
            .map(|message| StoredMessage {
                channel: channel.clone(),
                message,
                deleted: false,
            })
            .collect(),
        user_names,
    })
}

/// Fetches live conversation history (bounded by `window`, following `next_cursor` until
/// `window.limit` messages are collected or exhausted) from Slack, mirrors every page into the
/// local archive, and returns it oldest first like an archive read.
pub(crate) async fn live_channel_read(
    api: &SlackApi,
    workspace: &TeamId,
    archive: &mut Result<Archive, String>,
    channel_arg: &str,
    window: &ChannelWindow,
) -> Result<ChannelRead, slackless_core::api::ApiError> {
    let (channel, label) = resolve_channel_with(archive.as_ref().ok(), workspace, channel_arg);
    let target = window.limit.max(1);
    let fetched_at = now_epoch_secs();
    let mut collected = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::HashSet::new();
    let mut prev_oldest: Option<Ts> = window.before.clone();
    for page_idx in 0..100 {
        let remaining = target.saturating_sub(collected.len());
        if remaining == 0 {
            break;
        }
        let page_limit = if page_idx == 0 && window.since_secs.is_some() && window.before.is_some()
        {
            u32::try_from(remaining.saturating_add(1))
                .unwrap_or(200)
                .clamp(1, 200)
        } else {
            u32::try_from(remaining).unwrap_or(200).clamp(1, 200)
        };
        let opts = HistoryOpts {
            oldest: window.since_secs.map(|s| Ts::from(format!("{s}.000000"))),
            latest: window.before.clone(),
            inclusive: window.since_secs.is_some(),
            limit: Some(page_limit),
        };
        let page = api
            .conversations_history(&channel, &opts, cursor.clone())
            .await?;
        let items = &page.items;
        let may_verify_tail = page_idx == 0 && window.before.is_none();
        mirror_live(
            archive,
            |archive| {
                archive
                    .store_mut()
                    .upsert_contiguous_history_page_with_verification(
                        workspace,
                        &channel,
                        items,
                        fetched_at,
                        prev_oldest.as_ref(),
                        may_verify_tail,
                    )
                    .map(|_| ())
            },
            "messages",
        );
        if let Some(page_oldest) = items
            .iter()
            .filter(|m| {
                !m.is_ephemeral
                    && m.ts.secs().is_some_and(|s| s >= 0)
                    && (m.thread_ts.as_ref().is_none_or(|t| t == &m.ts)
                        || matches!(
                            m.subtype,
                            Some(
                                slackless_core::types::MessageSubtype::ThreadBroadcast
                                    | slackless_core::types::MessageSubtype::ReplyBroadcast
                            )
                        ))
            })
            .map(|m| &m.ts)
            .min()
        {
            prev_oldest = Some(page_oldest.clone());
        }
        collected.extend(
            page.items
                .into_iter()
                .filter(|m| window.before.as_ref().is_none_or(|b| m.ts < *b)),
        );
        if collected.len() >= target {
            collected.truncate(target);
            break;
        }
        match page.next_cursor {
            Some(next) if !next.is_empty() && seen_cursors.insert(next.clone()) => {
                cursor = Some(next);
            }
            _ => break,
        }
    }
    let user_names = archive
        .as_ref()
        .ok()
        .and_then(|archive| archive.user_display_map(workspace).ok())
        .unwrap_or_default();
    Ok(ChannelRead {
        channel: channel.clone(),
        row: None,
        label,
        // Slack returns newest first; reverse so output is oldest-first like local read.
        messages: collected
            .into_iter()
            .rev()
            .map(|message| StoredMessage {
                channel: channel.clone(),
                message,
                deleted: false,
            })
            .collect(),
        user_names,
    })
}

pub(crate) fn cmd_read(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    channel_arg: &str,
    limit: usize,
    since: Option<&str>,
    include_deleted: bool,
) -> Result<ExitCode> {
    let cutoff_secs = match since {
        Some(spec) => match parse_since_cutoff(spec, now_epoch_secs()) {
            Ok(secs) => Some(secs),
            Err(msg) => return Ok(fail(ctx, "invalid_args", &msg)),
        },
        None => None,
    };
    run_local(
        ctx,
        workspace,
        serde_json::json!({"channel": {"id": raw_channel_id(channel_arg).as_str()}, "count": 0, "messages": []}),
        "reading",
        |workspace, archive| {
            let read = local_channel(
                workspace,
                archive,
                channel_arg,
                &ChannelWindow {
                    since_secs: cutoff_secs,
                    limit,
                    include_deleted,
                    ..ChannelWindow::default()
                },
            )?;
            Ok(emit_payload(ctx, Ok(channel_payload(&read))))
        },
    )
}

pub(crate) fn cmd_thread(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    channel_arg: &str,
    thread_ts_arg: &str,
) -> Result<ExitCode> {
    let thread_ts = Ts::from(thread_ts_arg.to_owned());
    run_local(
        ctx,
        workspace,
        serde_json::json!({
            "channel": raw_channel_id(channel_arg).as_str(),
            "thread_ts": thread_ts.as_str(),
            "live": false,
            "count": 0,
            "messages": [],
        }),
        "reading thread",
        |workspace, archive| {
            let read = local_thread(workspace, archive, channel_arg, &thread_ts)?;
            Ok(emit_payload(
                ctx,
                Ok(thread_payload(&read, &thread_ts, false)),
            ))
        },
    )
}

// -----------------------------------------------------------------------------
// Export
// -----------------------------------------------------------------------------

pub(crate) struct ExportCmdOpts<'a> {
    pub(crate) channel: Option<&'a str>,
    pub(crate) thread_ts: Option<&'a str>,
    pub(crate) transcript_file_id: Option<&'a str>,
    pub(crate) huddle_call_id: Option<&'a str>,
    pub(crate) include_threads: bool,
    pub(crate) include_deleted: bool,
    pub(crate) format: ExportFormat,
    pub(crate) limit: usize,
    pub(crate) out: Option<&'a Path>,
}

/// Exports `req` from `archive`. Without an archive a channel or thread still exports (from an
/// empty archive, so the headers render); a transcript or huddle that is not stored is `Ok(None)`.
pub(crate) fn export_archive(
    workspace: &TeamId,
    archive: Option<&Archive>,
    req: &ExportRequest<'_>,
    opts: &ExportOptions,
) -> Result<Option<(ExportArtifact, Option<ChannelId>)>, CmdError> {
    let fallback;
    let store = match archive {
        Some(archive) => archive.store(),
        None => {
            fallback = Store::open_in_memory()?;
            &fallback
        }
    };
    Ok(export_request(store, workspace, req, opts)?)
}

pub(crate) fn export_not_found(req: &ExportRequest<'_>) -> String {
    match req {
        ExportRequest::FileTranscript { file_id } => {
            format!("no local transcript stored for file {file_id}")
        }
        ExportRequest::HuddleTranscript { call_id } => {
            format!("no local huddle transcript stored for call {call_id}")
        }
        ExportRequest::Channel { .. } => "nothing to export".to_owned(),
    }
}

fn export_item_noun(req: &ExportRequest<'_>) -> &'static str {
    match req {
        ExportRequest::FileTranscript { .. } => "transcript",
        ExportRequest::HuddleTranscript { .. } => "huddle transcript lines",
        ExportRequest::Channel { .. } => "messages",
    }
}

pub(crate) fn cmd_export(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    opts: ExportCmdOpts<'_>,
) -> Result<ExitCode> {
    if opts.channel.is_none() && opts.transcript_file_id.is_none() && opts.huddle_call_id.is_none()
    {
        return Ok(fail(
            ctx,
            "invalid_args",
            "provide a <CHANNEL> (optionally with --thread <TS>), or pass --transcript <FILE_ID> or --huddle <CALL_ID>",
        ));
    }
    run_local(
        ctx,
        workspace,
        serde_json::json!({
            "channel": opts.channel,
            "thread_ts": opts.thread_ts,
            "transcript": opts.transcript_file_id,
            "huddle": opts.huddle_call_id,
            "count": 0,
            "messages": [],
        }),
        "exporting",
        |workspace, archive| {
            cmd_export_in_archive(ctx, workspace, archive, opts).map_err(CmdError::from)
        },
    )
}

pub(crate) fn cmd_export_in_archive(
    ctx: &Ctx,
    workspace: &TeamId,
    archive: Option<&Archive>,
    opts: ExportCmdOpts<'_>,
) -> Result<ExitCode> {
    let effective = if ctx.json && opts.out.is_none() {
        CoreExportFormat::Json
    } else {
        match opts.format {
            ExportFormat::Md => CoreExportFormat::Markdown,
            ExportFormat::Json => CoreExportFormat::Json,
        }
    };
    let thread_ts = opts.thread_ts.map(Ts::from);
    let file_id = opts.transcript_file_id.map(FileId::from);
    let req = if let Some(file_id) = file_id.as_ref() {
        ExportRequest::FileTranscript { file_id }
    } else if let Some(call_id) = opts.huddle_call_id {
        ExportRequest::HuddleTranscript { call_id }
    } else if let Some(channel) = opts.channel {
        ExportRequest::Channel {
            channel,
            thread_ts: thread_ts.as_ref(),
        }
    } else {
        return Ok(fail(
            ctx,
            "invalid_args",
            "provide a <CHANNEL> (optionally with --thread <TS>), or pass --transcript <FILE_ID> or --huddle <CALL_ID>",
        ));
    };
    let export_opts = ExportOptions {
        format: effective,
        limit: opts.limit,
        include_deleted: opts.include_deleted,
        include_threads: opts.include_threads,
        include_transcripts: true,
    };
    let Some((artifact, _)) = export_archive(workspace, archive, &req, &export_opts)? else {
        return Ok(fail(ctx, "not_found", &export_not_found(&req)));
    };
    output::write_or_print_export(
        ctx,
        &artifact.content,
        opts.out,
        artifact.item_count,
        export_item_noun(&req),
    )?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn format_markdown_export(label: &str, rows: &[MessageView]) -> String {
    let mut out = format!("# {label}\n\n");
    for row in rows {
        let author = row
            .row
            .user_name
            .as_deref()
            .or(row.row.user.as_deref())
            .or(row.row.bot_id.as_deref())
            .unwrap_or("unknown");
        let deleted = if row.row.deleted { " _(deleted)_" } else { "" };
        out.push_str(&format!("**{author}** (`{}`){deleted}\n\n", row.row.ts));
        if !row.row.text.is_empty() {
            out.push_str(&row.row.text);
            out.push_str("\n\n");
        }
        if !row.row.files.is_empty() {
            out.push_str(&format!("_Files:_ {}\n\n", row.row.files.join(", ")));
        }
        if !row.row.reactions.is_empty() {
            let rx: Vec<String> = row
                .row
                .reactions
                .iter()
                .map(|r| format!(":{}: {}", r.name, r.count))
                .collect();
            out.push_str(&format!("_Reactions:_ {}\n\n", rx.join(" · ")));
        }
        out.push_str("---\n\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use slackless_core::types::Message;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_hit(
        kind: SearchHitKind,
        text: &str,
        transcript_excerpt: Option<&str>,
    ) -> UnifiedSearchHit {
        UnifiedSearchHit {
            workspace: TeamId::from("T1"),
            workspace_name: Some("Acme".into()),
            channel: ChannelId::from("C1"),
            channel_name: Some("#eng".into()),
            user_name: Some("Ana".into()),
            message: Message {
                ts: Ts::from("1700000100.000100"),
                user: Some(UserId::from("U1")),
                text: text.to_owned(),
                ..Message::default()
            },
            deleted: false,
            kind,
            transcript_file_id: None,
            transcript_excerpt: transcript_excerpt.map(ToOwned::to_owned),
            rank: None,
            semantic_score: None,
        }
    }

    #[test]
    fn unified_search_formatting_and_export_helpers() {
        // 1. Table-driven `unified_hit_human_line` across message, transcript, and excerpt cases.
        let cases = [
            (
                make_hit(SearchHitKind::Message, "hello *world*", None),
                "T1\t#eng\t1700000100.000100\tAna: hello world\n",
            ),
            (
                make_hit(SearchHitKind::FileTranscript, "  ", Some("spoken words")),
                "T1\t#eng\t1700000100.000100\tAna: [transcript] spoken words\n",
            ),
            (
                make_hit(
                    SearchHitKind::FileTranscript,
                    "clip title",
                    Some("spoken words"),
                ),
                "T1\t#eng\t1700000100.000100\tAna: [transcript] clip title — spoken words\n",
            ),
            (
                make_hit(
                    SearchHitKind::Message,
                    "plain body",
                    Some("ignored excerpt"),
                ),
                "T1\t#eng\t1700000100.000100\tAna: plain body\n",
            ),
        ];
        for (hit, expected) in cases {
            assert_eq!(unified_hit_human_line(&hit), expected);
        }

        // 2. `format_unified_markdown_export` writes non-empty body and omits empty body block.
        let md = format_unified_markdown_export(
            "deploy",
            false,
            &[
                make_hit(SearchHitKind::Message, "Shipped v2", None),
                make_hit(SearchHitKind::FileTranscript, "", Some("audio note")),
            ],
        );
        assert!(md.contains("Shipped v2\n\n---"), "{md}");
        assert!(
            md.contains(
                "`1700000100.000100`) _[Transcript]_ \n\n> _Transcript:_ audio note\n\n---"
            ),
            "empty text must not emit an extra blank paragraph: {md}"
        );

        // 3. `export_not_found` and `export_item_noun` cover every ExportRequest variant.
        let fid = FileId::from("F9");
        let file_req = ExportRequest::FileTranscript { file_id: &fid };
        let huddle_req = ExportRequest::HuddleTranscript { call_id: "R9" };
        let ch_req = ExportRequest::Channel {
            channel: "#eng",
            thread_ts: None,
        };
        assert_eq!(
            export_not_found(&file_req),
            "no local transcript stored for file F9"
        );
        assert_eq!(
            export_not_found(&huddle_req),
            "no local huddle transcript stored for call R9"
        );
        assert_eq!(export_not_found(&ch_req), "nothing to export");
        assert_eq!(export_item_noun(&file_req), "transcript");
        assert_eq!(export_item_noun(&huddle_req), "huddle transcript lines");
        assert_eq!(export_item_noun(&ch_req), "messages");

        // 4. `all_archives` with no sessions in the isolated empty data dir returns empty.
        let ctx_human = Ctx::new(false, None);
        let ctx_json = Ctx::new(true, None);
        assert!(all_archives(&[]).is_empty());

        // 5. `export_search_if_asked` file-output routing table.
        let dir = std::env::temp_dir().join(format!(
            "slackless-cli-msg-export-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let json_doc = serde_json::json!({"count": 1, "messages": []});

        assert!(
            !export_search_if_asked(&ctx_human, None, None, 0, &json_doc, || "# md\n".into())
                .expect("none/none")
        );
        assert!(
            export_search_if_asked(
                &ctx_human,
                Some(ExportFormat::Md),
                None,
                0,
                &json_doc,
                || "# md\n".into(),
            )
            .expect("format only")
        );

        let f_explicit = dir.join("explicit.md");
        assert!(
            export_search_if_asked(
                &ctx_json,
                Some(ExportFormat::Md),
                Some(&f_explicit),
                1,
                &json_doc,
                || "# explicit md\n".into(),
            )
            .expect("explicit md to file under --json")
        );
        assert_eq!(
            std::fs::read_to_string(&f_explicit).expect("read explicit.md"),
            "# explicit md\n"
        );

        let f_default = dir.join("default.md");
        assert!(
            export_search_if_asked(&ctx_json, None, Some(&f_default), 1, &json_doc, || {
                "# default md\n".into()
            },)
            .expect("default md to file under --json")
        );
        assert_eq!(
            std::fs::read_to_string(&f_default).expect("read default.md"),
            "# default md\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_channel_and_thread_reads_paginate_truncate_and_stop_on_empty_or_repeat_cursor() {
        let server = MockServer::start().await;

        // 1. `live_thread_read`: passes `limit=5` and stops on empty `next_cursor` (expect 1 call).
        Mock::given(method("POST"))
            .and(path("/api/conversations.replies"))
            .and(body_string_contains("channel=C_TH1"))
            .and(body_string_contains("limit=5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000100.000100", "text": "root"},
                    {"type": "message", "ts": "1700000101.000100", "thread_ts": "1700000100.000100", "text": "reply"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // 2. `live_thread_read`: stops on repeated cursor `"stuck"` (expect 2 calls).
        Mock::given(method("POST"))
            .and(path("/api/conversations.replies"))
            .and(body_string_contains("channel=C_TH2"))
            .and(body_string_contains("cursor=stuck"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000102.000100", "text": "page2"}
                ],
                "response_metadata": {"next_cursor": "stuck"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/conversations.replies"))
            .and(body_string_contains("channel=C_TH2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000100.000100", "text": "page1"}
                ],
                "response_metadata": {"next_cursor": "stuck"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // 3. `live_channel_read`: follows `next_cursor: "p2"`, truncates at `target = 3`, reverses oldest-first.
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_HIST1"))
            .and(body_string_contains("cursor=p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000200.000100", "text": "m2"},
                    {"type": "message", "ts": "1700000100.000100", "text": "m1"}
                ],
                "response_metadata": {"next_cursor": "p3"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_HIST1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000400.000100", "text": "m4"},
                    {"type": "message", "ts": "1700000300.000100", "text": "m3"}
                ],
                "response_metadata": {"next_cursor": "p2"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // 4. `live_channel_read`: stops immediately on empty `next_cursor: ""` (expect 1 call).
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_HIST2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000500.000100", "text": "solo"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // 5. `live_channel_read`: stops on a repeated cursor `"stuck"` (expect 2 calls).
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_HIST3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000600.000100", "text": "looped"}
                ],
                "response_metadata": {"next_cursor": "stuck"}
            })))
            .expect(2)
            .mount(&server)
            .await;

        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let ws = TeamId::from("T1");
        let mut archive = Ok(Archive::from_store(
            Store::open_in_memory().expect("in-memory store"),
        ));

        let th1 = live_thread_read(
            &api,
            &ws,
            &mut archive,
            "C_TH1",
            &Ts::from("1700000100.000100"),
            5,
        )
        .await
        .expect("live_thread_read empty cursor");
        assert_eq!(th1.messages.len(), 2);

        let th2 = live_thread_read(
            &api,
            &ws,
            &mut archive,
            "C_TH2",
            &Ts::from("1700000100.000100"),
            10,
        )
        .await
        .expect("live_thread_read repeat cursor");
        assert_eq!(th2.messages.len(), 2);

        let ch1 = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_HIST1",
            &ChannelWindow {
                limit: 3,
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("live_channel_read paginate");
        let texts: Vec<&str> = ch1
            .messages
            .iter()
            .map(|m| m.message.text.as_str())
            .collect();
        assert_eq!(texts, vec!["m2", "m3", "m4"]);

        let ch2 = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_HIST2",
            &ChannelWindow {
                limit: 5,
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("live_channel_read empty cursor");
        assert_eq!(ch2.messages.len(), 1);

        let ch3 = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_HIST3",
            &ChannelWindow {
                limit: 10,
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("live_channel_read repeat cursor");
        assert!(!ch3.messages.is_empty());
    }

    #[tokio::test]
    async fn live_channel_read_maintains_history_floor_across_pages_and_respects_before() {
        let server = MockServer::start().await;

        // 1. Unanchored 2-page read: floor lowers to page 2's oldest with tail_verified == true.
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_TOP"))
            .and(body_string_contains("cursor=p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000200.000100", "text": "m2"},
                    {"type": "message", "ts": "1700000100.000100", "text": "m1"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_TOP"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000400.000100", "text": "m4"},
                    {"type": "message", "ts": "1700000300.000100", "text": "m3"}
                ],
                "response_metadata": {"next_cursor": "p2"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // 2. Anchored `--before` 2-page read: extends floor across both pages with tail_verified == false.
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_BEFORE"))
            .and(body_string_contains("cursor=b2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000200.000100", "text": "b2"},
                    {"type": "message", "ts": "1700000100.000100", "text": "b1"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_BEFORE"))
            .and(body_string_contains("latest=1700000500.000100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000400.000100", "text": "b4"},
                    {"type": "message", "ts": "1700000300.000100", "text": "b3"}
                ],
                "response_metadata": {"next_cursor": "b2"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let ws = TeamId::from("T1");
        let mut archive = Ok(Archive::from_store(
            Store::open_in_memory().expect("in-memory store"),
        ));

        let top = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_TOP",
            &ChannelWindow {
                limit: 10,
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("top 2-page read");
        assert_eq!(top.messages.len(), 4);
        let top_floor = archive
            .as_ref()
            .expect("archive")
            .store()
            .history_floor_state(&ws, &ChannelId::from("C_TOP"))
            .expect("read top floor")
            .expect("top floor present");
        assert_eq!(top_floor.floor, Ts::from("1700000100.000100"));
        assert_eq!(top_floor.tail, Ts::from("1700000400.000100"));
        assert!(top_floor.tail_verified);

        let before = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_BEFORE",
            &ChannelWindow {
                limit: 10,
                before: Some(Ts::from("1700000500.000100")),
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("before 2-page read");
        assert_eq!(before.messages.len(), 4);
        let before_floor = archive
            .as_ref()
            .expect("archive")
            .store()
            .history_floor_state(&ws, &ChannelId::from("C_BEFORE"))
            .expect("read before floor")
            .expect("before floor present");
        assert_eq!(before_floor.floor, Ts::from("1700000100.000100"));
        assert_eq!(before_floor.tail, Ts::from("1700000400.000100"));
        assert!(
            !before_floor.tail_verified,
            "--before read must never mark tail_verified = true"
        );
    }

    #[tokio::test]
    async fn live_channel_read_anchors_reply_broadcast_and_applies_inclusive_since_exclusive_before()
     {
        let server = MockServer::start().await;

        // 1. Page 1 contains ONLY a `reply_broadcast` (thread_ts != ts); page 2 must anchor on it
        //    so `prev_oldest` is populated (rather than staying `None`) and extends the floor down.
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_RB"))
            .and(body_string_contains("cursor=rb2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000200.000100", "text": "older"},
                    {"type": "message", "ts": "1700000100.000100", "text": "oldest"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_RB"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {
                        "type": "message",
                        "subtype": "reply_broadcast",
                        "ts": "1700000300.000100",
                        "thread_ts": "1700000050.000100",
                        "text": "broadcast reply"
                    }
                ],
                "response_metadata": {"next_cursor": "rb2"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        // 2. Half-open `[since_secs, before)` window sends `inclusive=true` and `limit=3`
        //    (target 2 + 1 headroom for the excluded `before` boundary), keeps the exact
        //    `since_secs` boundary message, and excludes any `ts >= before` message Slack returns.
        Mock::given(method("POST"))
            .and(path("/api/conversations.history"))
            .and(body_string_contains("channel=C_WIN"))
            .and(body_string_contains("oldest=1700000100.000000"))
            .and(body_string_contains("latest=1700000300.000100"))
            .and(body_string_contains("inclusive=true"))
            .and(body_string_contains("limit=3"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "messages": [
                    {"type": "message", "ts": "1700000300.000100", "text": "at-before"},
                    {"type": "message", "ts": "1700000200.000100", "text": "inside"},
                    {"type": "message", "ts": "1700000100.000000", "text": "at-since"}
                ],
                "response_metadata": {"next_cursor": ""}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test")
            .expect("api");
        let ws = TeamId::from("T1");
        let mut archive = Ok(Archive::from_store(
            Store::open_in_memory().expect("in-memory store"),
        ));

        let rb_read = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_RB",
            &ChannelWindow {
                limit: 10,
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("reply_broadcast 2-page read");
        assert_eq!(rb_read.messages.len(), 3);

        let store = archive.as_ref().expect("archive").store();
        let rb_msg = store
            .message(
                &ws,
                &ChannelId::from("C_RB"),
                &Ts::from("1700000300.000100"),
            )
            .expect("read broadcast")
            .expect("broadcast stored");
        assert!(
            !rb_msg.deleted,
            "page 2 must anchor on ReplyBroadcast rather than tombstoning it"
        );
        let rb_floor = store
            .history_floor_state(&ws, &ChannelId::from("C_RB"))
            .expect("read rb floor")
            .expect("rb floor present");
        assert_eq!(rb_floor.floor, Ts::from("1700000100.000100"));
        assert_eq!(rb_floor.tail, Ts::from("1700000300.000100"));
        assert!(rb_floor.tail_verified);

        let win_read = live_channel_read(
            &api,
            &ws,
            &mut archive,
            "C_WIN",
            &ChannelWindow {
                since_secs: Some(1_700_000_100),
                before: Some(Ts::from("1700000300.000100")),
                limit: 2,
                ..ChannelWindow::default()
            },
        )
        .await
        .expect("half-open window read");
        let win_ts: Vec<&str> = win_read
            .messages
            .iter()
            .map(|m| m.message.ts.as_str())
            .collect();
        assert_eq!(
            win_ts,
            vec!["1700000100.000000", "1700000200.000100"],
            "window must include exact since_secs boundary and exclude exact before boundary"
        );
    }
}
