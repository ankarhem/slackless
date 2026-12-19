//! Incremental sidecar vector indexing and Reciprocal Rank Fusion (RRF) hybrid search across
//! messages, snippets, canvases, file transcripts, and huddle transcripts across ALL workspaces.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use slackless_store::semantic::SemanticSearchFilter;
use slackless_store::{
    DEFAULT_RRF_K, Has, SearchFilters, SearchMode, SearchQuery, SearchSort, SemanticDocInput,
    SemanticDocKind, SemanticHit, SemanticIndex, SemanticIndexStats, Store, UserSummary,
    extract_inline_file_body, extract_inline_file_transcript, fuse_rrf,
};
use slackless_types::{ChannelId, File, FileId, Message, TeamId, Ts, UserId};

use crate::client::read_store;
use crate::domain::mrkdwn::mrkdwn_to_plain;
use crate::embeddings::{Embedder, content_hash};
use crate::paths;
use crate::search::{
    SearchHitKind, UnifiedSearchHit, UnifiedSearchResults, UnifiedTranscriptHit,
    WorkspaceSearchTarget, is_canvas_file, is_snippet_file, match_excerpt, search_across_stores,
    search_disk_archives, search_huddle_transcripts_across_stores,
    search_huddle_transcripts_in_disk_archives, truncate_chars,
};

const EMBED_BATCH_SIZE: usize = 32;
/// Minimum cosine similarity for semantic candidates (filters orthogonal noise).
const DEFAULT_MIN_SIMILARITY: f32 = 0.08;
/// Factor by which `candidate_limit` widens on each pass when post-filters starve the initial
/// top-K pre-fetch (`40 -> 160 -> 640 -> 2560`), matching `search.rs`.
const SEMANTIC_WIDEN_FACTOR: usize = 4;
const MIN_MAX_SEMANTIC_CANDIDATES: usize = 2_560;
const MESSAGE_SEARCH_KINDS: &[SemanticDocKind] = &[
    SemanticDocKind::Message,
    SemanticDocKind::Snippet,
    SemanticDocKind::Canvas,
    SemanticDocKind::FileTranscript,
];

fn initial_candidate_limit(limit: usize) -> usize {
    limit.saturating_mul(3).max(40)
}

fn max_candidate_limit(initial_limit: usize) -> usize {
    initial_limit
        .saturating_mul(64)
        .max(MIN_MAX_SEMANTIC_CANDIDATES)
}

struct ResolvedSqlFilter {
    in_channels: Vec<String>,
    exclude_channels: Vec<String>,
    after_ts: Option<String>,
    before_ts: Option<String>,
}

impl ResolvedSqlFilter {
    fn as_filter(&self) -> SemanticSearchFilter<'_> {
        SemanticSearchFilter {
            in_channels: &self.in_channels,
            exclude_channels: &self.exclude_channels,
            after_ts: self.after_ts.as_deref(),
            before_ts: self.before_ts.as_deref(),
        }
    }
}

fn push_unique_ci(out: &mut Vec<String>, seen_lower: &mut HashSet<String>, value: &str) {
    if value.is_empty() {
        return;
    }
    if seen_lower.insert(value.to_ascii_lowercase()) {
        out.push(value.to_owned());
    }
}

/// Resolve `SearchQuery` channel names and date bounds into SQL-pushable [`SemanticSearchFilter`]
/// parameters across `ws_channels` (one `channel_id -> channel_name` map per searched workspace).
fn resolve_sql_filter(
    query: &SearchQuery,
    ws_channels: &[HashMap<String, String>],
) -> ResolvedSqlFilter {
    let f = &query.filters;

    let mut in_channels = Vec::new();
    if !f.in_channels.is_empty() {
        let mut seen = HashSet::new();
        for cand in &f.in_channels {
            let norm = cand.trim_start_matches('#');
            if norm.is_empty() {
                continue;
            }
            push_unique_ci(&mut in_channels, &mut seen, norm);
            for channels in ws_channels {
                for (ch_id, ch_name) in channels {
                    if ch_id.eq_ignore_ascii_case(norm)
                        || ch_name.trim_start_matches('#').eq_ignore_ascii_case(norm)
                    {
                        push_unique_ci(&mut in_channels, &mut seen, ch_id);
                    }
                }
            }
        }
    }

    let mut exclude_channels = Vec::new();
    if !f.exclude_channels.is_empty() {
        let norms: Vec<&str> = f
            .exclude_channels
            .iter()
            .map(|c| c.trim_start_matches('#'))
            .filter(|s| !s.is_empty())
            .collect();
        let mut seen = HashSet::new();
        for &norm in &norms {
            push_unique_ci(&mut exclude_channels, &mut seen, norm);
        }
        // Only push a name-resolved channel ID into the workspace-agnostic SQL NOT IN clause if
        // no other searched workspace uses that same ID for a non-excluded channel.
        let mut non_excluded_ids_lower: HashSet<String> = HashSet::new();
        for channels in ws_channels {
            for (ch_id, ch_name) in channels {
                let excluded_here = norms.iter().any(|norm| {
                    ch_id.eq_ignore_ascii_case(norm)
                        || ch_name.trim_start_matches('#').eq_ignore_ascii_case(norm)
                });
                if !excluded_here {
                    non_excluded_ids_lower.insert(ch_id.to_ascii_lowercase());
                }
            }
        }
        for channels in ws_channels {
            for (ch_id, ch_name) in channels {
                let excluded_here = norms.iter().any(|norm| {
                    ch_id.eq_ignore_ascii_case(norm)
                        || ch_name.trim_start_matches('#').eq_ignore_ascii_case(norm)
                });
                if excluded_here && !non_excluded_ids_lower.contains(&ch_id.to_ascii_lowercase()) {
                    push_unique_ci(&mut exclude_channels, &mut seen, ch_id);
                }
            }
        }
    }

    let after_ts = f.after.map(|d| (d.unix_start() + 86_400).to_string());
    let before_ts = f.before.map(|d| d.unix_start().to_string());

    ResolvedSqlFilter {
        in_channels,
        exclude_channels,
        after_ts,
        before_ts,
    }
}

/// Cooperative CPU pacing between embedding batches so long background indexing runs never
/// starve the UI thread, huddle audio, or other background work of CPU time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexPacing {
    /// Pause after every `yield_every` embedded batches (`0` disables pacing entirely).
    pub yield_every: usize,
    /// How long to sleep at each pause point (`Duration::ZERO` only yields the time slice).
    pub pause: Duration,
}

impl IndexPacing {
    /// No pacing: embed as fast as possible (CLI / tests).
    pub const NONE: Self = Self {
        yield_every: 0,
        pause: Duration::ZERO,
    };
    /// Background GUI indexing: a short breather after every batch of 32 documents.
    pub const BACKGROUND: Self = Self {
        yield_every: 1,
        pause: Duration::from_millis(8),
    };

    /// Apply the pause owed after `batches_done` batches (no-op when pacing is disabled).
    fn after_batch(self, batches_done: usize, more_remaining: bool) {
        if self.yield_every == 0
            || !more_remaining
            || !batches_done.is_multiple_of(self.yield_every)
        {
            return;
        }
        if self.pause.is_zero() {
            std::thread::yield_now();
        } else {
            std::thread::sleep(self.pause);
        }
    }
}

/// Incremental progress update emitted during [`index_store_documents_paced`] /
/// [`index_disk_archives`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticIndexProgress {
    pub workspace: TeamId,
    pub processed: usize,
    pub total: usize,
    pub embedded: usize,
    pub skipped: usize,
}

/// Summary report returned after indexing one or more workspace archives.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticIndexReport {
    pub workspaces_indexed: Vec<String>,
    pub total_seen: usize,
    pub embedded: usize,
    pub skipped_unchanged: usize,
    pub pruned: usize,
    pub model_changed: bool,
    pub model_id: String,
    pub dims: usize,
}

/// Open the default sidecar `semantic_index.sqlite` read-write (creating it if missing).
pub fn open_default_semantic_index() -> std::result::Result<SemanticIndex, String> {
    let path = paths::semantic_index_path().ok_or_else(|| {
        "could not resolve app data directory for semantic_index.sqlite".to_owned()
    })?;
    SemanticIndex::open(&path).map_err(|e| format!("failed to open {}: {e}", path.display()))
}

/// Open the default sidecar `semantic_index.sqlite` if it exists on disk (read-only preferred).
pub fn open_existing_semantic_index() -> std::result::Result<Option<SemanticIndex>, String> {
    let Some(path) = paths::semantic_index_path() else {
        return Ok(None);
    };
    if !path.is_file() {
        return Ok(None);
    }
    match SemanticIndex::open_read_only(&path) {
        Ok(idx) => Ok(Some(idx)),
        Err(_) => SemanticIndex::open(&path)
            .map(Some)
            .map_err(|e| format!("failed to open {}: {e}", path.display())),
    }
}

/// Read current statistics for the default sidecar `semantic_index.sqlite` (empty stats if missing).
pub fn default_semantic_index_stats() -> SemanticIndexStats {
    match open_existing_semantic_index() {
        Ok(Some(idx)) => idx.stats().unwrap_or_default(),
        _ => SemanticIndexStats::default(),
    }
}

/// Pending document ready for hash comparison and batched embedding.
struct CandidateDoc {
    workspace: TeamId,
    kind: SemanticDocKind,
    doc_id: String,
    channel_id: String,
    ts: String,
    text: String,
    content_hash: String,
}

fn classify_message_doc_kind(message: &Message) -> SemanticDocKind {
    for file in &message.files {
        if is_canvas_file(file) {
            return SemanticDocKind::Canvas;
        }
        if is_snippet_file(file) {
            return SemanticDocKind::Snippet;
        }
    }
    SemanticDocKind::Message
}

fn compose_message_index_text(
    message: &Message,
    file_names: &str,
    file_transcripts: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let plain = mrkdwn_to_plain(&message.text);
    let trimmed = plain.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    let fn_trimmed = file_names.trim();
    if !fn_trimmed.is_empty() {
        parts.push(fn_trimmed.to_owned());
    }
    let ft_trimmed = file_transcripts.trim();
    if !ft_trimmed.is_empty() {
        parts.push(ft_trimmed.to_owned());
    } else {
        for file in &message.files {
            if let Some(tr) = extract_inline_file_transcript(file) {
                parts.push(tr);
            }
            if let Some(body) = extract_inline_file_body(file) {
                parts.push(body);
            }
        }
    }
    // Truncate very long canvases/snippets cleanly to ~4000 chars so hashing & tokenization stay fast.
    let joined = parts.join("\n");
    if joined.chars().count() > 4000 {
        joined.chars().take(4000).collect()
    } else {
        joined
    }
}

/// Incrementally index all messages, snippets, canvases, file transcripts, and huddle transcripts
/// from `store` into `index` using `embedder`, without pacing (for tests).
///
/// Unchanged documents (matching `(workspace, doc_kind, doc_id, content_hash, dims)`) are skipped.
#[cfg(any(test, feature = "test-support"))]
pub fn index_store_documents(
    store: &Store,
    index: &mut SemanticIndex,
    embedder: &dyn Embedder,
    workspace_filter: Option<&TeamId>,
    on_progress: impl FnMut(SemanticIndexProgress),
) -> std::result::Result<SemanticIndexReport, String> {
    index_store_documents_paced(
        store,
        index,
        embedder,
        workspace_filter,
        IndexPacing::NONE,
        on_progress,
    )
}

/// Incrementally index everything in `store` (see [`index_store_documents`]) with cooperative
/// [`IndexPacing`] between embedding batches.
pub fn index_store_documents_paced(
    store: &Store,
    index: &mut SemanticIndex,
    embedder: &dyn Embedder,
    workspace_filter: Option<&TeamId>,
    pacing: IndexPacing,
    mut on_progress: impl FnMut(SemanticIndexProgress),
) -> std::result::Result<SemanticIndexReport, String> {
    let model_id = embedder.model_id().to_owned();
    let dims = embedder.dims();
    let model_changed = index
        .ensure_model(&model_id, dims)
        .map_err(|e| format!("failed to update semantic_meta: {e}"))?;

    let workspaces: Vec<TeamId> = match workspace_filter {
        Some(ws) => vec![ws.clone()],
        None => store
            .list_workspaces()
            .map_err(|e| format!("failed to list workspaces: {e}"))?,
    };

    let mut report = SemanticIndexReport {
        model_changed,
        model_id,
        dims,
        ..Default::default()
    };

    for ws in workspaces {
        report.workspaces_indexed.push(ws.as_str().to_owned());
        let existing = index
            .existing_hashes(&ws)
            .map_err(|e| format!("failed to read existing hashes for {ws}: {e}"))?;
        let mut live_keys: HashSet<(SemanticDocKind, String)> = HashSet::new();
        let mut to_embed: Vec<CandidateDoc> = Vec::new();
        let mut total_ws = 0usize;
        let mut skipped_ws = 0usize;
        // Documents are checked against their stored hash as they are listed, so only changed
        // ones (not the whole workspace) stay in memory until they are embedded.
        let mut consider = |doc: CandidateDoc| {
            total_ws += 1;
            let key = (doc.kind, doc.doc_id.clone());
            let unchanged = existing.get(&key).is_some_and(|(prev_hash, prev_dims)| {
                *prev_hash == doc.content_hash && *prev_dims == dims
            });
            live_keys.insert(key);
            if unchanged {
                skipped_ws += 1;
            } else {
                to_embed.push(doc);
            }
        };

        // 1. Messages, snippets, and canvases from `message_current`.
        store
            .for_each_message_for_indexing(&ws, |channel, msg, file_names, file_transcripts| {
                let text = compose_message_index_text(&msg, &file_names, &file_transcripts);
                if text.trim().is_empty() {
                    return;
                }
                let hash = content_hash(&text);
                consider(CandidateDoc {
                    workspace: ws.clone(),
                    kind: classify_message_doc_kind(&msg),
                    doc_id: format!("{}:{}", channel.as_str(), msg.ts.as_str()),
                    channel_id: channel.as_str().to_owned(),
                    ts: msg.ts.as_str().to_owned(),
                    text,
                    content_hash: hash,
                });
            })
            .map_err(|e| format!("failed to list messages for {ws}: {e}"))?;

        // 2. Standalone / persisted file transcripts (`file_transcript`).
        let file_trs = store
            .list_file_transcripts_for_indexing(&ws)
            .map_err(|e| format!("failed to list file transcripts for {ws}: {e}"))?;
        for entry in file_trs {
            let text = entry.transcript.text.trim();
            if text.is_empty() {
                continue;
            }
            let truncated = if text.chars().count() > 4000 {
                text.chars().take(4000).collect::<String>()
            } else {
                text.to_owned()
            };
            let hash = content_hash(&truncated);
            consider(CandidateDoc {
                workspace: ws.clone(),
                kind: SemanticDocKind::FileTranscript,
                doc_id: entry.transcript.file_id.as_str().to_owned(),
                channel_id: entry
                    .channel
                    .map(|c| c.as_str().to_owned())
                    .unwrap_or_default(),
                ts: entry
                    .message_ts
                    .map(|t| t.as_str().to_owned())
                    .unwrap_or_else(|| format!("{}.000000", entry.transcript.updated_at.max(0))),
                text: truncated,
                content_hash: hash,
            });
        }

        // 3. Spoken huddle transcript segments (`huddle_transcript`).
        let huddle_trs = store
            .list_huddle_transcripts_for_indexing(&ws)
            .map_err(|e| format!("failed to list huddle transcripts for {ws}: {e}"))?;
        for seg in huddle_trs {
            let text = seg.text.trim();
            if text.is_empty() {
                continue;
            }
            let hash = content_hash(text);
            consider(CandidateDoc {
                workspace: ws.clone(),
                kind: SemanticDocKind::HuddleTranscript,
                doc_id: seg.id.to_string(),
                channel_id: seg.channel.as_str().to_owned(),
                ts: format!("{}.000000", seg.at_ms.div_euclid(1_000).max(0)),
                text: text.to_owned(),
                content_hash: hash,
            });
        }

        report.total_seen += total_ws;
        report.skipped_unchanged += skipped_ws;

        let mut embedded_ws = 0usize;
        let batch_count = to_embed.len().div_ceil(EMBED_BATCH_SIZE);
        for (batch_ix, chunk) in to_embed.chunks(EMBED_BATCH_SIZE).enumerate() {
            let texts: Vec<&str> = chunk.iter().map(|d| d.text.as_str()).collect();
            let vecs = embedder.embed_batch(&texts)?;
            if vecs.len() != chunk.len() {
                return Err(format!(
                    "embedder returned {} vectors for {} inputs",
                    vecs.len(),
                    chunk.len()
                ));
            }
            let batch: Vec<SemanticDocInput> = chunk
                .iter()
                .zip(vecs)
                .map(|(doc, embedding)| SemanticDocInput {
                    workspace: doc.workspace.clone(),
                    kind: doc.kind,
                    doc_id: doc.doc_id.clone(),
                    channel_id: doc.channel_id.clone(),
                    ts: doc.ts.clone(),
                    content_hash: doc.content_hash.clone(),
                    embedding,
                })
                .collect();
            index
                .upsert_batch(&batch)
                .map_err(|e| format!("failed to upsert semantic batch: {e}"))?;
            embedded_ws += batch.len();
            on_progress(SemanticIndexProgress {
                workspace: ws.clone(),
                processed: skipped_ws + embedded_ws,
                total: total_ws,
                embedded: embedded_ws,
                skipped: skipped_ws,
            });
            pacing.after_batch(batch_ix + 1, batch_ix + 1 < batch_count);
        }
        if to_embed.is_empty() {
            on_progress(SemanticIndexProgress {
                workspace: ws.clone(),
                processed: skipped_ws,
                total: total_ws,
                embedded: 0,
                skipped: skipped_ws,
            });
        }
        report.embedded += embedded_ws;

        let pruned = index
            .prune_workspace(&ws, &live_keys)
            .map_err(|e| format!("failed to prune stale vectors for {ws}: {e}"))?;
        report.pruned += pruned;
    }

    Ok(report)
}

/// Incrementally index a set of on-disk `<team_id>.sqlite` archive files into `index`.
pub fn index_disk_archives(
    archives: &[(TeamId, PathBuf)],
    index: &mut SemanticIndex,
    embedder: &dyn Embedder,
    on_progress: impl FnMut(SemanticIndexProgress),
) -> std::result::Result<SemanticIndexReport, String> {
    index_disk_archives_paced(archives, index, embedder, IndexPacing::NONE, on_progress)
}

/// [`index_disk_archives`] with cooperative [`IndexPacing`] between embedding batches.
pub fn index_disk_archives_paced(
    archives: &[(TeamId, PathBuf)],
    index: &mut SemanticIndex,
    embedder: &dyn Embedder,
    pacing: IndexPacing,
    mut on_progress: impl FnMut(SemanticIndexProgress),
) -> std::result::Result<SemanticIndexReport, String> {
    let mut combined = SemanticIndexReport {
        model_id: embedder.model_id().to_owned(),
        dims: embedder.dims(),
        ..Default::default()
    };
    let mut seen_ws = HashSet::new();
    for (ws, path) in archives {
        if !path.is_file() {
            continue;
        }
        let store = Store::open_for_reading(path)
            .map_err(|e| format!("failed to open archive {}: {e}", path.display()))?;
        let mut inner_workspaces = store.list_workspaces().unwrap_or_default();
        if inner_workspaces.is_empty() {
            inner_workspaces.push(ws.clone());
        }
        for inner_ws in inner_workspaces {
            if !seen_ws.insert(inner_ws.clone()) {
                continue;
            }
            let part = index_store_documents_paced(
                &store,
                index,
                embedder,
                Some(&inner_ws),
                pacing,
                &mut on_progress,
            )?;
            combined.workspaces_indexed.extend(part.workspaces_indexed);
            combined.total_seen += part.total_seen;
            combined.embedded += part.embedded;
            combined.skipped_unchanged += part.skipped_unchanged;
            combined.pruned += part.pruned;
            combined.model_changed |= part.model_changed;
        }
    }
    Ok(combined)
}

/// Verify that `index` was built with the same model as `embedder` so we never compare
/// incompatible vector spaces (e.g. two different 384-dim models like MiniLM vs BGE).
fn validate_index_model(
    index: &SemanticIndex,
    embedder: &dyn Embedder,
) -> std::result::Result<(), String> {
    let stored_model = index
        .model_id()
        .map_err(|e| format!("failed to read semantic_index model metadata: {e}"))?;
    if let Some(indexed_model) = stored_model
        && indexed_model != embedder.model_id()
    {
        return Err(format!(
            "semantic_index.sqlite was indexed with model '{indexed_model}', which does not match query model '{}'. Re-run `slackless archive index-semantic` with the matching model.",
            embedder.model_id()
        ));
    }
    Ok(())
}

/// Unified hybrid search across active in-memory/mounted [`WorkspaceSearchTarget`]s.
///
/// - `SearchMode::Keyword`: pure FTS5 (`search_across_stores`).
/// - `SearchMode::Semantic`: pure vector similarity from `index`, hydrated & filtered against `targets`.
/// - `SearchMode::Hybrid`: runs FTS5 + Semantic in tandem and blends rankings via Reciprocal Rank
///   Fusion (`fuse_rrf`).
pub fn hybrid_search_stores(
    targets: &[WorkspaceSearchTarget],
    index: &SemanticIndex,
    embedder: &dyn Embedder,
    query: &SearchQuery,
    mode: SearchMode,
    sort: SearchSort,
    limit: usize,
) -> std::result::Result<UnifiedSearchResults, String> {
    if limit == 0 || targets.is_empty() {
        return Ok(UnifiedSearchResults {
            workspaces_searched: Vec::new(),
            hits: Vec::new(),
        });
    }
    let free_text = query.free_text();
    if mode == SearchMode::Keyword || free_text.trim().is_empty() {
        return search_across_stores(targets, query, sort, limit).map_err(|e| e.to_string());
    }
    validate_index_model(index, embedder)?;

    let initial_limit = initial_candidate_limit(limit);
    let max_limit = max_candidate_limit(initial_limit);
    let workspaces: Vec<TeamId> = targets.iter().map(|t| t.workspace.clone()).collect();
    let ws_channels: Vec<HashMap<String, String>> =
        if query.filters.in_channels.is_empty() && query.filters.exclude_channels.is_empty() {
            Vec::new()
        } else {
            targets
                .iter()
                .map(|t| {
                    let store = read_store(&t.store);
                    store.channel_names(&t.workspace).unwrap_or_default()
                })
                .collect()
        };
    let resolved_filter = resolve_sql_filter(query, &ws_channels);
    let sql_filter = resolved_filter.as_filter();
    let query_vec = embedder.embed_query(&free_text)?;
    let params = SemanticSearchParams {
        index,
        query_vec: &query_vec,
        workspaces: &workspaces,
        sql_filter: &sql_filter,
        query,
        limit,
        initial_limit,
        max_limit,
    };
    let semantic_hits = search_and_hydrate_from_targets(targets, &params)?;

    match mode {
        SearchMode::Keyword => unreachable!(),
        SearchMode::Semantic => {
            let mut hits = semantic_hits;
            if sort == SearchSort::Recent {
                hits.sort_by(|a, b| {
                    b.message
                        .ts
                        .cmp(&a.message.ts)
                        .then_with(|| a.workspace.cmp(&b.workspace))
                });
            }
            hits.truncate(limit);
            let searched = targets
                .iter()
                .map(|t| (t.workspace.clone(), t.workspace_name.clone()))
                .collect();
            Ok(UnifiedSearchResults {
                workspaces_searched: searched,
                hits,
            })
        }
        SearchMode::Hybrid => {
            let fts_res = search_across_stores(targets, query, SearchSort::Relevant, initial_limit)
                .map_err(|e| e.to_string())?;
            let mut fused = fuse_unified_hits(fts_res.hits, semantic_hits, sort, limit);
            fused.truncate(limit);
            Ok(UnifiedSearchResults {
                workspaces_searched: fts_res.workspaces_searched,
                hits: fused,
            })
        }
    }
}

/// Unified hybrid search across on-disk `<team_id>.sqlite` archive files.
pub fn hybrid_search_disk_archives(
    archives: &[(TeamId, PathBuf)],
    index: &SemanticIndex,
    embedder: &dyn Embedder,
    query: &SearchQuery,
    mode: SearchMode,
    sort: SearchSort,
    limit: usize,
) -> std::result::Result<UnifiedSearchResults, String> {
    if limit == 0 || archives.is_empty() {
        return Ok(UnifiedSearchResults {
            workspaces_searched: Vec::new(),
            hits: Vec::new(),
        });
    }
    let free_text = query.free_text();
    if mode == SearchMode::Keyword || free_text.trim().is_empty() {
        return search_disk_archives(archives, query, sort, limit).map_err(|e| e.to_string());
    }
    validate_index_model(index, embedder)?;

    let initial_limit = initial_candidate_limit(limit);
    let max_limit = max_candidate_limit(initial_limit);
    let mut opened: Vec<(TeamId, Option<String>, Store)> = Vec::new();
    let mut workspace_ids: Vec<TeamId> = Vec::new();
    let mut seen_ws: HashSet<TeamId> = HashSet::new();

    for (ws, path) in archives {
        if !path.is_file() {
            continue;
        }
        let store = Store::open_for_reading(path)
            .map_err(|e| format!("failed to open archive {}: {e}", path.display()))?;
        let mut inner_ws = store.list_workspaces().unwrap_or_default();
        if inner_ws.is_empty() {
            inner_ws.push(ws.clone());
        }
        let mut iter = inner_ws.into_iter();
        let Some(first_ws) = iter.next() else {
            continue;
        };
        if seen_ws.insert(first_ws.clone()) {
            workspace_ids.push(first_ws.clone());
            let name = store
                .team(&first_ws)
                .ok()
                .flatten()
                .map(|t| t.name)
                .filter(|n| !n.trim().is_empty());
            opened.push((first_ws, name, store));
        }
        for extra_ws in iter {
            if !seen_ws.insert(extra_ws.clone()) {
                continue;
            }
            workspace_ids.push(extra_ws.clone());
            if let Ok(extra_store) = Store::open_for_reading(path) {
                let name = extra_store
                    .team(&extra_ws)
                    .ok()
                    .flatten()
                    .map(|t| t.name)
                    .filter(|n| !n.trim().is_empty());
                opened.push((extra_ws, name, extra_store));
            }
        }
    }

    if opened.is_empty() {
        return Ok(UnifiedSearchResults {
            workspaces_searched: Vec::new(),
            hits: Vec::new(),
        });
    }

    let ws_channels: Vec<HashMap<String, String>> =
        if query.filters.in_channels.is_empty() && query.filters.exclude_channels.is_empty() {
            Vec::new()
        } else {
            opened
                .iter()
                .map(|(ws, _, store)| store.channel_names(ws).unwrap_or_default())
                .collect()
        };
    let resolved_filter = resolve_sql_filter(query, &ws_channels);
    let sql_filter = resolved_filter.as_filter();
    let query_vec = embedder.embed_query(&free_text)?;
    let params = SemanticSearchParams {
        index,
        query_vec: &query_vec,
        workspaces: &workspace_ids,
        sql_filter: &sql_filter,
        query,
        limit,
        initial_limit,
        max_limit,
    };
    let semantic_hits = search_and_hydrate_from_stores(&opened, &params)?;

    match mode {
        SearchMode::Keyword => unreachable!(),
        SearchMode::Semantic => {
            let mut hits = semantic_hits;
            if sort == SearchSort::Recent {
                hits.sort_by(|a, b| {
                    b.message
                        .ts
                        .cmp(&a.message.ts)
                        .then_with(|| a.workspace.cmp(&b.workspace))
                });
            }
            hits.truncate(limit);
            let searched = opened.into_iter().map(|(ws, name, _)| (ws, name)).collect();
            Ok(UnifiedSearchResults {
                workspaces_searched: searched,
                hits,
            })
        }
        SearchMode::Hybrid => {
            let fts_res =
                search_disk_archives(archives, query, SearchSort::Relevant, initial_limit)
                    .map_err(|e| e.to_string())?;
            let fused = fuse_unified_hits(fts_res.hits, semantic_hits, sort, limit);
            Ok(UnifiedSearchResults {
                workspaces_searched: fts_res.workspaces_searched,
                hits: fused,
            })
        }
    }
}

/// Hybrid / semantic search across huddle transcripts in mounted [`WorkspaceSearchTarget`]s.
pub fn hybrid_search_huddle_transcripts_across_stores(
    targets: &[WorkspaceSearchTarget],
    index: &SemanticIndex,
    embedder: &dyn Embedder,
    query: &str,
    lang: Option<&str>,
    mode: SearchMode,
    limit: usize,
) -> std::result::Result<Vec<UnifiedTranscriptHit>, String> {
    if limit == 0 || targets.is_empty() {
        return Ok(Vec::new());
    }
    if mode == SearchMode::Keyword || query.trim().is_empty() {
        return Ok(search_huddle_transcripts_across_stores(
            targets, query, lang, limit,
        ));
    }
    validate_index_model(index, embedder)?;

    let initial_limit = initial_candidate_limit(limit);
    let max_limit = max_candidate_limit(initial_limit);
    let workspaces: Vec<TeamId> = targets.iter().map(|t| t.workspace.clone()).collect();
    let query_vec = embedder.embed_query(query)?;
    let lang_prefix = lang
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut channel_cache: HashMap<TeamId, HashMap<String, String>> = HashMap::new();
    let mut accepted: HashMap<(TeamId, String), UnifiedTranscriptHit> = HashMap::new();
    let mut rejected: HashSet<(TeamId, String)> = HashSet::new();
    let mut candidate_limit = initial_limit;

    let mut semantic_hits: Vec<UnifiedTranscriptHit> = loop {
        let sem_raw = index
            .search_filtered(
                &query_vec,
                Some(&workspaces),
                Some(&[SemanticDocKind::HuddleTranscript]),
                &SemanticSearchFilter::default(),
                candidate_limit,
                DEFAULT_MIN_SIMILARITY,
            )
            .map_err(|e| format!("semantic huddle transcript search failed: {e}"))?;
        let raw_len = sem_raw.len();

        // One read per workspace per pass, only for workspaces with uncached candidate hits.
        for target in targets {
            let has_pending = sem_raw.iter().any(|hit| {
                if hit.workspace != target.workspace {
                    return false;
                }
                let key = (hit.workspace.clone(), hit.doc_id.clone());
                !accepted.contains_key(&key) && !rejected.contains(&key)
            });
            if !has_pending {
                continue;
            }
            let store = read_store(&target.store);
            let channels = channel_cache
                .entry(target.workspace.clone())
                .or_insert_with(|| store.channel_names(&target.workspace).unwrap_or_default());
            for hit in &sem_raw {
                if hit.workspace != target.workspace {
                    continue;
                }
                let key = (hit.workspace.clone(), hit.doc_id.clone());
                if accepted.contains_key(&key) || rejected.contains(&key) {
                    continue;
                }
                let Ok(seg_id) = hit.doc_id.parse::<i64>() else {
                    rejected.insert(key);
                    continue;
                };
                let Ok(Some(segment)) = store.huddle_transcript_segment(&target.workspace, seg_id)
                else {
                    rejected.insert(key);
                    continue;
                };
                if let Some(ref lp) = lang_prefix
                    && !segment
                        .lang
                        .as_deref()
                        .is_some_and(|l| l.to_ascii_lowercase().starts_with(lp))
                {
                    rejected.insert(key);
                    continue;
                }
                let speaker_name = segment
                    .speaker_id
                    .as_ref()
                    .and_then(|u| store.user_display(&target.workspace, u).ok().flatten());
                accepted.insert(
                    key,
                    UnifiedTranscriptHit {
                        workspace: target.workspace.clone(),
                        workspace_name: target.workspace_name.clone(),
                        channel_name: channels.get(segment.channel.as_str()).cloned(),
                        speaker_name,
                        segment,
                    },
                );
            }
        }

        let matched_count = sem_raw
            .iter()
            .filter(|hit| accepted.contains_key(&(hit.workspace.clone(), hit.doc_id.clone())))
            .count();
        if matched_count >= limit || raw_len < candidate_limit || candidate_limit >= max_limit {
            let mut out = Vec::with_capacity(matched_count);
            for hit in sem_raw {
                if let Some(th) = accepted.remove(&(hit.workspace, hit.doc_id)) {
                    out.push(th);
                }
            }
            break out;
        }

        candidate_limit = candidate_limit
            .saturating_mul(SEMANTIC_WIDEN_FACTOR)
            .min(max_limit);
    };

    if mode == SearchMode::Semantic {
        semantic_hits.truncate(limit);
        return Ok(semantic_hits);
    }

    let fts_hits = search_huddle_transcripts_across_stores(targets, query, lang, initial_limit);
    Ok(fuse_transcript_hits(fts_hits, semantic_hits, limit))
}

/// Hybrid / semantic search across huddle transcripts in on-disk archive files.
pub fn hybrid_search_huddle_transcripts_in_disk_archives(
    archives: &[(TeamId, PathBuf)],
    index: &SemanticIndex,
    embedder: &dyn Embedder,
    query: &str,
    lang: Option<&str>,
    mode: SearchMode,
    limit: usize,
) -> std::result::Result<Vec<UnifiedTranscriptHit>, String> {
    if limit == 0 || archives.is_empty() {
        return Ok(Vec::new());
    }
    if mode == SearchMode::Keyword || query.trim().is_empty() {
        return Ok(search_huddle_transcripts_in_disk_archives(
            archives, query, lang, limit,
        ));
    }
    validate_index_model(index, embedder)?;

    let initial_limit = initial_candidate_limit(limit);
    let max_limit = max_candidate_limit(initial_limit);
    let mut store_by_ws: HashMap<TeamId, Rc<Store>> = HashMap::new();
    let mut workspaces: Vec<TeamId> = Vec::new();
    for (ws, path) in archives {
        let Ok(store) = Store::open_for_reading(path) else {
            continue;
        };
        let store = Rc::new(store);
        let inner = store.list_workspaces().unwrap_or_default();
        if inner.is_empty() {
            if store_by_ws.insert(ws.clone(), Rc::clone(&store)).is_none() {
                workspaces.push(ws.clone());
            }
        } else {
            for inner_ws in inner {
                if store_by_ws
                    .insert(inner_ws.clone(), Rc::clone(&store))
                    .is_none()
                {
                    workspaces.push(inner_ws);
                }
            }
        }
    }
    if workspaces.is_empty() {
        return Ok(Vec::new());
    }
    let query_vec = embedder.embed_query(query)?;
    let mut channel_names: HashMap<TeamId, HashMap<String, String>> = HashMap::new();
    let mut ws_names: HashMap<TeamId, Option<String>> = HashMap::new();
    let lang_prefix = lang
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let mut accepted: HashMap<(TeamId, String), UnifiedTranscriptHit> = HashMap::new();
    let mut rejected: HashSet<(TeamId, String)> = HashSet::new();
    let mut candidate_limit = initial_limit;

    let mut semantic_hits: Vec<UnifiedTranscriptHit> = loop {
        let sem_raw = index
            .search_filtered(
                &query_vec,
                Some(&workspaces),
                Some(&[SemanticDocKind::HuddleTranscript]),
                &SemanticSearchFilter::default(),
                candidate_limit,
                DEFAULT_MIN_SIMILARITY,
            )
            .map_err(|e| format!("semantic huddle transcript search failed: {e}"))?;
        let raw_len = sem_raw.len();

        for hit in &sem_raw {
            let key = (hit.workspace.clone(), hit.doc_id.clone());
            if accepted.contains_key(&key) || rejected.contains(&key) {
                continue;
            }
            let Ok(seg_id) = hit.doc_id.parse::<i64>() else {
                rejected.insert(key);
                continue;
            };
            let Some(store) = store_by_ws.get(&hit.workspace) else {
                rejected.insert(key);
                continue;
            };
            let Ok(Some(segment)) = store.huddle_transcript_segment(&hit.workspace, seg_id) else {
                rejected.insert(key);
                continue;
            };
            if let Some(ref lp) = lang_prefix
                && !segment
                    .lang
                    .as_deref()
                    .is_some_and(|l| l.to_ascii_lowercase().starts_with(lp))
            {
                rejected.insert(key);
                continue;
            }
            let ws_name = ws_names
                .entry(hit.workspace.clone())
                .or_insert_with(|| {
                    store
                        .team(&hit.workspace)
                        .ok()
                        .flatten()
                        .map(|t| t.name)
                        .filter(|n| !n.trim().is_empty())
                })
                .clone();
            let channels = channel_names
                .entry(hit.workspace.clone())
                .or_insert_with(|| store.channel_names(&hit.workspace).unwrap_or_default());
            let channel_name = channels.get(segment.channel.as_str()).cloned();
            let speaker_name = segment
                .speaker_id
                .as_ref()
                .and_then(|u| store.user_display(&hit.workspace, u).ok().flatten());
            accepted.insert(
                key,
                UnifiedTranscriptHit {
                    workspace: hit.workspace.clone(),
                    workspace_name: ws_name,
                    channel_name,
                    speaker_name,
                    segment,
                },
            );
        }

        let matched_count = sem_raw
            .iter()
            .filter(|hit| accepted.contains_key(&(hit.workspace.clone(), hit.doc_id.clone())))
            .count();
        if matched_count >= limit || raw_len < candidate_limit || candidate_limit >= max_limit {
            let mut out = Vec::with_capacity(matched_count);
            for hit in sem_raw {
                if let Some(th) = accepted.remove(&(hit.workspace, hit.doc_id)) {
                    out.push(th);
                }
            }
            break out;
        }

        candidate_limit = candidate_limit
            .saturating_mul(SEMANTIC_WIDEN_FACTOR)
            .min(max_limit);
    };

    if mode == SearchMode::Semantic {
        semantic_hits.truncate(limit);
        return Ok(semantic_hits);
    }

    let fts_hits = search_huddle_transcripts_in_disk_archives(archives, query, lang, initial_limit);
    Ok(fuse_transcript_hits(fts_hits, semantic_hits, limit))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum HitKey {
    Message(TeamId, ChannelId, Ts),
    FileTranscript(TeamId, FileId),
}

fn hit_key(hit: &UnifiedSearchHit) -> HitKey {
    if hit.kind == SearchHitKind::FileTranscript
        && hit.channel.as_str().starts_with("file:")
        && let Some(fid) = &hit.transcript_file_id
    {
        return HitKey::FileTranscript(hit.workspace.clone(), fid.clone());
    }
    HitKey::Message(
        hit.workspace.clone(),
        hit.channel.clone(),
        hit.message.ts.clone(),
    )
}

fn fuse_unified_hits(
    fts_hits: Vec<UnifiedSearchHit>,
    semantic_hits: Vec<UnifiedSearchHit>,
    sort: SearchSort,
    limit: usize,
) -> Vec<UnifiedSearchHit> {
    let mut by_key: HashMap<HitKey, UnifiedSearchHit> = HashMap::new();
    let mut fts_keys = Vec::with_capacity(fts_hits.len());
    for hit in fts_hits {
        let key = hit_key(&hit);
        fts_keys.push(key.clone());
        by_key.entry(key).or_insert(hit);
    }

    let mut sem_keys = Vec::with_capacity(semantic_hits.len());
    for hit in semantic_hits {
        let key = hit_key(&hit);
        sem_keys.push(key.clone());
        let sem_score = hit.semantic_score;
        by_key
            .entry(key)
            .and_modify(|existing| {
                if existing.semantic_score.is_none() {
                    existing.semantic_score = sem_score;
                }
            })
            .or_insert(hit);
    }

    let fused = fuse_rrf(&[(1.0, fts_keys), (1.0, sem_keys)], DEFAULT_RRF_K);
    let mut out: Vec<UnifiedSearchHit> = Vec::with_capacity(fused.len().min(limit));
    for (key, rrf) in fused {
        if let Some(mut hit) = by_key.remove(&key) {
            // Preserve the blended RRF score on `semantic_score` if no raw cosine was set,
            // and store negative RRF on `rank` so downstream BM25-style ascending sort works too.
            hit.rank = Some(-rrf);
            if hit.semantic_score.is_none() {
                hit.semantic_score = Some(rrf as f32);
            }
            out.push(hit);
        }
    }

    if sort == SearchSort::Recent {
        out.sort_by(|a, b| {
            b.message
                .ts
                .cmp(&a.message.ts)
                .then_with(|| a.workspace.cmp(&b.workspace))
        });
    }
    out.truncate(limit);
    out
}

fn fuse_transcript_hits(
    fts_hits: Vec<UnifiedTranscriptHit>,
    semantic_hits: Vec<UnifiedTranscriptHit>,
    limit: usize,
) -> Vec<UnifiedTranscriptHit> {
    let mut by_key: HashMap<(TeamId, i64), UnifiedTranscriptHit> = HashMap::new();
    let mut fts_keys = Vec::with_capacity(fts_hits.len());
    for hit in fts_hits {
        let key = (hit.workspace.clone(), hit.segment.id);
        fts_keys.push(key.clone());
        by_key.entry(key).or_insert(hit);
    }
    let mut sem_keys = Vec::with_capacity(semantic_hits.len());
    for hit in semantic_hits {
        let key = (hit.workspace.clone(), hit.segment.id);
        sem_keys.push(key.clone());
        by_key.entry(key).or_insert(hit);
    }
    let fused = fuse_rrf(&[(1.0, fts_keys), (1.0, sem_keys)], DEFAULT_RRF_K);
    fused
        .into_iter()
        .filter_map(|(k, _)| by_key.remove(&k))
        .take(limit)
        .collect()
}

struct HydrateMeta {
    workspace_name: Option<String>,
    channels: HashMap<String, String>,
    users: HashMap<UserId, UserSummary>,
}

fn load_hydrate_meta(store: &Store, ws: &TeamId, fallback_name: Option<&str>) -> HydrateMeta {
    let workspace_name = store
        .team(ws)
        .ok()
        .flatten()
        .map(|t| t.name)
        .filter(|n| !n.trim().is_empty())
        .or_else(|| {
            fallback_name
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(ToOwned::to_owned)
        });
    let channels = store.channel_names(ws).unwrap_or_default();
    let mut users = HashMap::new();
    if let Ok(list) = store.list_users(ws, None, true) {
        users.extend(list.into_iter().map(|u| (u.id.clone(), u)));
    }
    HydrateMeta {
        workspace_name,
        channels,
        users,
    }
}

type RawHitKey = (TeamId, SemanticDocKind, String);

struct SemanticSearchParams<'a> {
    index: &'a SemanticIndex,
    query_vec: &'a [f32],
    workspaces: &'a [TeamId],
    sql_filter: &'a SemanticSearchFilter<'a>,
    query: &'a SearchQuery,
    limit: usize,
    initial_limit: usize,
    max_limit: usize,
}

fn search_and_hydrate_from_targets(
    targets: &[WorkspaceSearchTarget],
    params: &SemanticSearchParams<'_>,
) -> std::result::Result<Vec<UnifiedSearchHit>, String> {
    let mut meta_cache: HashMap<TeamId, HydrateMeta> = HashMap::new();
    let mut accepted: HashMap<RawHitKey, UnifiedSearchHit> = HashMap::new();
    let mut rejected: HashSet<RawHitKey> = HashSet::new();
    let mut candidate_limit = params.initial_limit;

    loop {
        let sem_raw = params
            .index
            .search_filtered(
                params.query_vec,
                Some(params.workspaces),
                Some(MESSAGE_SEARCH_KINDS),
                params.sql_filter,
                candidate_limit,
                DEFAULT_MIN_SIMILARITY,
            )
            .map_err(|e| format!("semantic vector search failed: {e}"))?;
        let raw_len = sem_raw.len();

        // One read per workspace per pass, only for workspaces with newly returned candidates.
        for target in targets {
            let has_pending = sem_raw.iter().any(|sem| {
                if sem.workspace != target.workspace {
                    return false;
                }
                let key = (sem.workspace.clone(), sem.kind, sem.doc_id.clone());
                !accepted.contains_key(&key) && !rejected.contains(&key)
            });
            if !has_pending {
                continue;
            }
            let store = read_store(&target.store);
            let meta = meta_cache
                .entry(target.workspace.clone())
                .or_insert_with(|| {
                    load_hydrate_meta(&store, &target.workspace, target.workspace_name.as_deref())
                });
            for sem in &sem_raw {
                if sem.workspace != target.workspace {
                    continue;
                }
                let key = (sem.workspace.clone(), sem.kind, sem.doc_id.clone());
                if accepted.contains_key(&key) || rejected.contains(&key) {
                    continue;
                }
                if let Some(hit) = hydrate_one_hit(&store, sem, meta, params.query) {
                    accepted.insert(key, hit);
                } else {
                    rejected.insert(key);
                }
            }
        }

        let mut unique_keys: HashSet<HitKey> = HashSet::new();
        for sem in &sem_raw {
            let key = (sem.workspace.clone(), sem.kind, sem.doc_id.clone());
            if let Some(hit) = accepted.get(&key) {
                unique_keys.insert(hit_key(hit));
            }
        }
        if unique_keys.len() >= params.limit
            || raw_len < candidate_limit
            || candidate_limit >= params.max_limit
        {
            let mut seen_keys: HashSet<HitKey> = HashSet::new();
            let mut out = Vec::with_capacity(unique_keys.len());
            for sem in sem_raw {
                let key = (sem.workspace, sem.kind, sem.doc_id);
                if let Some(hit) = accepted.remove(&key)
                    && seen_keys.insert(hit_key(&hit))
                {
                    out.push(hit);
                }
            }
            return Ok(out);
        }

        candidate_limit = candidate_limit
            .saturating_mul(SEMANTIC_WIDEN_FACTOR)
            .min(params.max_limit);
    }
}

fn search_and_hydrate_from_stores(
    stores: &[(TeamId, Option<String>, Store)],
    params: &SemanticSearchParams<'_>,
) -> std::result::Result<Vec<UnifiedSearchHit>, String> {
    let mut by_ws: HashMap<&str, &(TeamId, Option<String>, Store)> = HashMap::new();
    for entry in stores {
        by_ws.insert(entry.0.as_str(), entry);
    }
    let mut meta_cache: HashMap<TeamId, HydrateMeta> = HashMap::new();
    let mut accepted: HashMap<RawHitKey, UnifiedSearchHit> = HashMap::new();
    let mut rejected: HashSet<RawHitKey> = HashSet::new();
    let mut candidate_limit = params.initial_limit;

    loop {
        let sem_raw = params
            .index
            .search_filtered(
                params.query_vec,
                Some(params.workspaces),
                Some(MESSAGE_SEARCH_KINDS),
                params.sql_filter,
                candidate_limit,
                DEFAULT_MIN_SIMILARITY,
            )
            .map_err(|e| format!("semantic vector search failed: {e}"))?;
        let raw_len = sem_raw.len();

        for sem in &sem_raw {
            let key = (sem.workspace.clone(), sem.kind, sem.doc_id.clone());
            if accepted.contains_key(&key) || rejected.contains(&key) {
                continue;
            }
            let Some((_, fallback, store)) = by_ws.get(sem.workspace.as_str()) else {
                rejected.insert(key);
                continue;
            };
            let meta = meta_cache
                .entry(sem.workspace.clone())
                .or_insert_with(|| load_hydrate_meta(store, &sem.workspace, fallback.as_deref()));
            if let Some(hit) = hydrate_one_hit(store, sem, meta, params.query) {
                accepted.insert(key, hit);
            } else {
                rejected.insert(key);
            }
        }

        let mut unique_keys: HashSet<HitKey> = HashSet::new();
        for sem in &sem_raw {
            let key = (sem.workspace.clone(), sem.kind, sem.doc_id.clone());
            if let Some(hit) = accepted.get(&key) {
                unique_keys.insert(hit_key(hit));
            }
        }
        if unique_keys.len() >= params.limit
            || raw_len < candidate_limit
            || candidate_limit >= params.max_limit
        {
            let mut seen_keys: HashSet<HitKey> = HashSet::new();
            let mut out = Vec::with_capacity(unique_keys.len());
            for sem in sem_raw {
                let key = (sem.workspace, sem.kind, sem.doc_id);
                if let Some(hit) = accepted.remove(&key)
                    && seen_keys.insert(hit_key(&hit))
                {
                    out.push(hit);
                }
            }
            return Ok(out);
        }

        candidate_limit = candidate_limit
            .saturating_mul(SEMANTIC_WIDEN_FACTOR)
            .min(params.max_limit);
    }
}

fn hydrate_one_hit(
    store: &Store,
    sem: &SemanticHit,
    meta: &HydrateMeta,
    query: &SearchQuery,
) -> Option<UnifiedSearchHit> {
    match sem.kind {
        SemanticDocKind::Message | SemanticDocKind::Snippet | SemanticDocKind::Canvas => {
            let (ch_str, ts_str) = if !sem.channel_id.is_empty() && !sem.ts.is_empty() {
                (sem.channel_id.as_str(), sem.ts.as_str())
            } else {
                sem.doc_id.split_once(':')?
            };
            let channel = ChannelId::from(ch_str);
            let ts = Ts::from(ts_str);
            let stored = store.message(&sem.workspace, &channel, &ts).ok()??;
            if !message_matches_filters(
                Some((store, &sem.workspace)),
                &stored.message,
                &channel,
                stored.deleted,
                meta,
                query,
            ) {
                return None;
            }
            let channel_name = meta.channels.get(channel.as_str()).cloned();
            let user_name = stored
                .message
                .user
                .as_ref()
                .and_then(|u| meta.users.get(u))
                .map(UserSummary::label)
                .or_else(|| stored.message.bot_profile.as_ref().map(|b| b.name.clone()));
            let kind = match sem.kind {
                SemanticDocKind::Canvas => SearchHitKind::Canvas,
                SemanticDocKind::Snippet => SearchHitKind::Snippet,
                _ => SearchHitKind::Message,
            };
            let (transcript_file_id, transcript_excerpt) = match kind {
                SearchHitKind::Canvas | SearchHitKind::Snippet => stored
                    .message
                    .files
                    .iter()
                    .find_map(|f| {
                        let body = extract_inline_file_body(f)?;
                        if body.is_empty() {
                            return None;
                        }
                        let ex = match_excerpt(&body, &query.terms)
                            .or_else(|| Some(truncate_chars(&body, 140)));
                        Some((Some(f.id.clone()), ex))
                    })
                    .unwrap_or_else(|| (stored.message.files.first().map(|f| f.id.clone()), None)),
                _ => (None, None),
            };
            Some(UnifiedSearchHit {
                workspace: sem.workspace.clone(),
                workspace_name: meta.workspace_name.clone(),
                channel,
                channel_name,
                user_name,
                message: stored.message,
                deleted: stored.deleted,
                kind,
                transcript_file_id,
                transcript_excerpt,
                rank: Some(-f64::from(sem.score)),
                semantic_score: Some(sem.score),
            })
        }
        SemanticDocKind::FileTranscript => {
            let f = &query.filters;
            let fid = FileId::from(sem.doc_id.as_str());
            let tr = store.file_transcript(&sem.workspace, &fid).ok()??;
            if text_matches_excluded_terms(&tr.text, &query.excluded_terms) {
                return None;
            }
            let excerpt = match_excerpt(&tr.text, &query.terms)
                .or_else(|| Some(truncate_chars(&tr.text, 140)));

            // When this transcript belongs to a real carrier message, hydrate the carrier
            // `StoredMessage` directly so author, text, deletion status, date bounds, and all
            // search filters match a normal Message hit instead of clobbering it with a synthetic
            // placeholder during hit deduplication.
            if !sem.channel_id.is_empty() && !sem.ts.is_empty() {
                let channel = ChannelId::from(sem.channel_id.as_str());
                let ts = Ts::from(sem.ts.as_str());
                if let Some(stored) = store.message(&sem.workspace, &channel, &ts).ok()? {
                    if !message_matches_filters(
                        Some((store, &sem.workspace)),
                        &stored.message,
                        &channel,
                        stored.deleted,
                        meta,
                        query,
                    ) {
                        return None;
                    }
                    let channel_name = meta.channels.get(channel.as_str()).cloned();
                    let user_name = stored
                        .message
                        .user
                        .as_ref()
                        .and_then(|u| meta.users.get(u))
                        .map(UserSummary::label)
                        .or_else(|| stored.message.bot_profile.as_ref().map(|b| b.name.clone()));
                    return Some(UnifiedSearchHit {
                        workspace: sem.workspace.clone(),
                        workspace_name: meta.workspace_name.clone(),
                        channel,
                        channel_name,
                        user_name,
                        message: stored.message,
                        deleted: stored.deleted,
                        kind: SearchHitKind::FileTranscript,
                        transcript_file_id: Some(tr.file_id),
                        transcript_excerpt: excerpt,
                        rank: Some(-f64::from(sem.score)),
                        semantic_score: Some(sem.score),
                    });
                }
            }

            // Fallback for truly unattached standalone file transcripts.
            let has_incompatible_filter = !f.in_channels.is_empty()
                || !f.from_users.is_empty()
                || !f.exclude_users.is_empty()
                || f.includes_user.is_some()
                || f.threads_only
                || f.has.iter().any(|h| *h != Has::File);
            if has_incompatible_filter {
                return None;
            }
            let effective_ts = Ts::from(sem.ts.as_str()).secs().unwrap_or(tr.updated_at);
            if let Some(before) = f.before
                && effective_ts >= before.unix_start()
            {
                return None;
            }
            if let Some(after) = f.after
                && effective_ts < after.unix_start() + 86_400
            {
                return None;
            }
            let channel = if !sem.channel_id.is_empty() {
                ChannelId::from(sem.channel_id.as_str())
            } else {
                ChannelId::from(format!("file:{}", tr.file_id))
            };
            let channel_name = meta.channels.get(channel.as_str()).cloned();
            if !f.exclude_channels.is_empty()
                && f.exclude_channels.iter().any(|c| {
                    let norm = c.trim_start_matches('#');
                    channel.as_str().eq_ignore_ascii_case(norm)
                        || channel_name
                            .as_deref()
                            .is_some_and(|n| n.trim_start_matches('#').eq_ignore_ascii_case(norm))
                })
            {
                return None;
            }
            let ts = if !sem.ts.is_empty() {
                Ts::from(sem.ts.as_str())
            } else {
                Ts::from(format!("{}.000000", tr.updated_at.max(0)))
            };
            let synthetic_msg = Message {
                ts,
                channel: Some(channel.clone()),
                text: tr.text.clone(),
                files: vec![File {
                    id: tr.file_id.clone(),
                    title: Some(format!("Transcript ({})", tr.file_id)),
                    ..Default::default()
                }],
                ..Default::default()
            };
            Some(UnifiedSearchHit {
                workspace: sem.workspace.clone(),
                workspace_name: meta.workspace_name.clone(),
                channel,
                channel_name,
                user_name: Some(tr.source),
                message: synthetic_msg,
                deleted: false,
                kind: SearchHitKind::FileTranscript,
                transcript_file_id: Some(tr.file_id),
                transcript_excerpt: excerpt,
                rank: Some(-f64::from(sem.score)),
                semantic_score: Some(sem.score),
            })
        }
        SemanticDocKind::HuddleTranscript => None,
    }
}

fn message_matches_filters(
    store_ws: Option<(&Store, &TeamId)>,
    message: &Message,
    channel: &ChannelId,
    deleted: bool,
    meta: &HydrateMeta,
    query: &SearchQuery,
) -> bool {
    let f: &SearchFilters = &query.filters;
    if deleted && !f.include_deleted {
        return false;
    }
    let ch_name = meta.channels.get(channel.as_str()).map(String::as_str);
    let matches_channel = |cand: &str| {
        let norm = cand.trim_start_matches('#');
        channel.as_str().eq_ignore_ascii_case(norm)
            || ch_name.is_some_and(|n| n.trim_start_matches('#').eq_ignore_ascii_case(norm))
    };
    if !f.in_channels.is_empty() && !f.in_channels.iter().any(|c| matches_channel(c)) {
        return false;
    }
    if f.exclude_channels.iter().any(|c| matches_channel(c)) {
        return false;
    }

    let user_id = message.user.as_ref().map(|u| u.as_str());
    let user = message.user.as_ref().and_then(|id| meta.users.get(id));
    let matches_user = |cand: &str| {
        user_id.is_some_and(|id| id.eq_ignore_ascii_case(cand))
            || user.is_some_and(|user| {
                user.name.eq_ignore_ascii_case(cand)
                    || user
                        .display_name
                        .as_deref()
                        .is_some_and(|d| d.eq_ignore_ascii_case(cand))
                    || user
                        .real_name
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(cand))
            })
    };
    if !f.from_users.is_empty() && !f.from_users.iter().any(|u| matches_user(u)) {
        return false;
    }
    if f.exclude_users.iter().any(|u| matches_user(u)) {
        return false;
    }

    if let Some(secs) = message.ts.secs() {
        if let Some(before) = f.before
            && secs >= before.unix_start()
        {
            return false;
        }
        if let Some(after) = f.after
            && secs < after.unix_start() + 86_400
        {
            return false;
        }
    }

    for has in &f.has {
        let ok = match has {
            Has::Link => {
                message.text.contains("http://")
                    || message.text.contains("https://")
                    || message
                        .attachments
                        .iter()
                        .any(|a| a.from_url.is_some() || a.title_link.is_some())
            }
            Has::File => !message.files.is_empty(),
            Has::Pin => !message.pinned_to.is_empty(),
            Has::Reaction => !message.reactions.is_empty(),
        };
        if !ok {
            return false;
        }
    }

    if let Some(uid) = &f.includes_user {
        let plain = format!("<@{uid}>");
        let aliased = format!("<@{uid}|");
        if !message.text.contains(&plain) && !message.text.contains(&aliased) {
            return false;
        }
    }
    if f.threads_only && message.thread_ts.is_none() {
        return false;
    }
    if message_matches_excluded_terms(store_ws, message, &query.excluded_terms) {
        return false;
    }
    true
}

/// Checks `-term` exclusions across the message body AND every indexed attachment/file field
/// (file names/titles, inline snippet/canvas body, inline and persisted file transcripts, and
/// attachment text/fields) so semantic filtering matches FTS5 `NOT` semantics.
fn message_matches_excluded_terms(
    store_ws: Option<(&Store, &TeamId)>,
    message: &Message,
    excluded_terms: &[String],
) -> bool {
    if excluded_terms.is_empty() {
        return false;
    }
    if text_matches_excluded_terms(&message.text, excluded_terms) {
        return true;
    }
    for att in &message.attachments {
        for field in [
            att.pretext.as_deref(),
            att.title.as_deref(),
            att.text.as_deref(),
            att.fallback.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if text_matches_excluded_terms(field, excluded_terms) {
                return true;
            }
        }
        for af in &att.fields {
            if af
                .title
                .as_deref()
                .is_some_and(|t| text_matches_excluded_terms(t, excluded_terms))
                || af
                    .value
                    .as_deref()
                    .is_some_and(|v| text_matches_excluded_terms(v, excluded_terms))
            {
                return true;
            }
        }
    }
    for file in &message.files {
        if file
            .name
            .as_deref()
            .is_some_and(|n| text_matches_excluded_terms(n, excluded_terms))
            || file
                .title
                .as_deref()
                .is_some_and(|t| text_matches_excluded_terms(t, excluded_terms))
            || extract_inline_file_body(file)
                .as_deref()
                .is_some_and(|b| text_matches_excluded_terms(b, excluded_terms))
            || extract_inline_file_transcript(file)
                .as_deref()
                .is_some_and(|tr| text_matches_excluded_terms(tr, excluded_terms))
        {
            return true;
        }
        if !file.id.as_str().is_empty()
            && let Some((store, ws)) = store_ws
            && let Ok(Some(tr)) = store.file_transcript(ws, &file.id)
            && text_matches_excluded_terms(&tr.text, excluded_terms)
        {
            return true;
        }
    }
    false
}

/// Match `-term` exclusions consistently with FTS token-level `NOT`: plain alphanumeric terms match
/// whole tokens (so `-cat` does not drop `"category"`), trailing `*` matches token prefixes, and
/// multi-token/punctuated terms fall back to case-insensitive substring matching.
fn text_matches_excluded_terms(text: &str, excluded_terms: &[String]) -> bool {
    if excluded_terms.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .collect();
    excluded_terms.iter().any(|ex| {
        let is_prefix = ex.ends_with('*');
        let needle = ex.trim_end_matches('*').to_lowercase();
        if needle.is_empty() {
            return false;
        }
        if needle.chars().all(char::is_alphanumeric) {
            if is_prefix {
                tokens.iter().any(|tok| tok.starts_with(&needle))
            } else {
                tokens.iter().any(|tok| *tok == needle)
            }
        } else {
            lower.contains(&needle)
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use slackless_store::NewHuddleTranscriptSegment;
    use slackless_types::{Conversation, FileMode, Profile, Team, User, UserId};

    use super::*;
    use crate::embeddings::HashProjectionEmbedder;
    use crate::search::discover_disk_archives;

    fn seed_ws(
        store: &mut Store,
        ws_id: &str,
        ws_name: &str,
        ch_id: &str,
        ch_name: &str,
        user_id: &str,
        user_name: &str,
    ) {
        let ws = TeamId::from(ws_id);
        store
            .upsert_team(
                &ws,
                &Team {
                    id: ws.clone(),
                    name: ws_name.into(),
                    domain: ws_name.to_lowercase(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ChannelId::from(ch_id),
                    name: Some(ch_name.into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_user(
                &ws,
                &User {
                    id: UserId::from(user_id),
                    name: user_name.into(),
                    profile: Profile {
                        display_name: Some(user_name.into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn paced_indexing_pauses_between_batches_and_matches_unpaced_results() {
        let mut store = Store::open_in_memory().unwrap();
        let ws = TeamId::from("T_PACE");
        seed_ws(&mut store, "T_PACE", "Acme", "C_ENG", "eng", "U1", "alice");
        // 3 batches of EMBED_BATCH_SIZE (32): 70 messages -> 32 + 32 + 6.
        let msgs: Vec<Message> = (0..70)
            .map(|i| Message {
                ts: Ts::from(format!("17000{i:05}.000000")),
                user: Some(UserId::from("U1")),
                text: format!("pacing document number {i} about deploy pipelines"),
                ..Default::default()
            })
            .collect();
        store
            .upsert_messages(&ws, &ChannelId::from("C_ENG"), &msgs)
            .unwrap();
        let embedder = HashProjectionEmbedder::new(32);

        let pacing = IndexPacing {
            yield_every: 1,
            pause: std::time::Duration::from_millis(25),
        };
        let mut paced_idx = SemanticIndex::open_in_memory().unwrap();
        let mut progress_events = 0usize;
        let started = std::time::Instant::now();
        let paced =
            index_store_documents_paced(&store, &mut paced_idx, &embedder, None, pacing, |_| {
                progress_events += 1
            })
            .unwrap();
        let elapsed = started.elapsed();
        // Pauses after batches 1 and 2 only (never after the final batch).
        assert!(
            elapsed >= std::time::Duration::from_millis(50),
            "expected >= 2 pauses, took {elapsed:?}"
        );
        assert_eq!(progress_events, 3);
        assert_eq!(paced.embedded, 70);

        let mut fast_idx = SemanticIndex::open_in_memory().unwrap();
        let fast = index_store_documents(&store, &mut fast_idx, &embedder, None, |_| {}).unwrap();
        assert_eq!(fast, paced);
        assert_eq!(
            fast_idx.stats().unwrap().total_docs,
            paced_idx.stats().unwrap().total_docs
        );

        // Disabled / zero-pause pacing never sleeps.
        IndexPacing::NONE.after_batch(1, true);
        IndexPacing {
            yield_every: 2,
            pause: std::time::Duration::ZERO,
        }
        .after_batch(2, true);
        assert_eq!(IndexPacing::BACKGROUND.yield_every, 1);
    }

    #[test]
    fn incremental_indexing_skips_unchanged_and_prunes_deleted() {
        let mut store = Store::open_in_memory().unwrap();
        let ws = TeamId::from("T_INC");
        seed_ws(&mut store, "T_INC", "Acme", "C_ENG", "eng", "U1", "alice");

        store
            .upsert_messages(
                &ws,
                &ChannelId::from("C_ENG"),
                &[
                    Message {
                        ts: Ts::from("1700000100.000000"),
                        user: Some(UserId::from("U1")),
                        text: "Kubernetes pod autoscaler rolled out cleanly".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1700000200.000000"),
                        user: Some(UserId::from("U1")),
                        text: "Attached architecture spec".into(),
                        files: vec![File {
                            id: FileId::from("F_CANVAS"),
                            name: Some("Architecture Canvas".into()),
                            filetype: Some("quip".into()),
                            preview: Some("Database sharding strategy and read replicas".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_CLIP"),
                "parakeet-v3",
                "Spoken walkthrough of quarterly latency targets",
            )
            .unwrap();
        store
            .insert_huddle_transcript_segment(
                &ws,
                &NewHuddleTranscriptSegment {
                    channel: &ChannelId::from("C_ENG"),
                    call_id: "R_CALL1",
                    thread_root_ts: None,
                    speaker_id: Some(&UserId::from("U1")),
                    lang: Some("en"),
                    source: "parakeet-v3",
                    text: "Let us double check the database failover runbook",
                    at_ms: 1_700_000_300_000,
                },
            )
            .unwrap();

        let embedder = HashProjectionEmbedder::new(64);
        let mut index = SemanticIndex::open_in_memory().unwrap();

        // First pass embeds all 4 docs (1 message, 1 canvas, 1 file transcript, 1 huddle transcript).
        let r1 = index_store_documents(&store, &mut index, &embedder, None, |_| {}).unwrap();
        assert_eq!(r1.total_seen, 4);
        assert_eq!(r1.embedded, 4);
        assert_eq!(r1.skipped_unchanged, 0);
        assert_eq!(r1.pruned, 0);
        let st = index.stats().unwrap();
        assert_eq!(st.messages, 1);
        assert_eq!(st.canvases, 1);
        assert_eq!(st.file_transcripts, 1);
        assert_eq!(st.huddle_transcripts, 1);

        // Second pass skips all 4 unchanged docs (0 re-embedded!).
        let r2 = index_store_documents(&store, &mut index, &embedder, None, |_| {}).unwrap();
        assert_eq!(r2.total_seen, 4);
        assert_eq!(r2.embedded, 0);
        assert_eq!(r2.skipped_unchanged, 4);
        assert_eq!(r2.pruned, 0);

        // Deleting a message causes incremental re-index to prune its vector.
        store
            .record_deletion(
                &ws,
                &ChannelId::from("C_ENG"),
                &Ts::from("1700000100.000000"),
                Some(&Ts::from("1700000101.000000")),
                None,
            )
            .unwrap();
        let r3 = index_store_documents(&store, &mut index, &embedder, None, |_| {}).unwrap();
        assert_eq!(r3.total_seen, 3);
        assert_eq!(r3.embedded, 0);
        assert_eq!(r3.skipped_unchanged, 3);
        assert_eq!(r3.pruned, 1);
        assert_eq!(index.stats().unwrap().total_docs, 3);
    }

    #[test]
    fn hybrid_and_semantic_search_across_multiple_workspaces_and_filters() {
        let mut store_a = Store::open_in_memory().unwrap();
        let ws_a = TeamId::from("T_ALPHA");
        seed_ws(
            &mut store_a,
            "T_ALPHA",
            "Alpha",
            "C_A1",
            "infra",
            "U_A1",
            "alice",
        );
        store_a
            .upsert_messages(
                &ws_a,
                &ChannelId::from("C_A1"),
                &[
                    Message {
                        ts: Ts::from("1700001000.000000"),
                        user: Some(UserId::from("U_A1")),
                        text: "Deploying kubernetes cluster rollback pipeline".into(),
                        ..Default::default()
                    },
                    Message {
                        ts: Ts::from("1700001005.000000"),
                        user: Some(UserId::from("U_A1")),
                        text: "Office lunch pizza order arrives at noon".into(),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();

        let mut store_b = Store::open_in_memory().unwrap();
        let ws_b = TeamId::from("T_BETA");
        seed_ws(
            &mut store_b,
            "T_BETA",
            "Beta",
            "C_B1",
            "platform",
            "U_B1",
            "bob",
        );
        store_b
            .upsert_messages(
                &ws_b,
                &ChannelId::from("C_B1"),
                &[Message {
                    ts: Ts::from("1700002000.000000"),
                    user: Some(UserId::from("U_B1")),
                    text: "Snippet attached".into(),
                    files: vec![File {
                        id: FileId::from("F_SNIP"),
                        name: Some("rollback.sh".into()),
                        mode: Some(FileMode::Snippet),
                        preview: Some("kubectl rollout undo deployment/api".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            )
            .unwrap();
        store_b
            .insert_huddle_transcript_segment(
                &ws_b,
                &NewHuddleTranscriptSegment {
                    channel: &ChannelId::from("C_B1"),
                    call_id: "R_BETA1",
                    thread_root_ts: None,
                    speaker_id: Some(&UserId::from("U_B1")),
                    lang: Some("en"),
                    source: "parakeet-v3",
                    text: "We rolled back the kubernetes deployment cleanly",
                    at_ms: 1_700_002_500_000,
                },
            )
            .unwrap();

        let embedder = HashProjectionEmbedder::new(128);
        let mut index = SemanticIndex::open_in_memory().unwrap();
        index_store_documents(&store_a, &mut index, &embedder, None, |_| {}).unwrap();
        index_store_documents(&store_b, &mut index, &embedder, None, |_| {}).unwrap();

        let targets = vec![
            WorkspaceSearchTarget {
                workspace: ws_a.clone(),
                workspace_name: Some("Alpha".into()),
                store: Arc::new(Mutex::new(store_a)),
            },
            WorkspaceSearchTarget {
                workspace: ws_b.clone(),
                workspace_name: Some("Beta".into()),
                store: Arc::new(Mutex::new(store_b)),
            },
        ];

        // Semantic search with a query that has partial morphological overlap ("deployment rollout")
        // finds both Alpha's message and Beta's snippet across workspaces.
        let q = SearchQuery::parse("deployment rollout kubernetes");
        let sem = hybrid_search_stores(
            &targets,
            &index,
            &embedder,
            &q,
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .unwrap();
        assert!(
            sem.hits.len() >= 2,
            "expected cross-workspace semantic hits, got {}",
            sem.hits.len()
        );
        assert!(sem.hits.iter().any(|h| h.workspace == ws_a));
        assert!(
            sem.hits
                .iter()
                .any(|h| h.workspace == ws_b && h.kind == SearchHitKind::Snippet)
        );
        assert!(sem.hits.iter().all(|h| h.semantic_score.is_some()));

        // Hybrid RRF blends FTS5 + semantic cleanly and respects Slack modifiers (`in:#platform`).
        let q_filtered = SearchQuery::parse("in:#platform rollback");
        let hybrid = hybrid_search_stores(
            &targets,
            &index,
            &embedder,
            &q_filtered,
            SearchMode::Hybrid,
            SearchSort::Relevant,
            10,
        )
        .unwrap();
        assert_eq!(hybrid.hits.len(), 1);
        assert_eq!(hybrid.hits[0].workspace, ws_b);
        assert_eq!(hybrid.hits[0].kind, SearchHitKind::Snippet);

        // Hybrid huddle transcript search across stores finds Beta's spoken segment.
        let trs = hybrid_search_huddle_transcripts_across_stores(
            &targets,
            &index,
            &embedder,
            "kubernetes rollback",
            None,
            SearchMode::Hybrid,
            10,
        )
        .unwrap();
        assert_eq!(trs.len(), 1);
        assert_eq!(trs[0].workspace, ws_b);
        assert_eq!(trs[0].segment.call_id, "R_BETA1");
    }

    #[test]
    fn hybrid_search_rejects_cross_model_mismatch_with_same_dims() {
        let mut store = Store::open_in_memory().unwrap();
        let ws = TeamId::from("T_MODEL");
        seed_ws(&mut store, "T_MODEL", "Acme", "C1", "eng", "U1", "alice");
        store
            .upsert_message(
                &ws,
                &ChannelId::from("C1"),
                &Message {
                    ts: Ts::from("1700001000.000000"),
                    user: Some(UserId::from("U1")),
                    text: "Kubernetes cluster autoscaling".into(),
                    ..Default::default()
                },
            )
            .unwrap();

        let emb_a = HashProjectionEmbedder::with_model_id(384, "onnx:all-MiniLM-L6-v2");
        let emb_b = HashProjectionEmbedder::with_model_id(384, "onnx:bge-small-en-v1.5");
        let mut index = SemanticIndex::open_in_memory().unwrap();
        index_store_documents(&store, &mut index, &emb_a, None, |_| {}).unwrap();

        let targets = vec![WorkspaceSearchTarget {
            workspace: ws,
            workspace_name: Some("Acme".into()),
            store: Arc::new(Mutex::new(store)),
        }];
        let q = SearchQuery::parse("kubernetes");
        let err = hybrid_search_stores(
            &targets,
            &index,
            &emb_b,
            &q,
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .unwrap_err();
        assert!(err.contains("all-MiniLM-L6-v2"));
        assert!(err.contains("bge-small-en-v1.5"));

        let tr_err = hybrid_search_huddle_transcripts_across_stores(
            &targets,
            &index,
            &emb_b,
            "kubernetes",
            None,
            SearchMode::Hybrid,
            10,
        )
        .unwrap_err();
        assert!(tr_err.contains("bge-small-en-v1.5"));
    }

    #[test]
    fn discover_disk_archives_excludes_semantic_index_sidecar() {
        let dir = std::env::temp_dir().join(format!(
            "slackless-semantic-discover-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("T100.sqlite"), b"").unwrap();
        std::fs::write(dir.join("semantic_index.sqlite"), b"").unwrap();
        let found = discover_disk_archives(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, TeamId::from("T100"));
    }

    #[test]
    fn semantic_file_transcript_hydration_honors_exclude_channels_and_exclude_users() {
        let mut store = Store::open_in_memory().expect("store");
        let ws = TeamId::from("T1");
        let secret_ch = ChannelId::from("C_SECRET");
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: secret_ch.clone(),
                    name: Some("secret".into()),
                    ..Default::default()
                },
            )
            .expect("conv");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_CLIP1"),
                "vtt",
                "quarterly launch roadmap review",
            )
            .expect("upsert transcript");

        let emb = HashProjectionEmbedder::with_model_id(64, "test:hash");
        let mut index = SemanticIndex::open_in_memory().expect("index");
        index
            .ensure_model(emb.model_id(), emb.dims())
            .expect("model");
        let vec = emb
            .embed_query("quarterly launch roadmap review")
            .expect("embed");
        index
            .upsert_batch(&[SemanticDocInput {
                workspace: ws.clone(),
                kind: SemanticDocKind::FileTranscript,
                doc_id: "F_CLIP1".into(),
                channel_id: secret_ch.as_str().to_owned(),
                ts: "1700001000.000100".into(),
                content_hash: "h1".into(),
                embedding: vec,
            }])
            .expect("upsert vec");

        let targets = vec![WorkspaceSearchTarget {
            workspace: ws,
            workspace_name: Some("Acme".into()),
            store: Arc::new(Mutex::new(store)),
        }];

        // Unfiltered semantic search finds the FileTranscript hit.
        let unfiltered = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse("quarterly launch roadmap"),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("unfiltered");
        assert_eq!(unfiltered.hits.len(), 1);

        // `-in:#secret` and `-from:@alice` must filter out the FileTranscript hit.
        let excl_ch = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse("quarterly launch roadmap -in:#secret"),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("exclude channel");
        assert!(
            excl_ch.hits.is_empty(),
            "excluded channel leaked: {excl_ch:?}"
        );

        let excl_user = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse("quarterly launch roadmap -from:@alice"),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("exclude user");
        assert!(
            excl_user.hits.is_empty(),
            "excluded user leaked: {excl_user:?}"
        );
    }

    #[test]
    fn message_matches_filters_matrix() {
        use slackless_types::{Attachment, Reaction};

        let ch = ChannelId::from("C_ENG");
        let u1 = UserId::from("U1");
        let meta = HydrateMeta {
            workspace_name: Some("Acme".into()),
            channels: HashMap::from([("C_ENG".into(), "engineering".into())]),
            users: HashMap::from([(
                u1.clone(),
                UserSummary {
                    id: u1.clone(),
                    name: "alice".into(),
                    display_name: Some("Ali".into()),
                    real_name: Some("Alice Lovelace".into()),
                    is_bot: false,
                    deleted: false,
                },
            )]),
        };
        // 2024-06-15 12:00:00 UTC = 1718452800; exact midnight 2024-06-15 00:00:00 UTC = 1718409600
        let rich = Message {
            ts: Ts::from("1718452800.000100"),
            user: Some(u1),
            text: "Check https://example.com ping category <@U2|bob> deploy".into(),
            thread_ts: Some(Ts::from("1718452700.000100")),
            files: vec![File {
                id: FileId::from("F1"),
                ..Default::default()
            }],
            pinned_to: vec![ch.clone()],
            reactions: vec![Reaction {
                name: "rocket".into(),
                count: 1,
                users: vec![UserId::from("U2")],
            }],
            ..Default::default()
        };
        let plain_attach_link = Message {
            ts: Ts::from("1718452800.000200"),
            user: Some(UserId::from("U1")),
            text: "Ping <@U2> without inline url".into(),
            attachments: vec![Attachment {
                from_url: Some("https://attach.example".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let title_link_only = Message {
            ts: Ts::from("1718409600.000000"), // exact UTC midnight 2024-06-15T00:00:00Z
            user: Some(UserId::from("U1")),
            text: "Midnight release note".into(),
            attachments: vec![Attachment {
                title_link: Some("https://title.example".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let no_link = Message {
            ts: Ts::from("1718409599.000000"), // 2024-06-14T23:59:59Z
            user: Some(UserId::from("U1")),
            text: "Plain message without any link".into(),
            ..Default::default()
        };

        let cases: &[(&str, &Message, bool, bool)] = &[
            ("in:#engineering deploy", &rich, false, true),
            ("in:C_ENG deploy", &rich, false, true),
            ("in:#other deploy", &rich, false, false),
            ("-in:#ENGINEERING deploy", &rich, false, false),
            ("-in:#other deploy", &rich, false, true),
            ("from:@alice deploy", &rich, false, true),
            ("from:Ali deploy", &rich, false, true),
            ("from:U1 deploy", &rich, false, true),
            ("from:@bob deploy", &rich, false, false),
            ("-from:@alice deploy", &rich, false, false),
            ("-from:@bob deploy", &rich, false, true),
            ("before:2024-06-16 deploy", &rich, false, true),
            ("before:2024-06-15 deploy", &rich, false, false),
            ("before:2024-06-15", &title_link_only, false, false),
            ("before:2024-06-15", &no_link, false, true),
            ("after:2024-06-14 deploy", &rich, false, true),
            ("after:2024-06-15 deploy", &rich, false, false),
            ("after:2024-06-14", &title_link_only, false, true),
            ("after:2024-06-14", &no_link, false, false),
            (
                "has:link has:file has:pin has:reaction deploy",
                &rich,
                false,
                true,
            ),
            ("has:link", &plain_attach_link, false, true),
            ("has:link", &title_link_only, false, true),
            ("has:link", &no_link, false, false),
            ("has:file", &plain_attach_link, false, false),
            ("has:pin", &plain_attach_link, false, false),
            ("has:reaction", &plain_attach_link, false, false),
            // Token-level exclusion: `-cat` does NOT drop "category", while `-cat*` and `-ping` do.
            ("deploy -cat", &rich, false, true),
            ("deploy -cat*", &rich, false, false),
            ("deploy -ping", &rich, false, false),
            ("deploy -ping*", &rich, false, false),
            ("deploy -missing*", &rich, false, true),
            ("deploy", &rich, true, false),
        ];
        for &(raw_q, msg, deleted, expected) in cases {
            let q = SearchQuery::parse(raw_q);
            assert_eq!(
                message_matches_filters(None, msg, &ch, deleted, &meta, &q),
                expected,
                "query={raw_q:?} deleted={deleted}"
            );
        }

        // Programmatic filters (`includes_user`, `threads_only`, `include_deleted`).
        for (uid, msg, expected) in [
            ("U2", &rich, true),
            ("U2", &plain_attach_link, true),
            ("U999", &rich, false),
        ] {
            let mut q = SearchQuery::parse("deploy");
            q.filters.includes_user = Some(uid.into());
            assert_eq!(
                message_matches_filters(None, msg, &ch, false, &meta, &q),
                expected,
                "includes_user={uid}"
            );
        }
        let mut threads_q = SearchQuery::parse("deploy");
        threads_q.filters.threads_only = true;
        assert!(message_matches_filters(
            None, &rich, &ch, false, &meta, &threads_q
        ));
        assert!(!message_matches_filters(
            None,
            &plain_attach_link,
            &ch,
            false,
            &meta,
            &threads_q
        ));

        let mut inc_del = SearchQuery::parse("deploy");
        inc_del.filters.include_deleted = true;
        assert!(message_matches_filters(
            None, &rich, &ch, true, &meta, &inc_del
        ));
    }

    #[test]
    fn disk_archive_indexing_hybrid_search_sort_and_huddle_lang_filter() {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        struct FailingEmbedder<'a>(&'a str);
        impl Embedder for FailingEmbedder<'_> {
            fn model_id(&self) -> &str {
                self.0
            }
            fn dims(&self) -> usize {
                64
            }
            fn embed_document(&self, _text: &str) -> std::result::Result<Vec<f32>, String> {
                Err("embed_document must not be called".into())
            }
            fn embed_query(&self, _query: &str) -> std::result::Result<Vec<f32>, String> {
                Err("embed_query must not be called when no archive opened".into())
            }
        }

        let dir_guard = TempDirGuard(
            std::env::temp_dir().join(format!("slackless-sem-disk-test-{}", std::process::id())),
        );
        let dir = &dir_guard.0;
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).expect("mkdir");
        // Deliberately use a file stem (`T_STEM`) different from inner workspace (`T_INNER`) to
        // verify both message and huddle-transcript disk searches resolve inner workspaces.
        let db_path = dir.join("T_STEM.sqlite");
        let file_ws = TeamId::from("T_STEM");
        let inner_ws = TeamId::from("T_INNER");
        let older_ts = Ts::from("1700000100.000000");
        let newer_ts = Ts::from("1700000900.000000");

        {
            let mut store = Store::open(&db_path).expect("open store");
            seed_ws(&mut store, "T_INNER", "DiskCo", "C1", "eng", "U1", "alice");
            store
                .upsert_messages(
                    &inner_ws,
                    &ChannelId::from("C1"),
                    &[
                        // Older message is the stronger relevance match for "kubernetes".
                        Message {
                            ts: older_ts.clone(),
                            user: Some(UserId::from("U1")),
                            text: "kubernetes kubernetes kubernetes".into(),
                            ..Default::default()
                        },
                        // Newer message is a weaker relevance match (long filler around one hit).
                        Message {
                            ts: newer_ts.clone(),
                            user: Some(UserId::from("U1")),
                            text: "kubernetes quarterly office snacks inventory checklist agenda"
                                .into(),
                            ..Default::default()
                        },
                    ],
                )
                .expect("msgs");
            store
                .insert_huddle_transcript_segment(
                    &inner_ws,
                    &NewHuddleTranscriptSegment {
                        channel: &ChannelId::from("C1"),
                        call_id: "R1",
                        thread_root_ts: None,
                        speaker_id: Some(&UserId::from("U1")),
                        lang: Some("en-US"),
                        source: "parakeet-v3",
                        text: "kubernetes failover rehearsal went smoothly",
                        at_ms: 1_700_000_500_000,
                    },
                )
                .expect("en seg");
            store
                .insert_huddle_transcript_segment(
                    &inner_ws,
                    &NewHuddleTranscriptSegment {
                        channel: &ChannelId::from("C1"),
                        call_id: "R2",
                        thread_root_ts: None,
                        speaker_id: Some(&UserId::from("U1")),
                        lang: Some("sv-SE"),
                        source: "parakeet-v3",
                        text: "kubernetes failover övning gick bra",
                        at_ms: 1_700_000_600_000,
                    },
                )
                .expect("sv seg");
        }

        let emb = HashProjectionEmbedder::new(64);
        let mut index = SemanticIndex::open_in_memory().expect("index");
        let missing = (TeamId::from("T_NONE"), dir.join("missing.sqlite"));
        let archives = vec![missing.clone(), (file_ws, db_path.clone())];

        let report = index_disk_archives(&archives, &mut index, &emb, |_| {}).expect("index disk");
        assert_eq!(report.embedded, 4);

        // Missing-only archives return empty WITHOUT calling embed_query (pinned by FailingEmbedder).
        let failing_emb = FailingEmbedder(emb.model_id());
        let q = SearchQuery::parse("kubernetes");
        for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
            assert!(
                hybrid_search_disk_archives(
                    std::slice::from_ref(&missing),
                    &index,
                    &failing_emb,
                    &q,
                    mode,
                    SearchSort::Relevant,
                    10,
                )
                .expect("missing-only message search must skip embed_query")
                .hits
                .is_empty()
            );
            assert!(
                hybrid_search_huddle_transcripts_in_disk_archives(
                    std::slice::from_ref(&missing),
                    &index,
                    &failing_emb,
                    "kubernetes failover",
                    None,
                    mode,
                    10,
                )
                .expect("missing-only transcript search must skip embed_query")
                .is_empty()
            );
        }
        assert!(
            hybrid_search_disk_archives(
                &archives,
                &index,
                &emb,
                &q,
                SearchMode::Hybrid,
                SearchSort::Recent,
                0,
            )
            .expect("limit 0")
            .hits
            .is_empty()
        );

        // SearchSort::Relevant puts the older (stronger) match first; SearchSort::Recent flips the
        // order so the newer message is first across Semantic, Hybrid, and Keyword modes.
        for mode in [
            SearchMode::Semantic,
            SearchMode::Hybrid,
            SearchMode::Keyword,
        ] {
            let relevant = hybrid_search_disk_archives(
                &archives,
                &index,
                &emb,
                &q,
                mode,
                SearchSort::Relevant,
                10,
            )
            .expect("relevant disk search");
            assert_eq!(relevant.hits.len(), 2, "mode={mode:?}");
            assert_eq!(
                relevant.hits[0].message.ts, older_ts,
                "SearchSort::Relevant must rank stronger older match first for {mode:?}"
            );

            let recent = hybrid_search_disk_archives(
                &archives,
                &index,
                &emb,
                &q,
                mode,
                SearchSort::Recent,
                10,
            )
            .expect("recent disk search");
            assert_eq!(recent.hits.len(), 2, "mode={mode:?}");
            assert_eq!(
                recent.hits[0].message.ts, newer_ts,
                "SearchSort::Recent must rank newer message first for {mode:?}"
            );
        }

        // Huddle transcripts disk search resolves inner workspace ids (`T_INNER` inside `T_STEM.sqlite`)
        // and respects case-insensitive `lang` prefix filter across all three modes.
        for mode in [
            SearchMode::Semantic,
            SearchMode::Hybrid,
            SearchMode::Keyword,
        ] {
            let en = hybrid_search_huddle_transcripts_in_disk_archives(
                &archives,
                &index,
                &emb,
                "kubernetes failover",
                Some("EN"),
                mode,
                10,
            )
            .expect("en transcripts");
            assert_eq!(en.len(), 1, "mode={mode:?}");
            assert_eq!(en[0].segment.call_id, "R1");
            assert_eq!(en[0].workspace, inner_ws);

            let sv = hybrid_search_huddle_transcripts_in_disk_archives(
                &archives,
                &index,
                &emb,
                "kubernetes failover",
                Some("sv"),
                mode,
                10,
            )
            .expect("sv transcripts");
            assert_eq!(sv.len(), 1, "mode={mode:?}");
            assert_eq!(sv[0].segment.call_id, "R2");
            assert_eq!(sv[0].workspace, inner_ws);
        }

        // Multi-workspace archive (2 inner workspaces in one DB) + FileTranscript semantic filters
        // (`has:file`, `before:`, `after:`, `-term`, incompatible `in:#ch`) + store-target huddle search.
        let extra_ws = TeamId::from("T_EXTRA");
        {
            let mut s = Store::open(&db_path).expect("reopen db");
            s.upsert_team(
                &extra_ws,
                &slackless_types::Team {
                    id: extra_ws.clone(),
                    name: "ExtraCo".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            s.upsert_file_transcript(
                &inner_ws,
                &FileId::from("F_AUDIO1"),
                "parakeet-v3",
                "kubernetes failover runbook postmortem",
            )
            .unwrap();
            s.insert_huddle_transcript_segment(
                &extra_ws,
                &slackless_store::NewHuddleTranscriptSegment {
                    channel: &ChannelId::from("C_EXT"),
                    call_id: "R_EXT",
                    thread_root_ts: None,
                    speaker_id: None,
                    lang: Some("en"),
                    source: "parakeet-v3",
                    text: "kubernetes failover drill in extra workspace",
                    at_ms: 1_700_000_500_000,
                },
            )
            .unwrap();
        }
        let report2 = index_disk_archives(&archives, &mut index, &emb, |_| {}).expect("reindex");
        assert!(report2.embedded >= 2);

        // FileTranscript hit appears with `has:file`, is filtered out by `-postmortem` and `in:#ops`.
        let q_file = SearchQuery::parse("kubernetes failover has:file");
        let file_hits = hybrid_search_disk_archives(
            &archives,
            &index,
            &emb,
            &q_file,
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("file transcript search");
        assert!(
            file_hits
                .hits
                .iter()
                .any(|h| h.transcript_file_id.as_ref().map(|f| f.as_str()) == Some("F_AUDIO1")),
            "has:file semantic search must return F_AUDIO1 transcript hit"
        );
        let q_excl = SearchQuery::parse("kubernetes failover has:file -postmortem");
        let excl_hits = hybrid_search_disk_archives(
            &archives,
            &index,
            &emb,
            &q_excl,
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("excluded term search");
        assert!(
            !excl_hits
                .hits
                .iter()
                .any(|h| h.transcript_file_id.as_ref().map(|f| f.as_str()) == Some("F_AUDIO1")),
            "-postmortem must filter out F_AUDIO1"
        );
        let q_in = SearchQuery::parse("kubernetes failover in:#ops");
        let in_hits = hybrid_search_disk_archives(
            &archives,
            &index,
            &emb,
            &q_in,
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("in:#ops search");
        assert!(
            !in_hits
                .hits
                .iter()
                .any(|h| h.transcript_file_id.as_ref().map(|f| f.as_str()) == Some("F_AUDIO1")),
            "in:#ops is incompatible with file transcripts"
        );

        // Store-target huddle transcript search across both workspaces with lang filter.
        let store_arc = std::sync::Arc::new(std::sync::Mutex::new(
            Store::open(&db_path).expect("open store for targets"),
        ));
        let targets = vec![
            crate::search::WorkspaceSearchTarget {
                workspace: inner_ws.clone(),
                workspace_name: Some("InnerCo".into()),
                store: std::sync::Arc::clone(&store_arc),
            },
            crate::search::WorkspaceSearchTarget {
                workspace: extra_ws.clone(),
                workspace_name: Some("ExtraCo".into()),
                store: store_arc,
            },
        ];
        let store_en = hybrid_search_huddle_transcripts_across_stores(
            &targets,
            &index,
            &emb,
            "kubernetes failover",
            Some("en"),
            SearchMode::Hybrid,
            10,
        )
        .expect("hybrid store transcript search");
        assert!(
            store_en.iter().any(|h| h.segment.call_id == "R1")
                && store_en.iter().any(|h| h.segment.call_id == "R_EXT"),
            "must find English segments across both workspaces; got {:?}",
            store_en
                .iter()
                .map(|h| &h.segment.call_id)
                .collect::<Vec<_>>()
        );
        let store_sem_sv = hybrid_search_huddle_transcripts_across_stores(
            &targets,
            &index,
            &emb,
            "kubernetes failover",
            Some("sv"),
            SearchMode::Semantic,
            10,
        )
        .expect("semantic sv transcript search");
        assert_eq!(store_sem_sv.len(), 1);
        assert_eq!(store_sem_sv[0].segment.call_id, "R2");
    }

    #[test]
    fn deleted_carrier_file_transcript_does_not_leak_in_fts_semantic_or_hybrid() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch_secret = ChannelId::from("C_SECRET");
        seed_ws(
            &mut store, "T1", "Acme", "C_SECRET", "secret", "U1", "Alice",
        );

        let ts = Ts::from("1718452800.000100");
        let carrier = Message {
            ts: ts.clone(),
            user: Some(UserId::from("U1")),
            text: "sensitive clip upload".into(),
            files: vec![File {
                id: FileId::from("F_DEL_CLIP"),
                name: Some("clip.mp4".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .upsert_messages(&ws, &ch_secret, &[carrier])
            .expect("upsert carrier");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_DEL_CLIP"),
                "whisper",
                "quantum lighthouse secret audit",
            )
            .expect("upsert transcript");

        let mut index = SemanticIndex::open_in_memory().expect("in-memory semantic index");
        let emb = HashProjectionEmbedder::new(64);
        index_store_documents(&store, &mut index, &emb, None, |_| {}).expect("initial index");

        let shared_store = Arc::new(Mutex::new(store));
        let targets = vec![WorkspaceSearchTarget {
            workspace: ws.clone(),
            workspace_name: Some("Acme".into()),
            store: Arc::clone(&shared_store),
        }];

        // Sanity check: visible across all three modes before deletion.
        for mode in [
            SearchMode::Keyword,
            SearchMode::Semantic,
            SearchMode::Hybrid,
        ] {
            let before = hybrid_search_stores(
                &targets,
                &index,
                &emb,
                &SearchQuery::parse("quantum lighthouse"),
                mode,
                SearchSort::Relevant,
                10,
            )
            .expect("pre-delete search");
            assert_eq!(
                before.hits.len(),
                1,
                "carrier must be visible before deletion in mode={mode:?}"
            );
        }

        // Delete the carrier message.
        shared_store
            .lock()
            .expect("store lock")
            .record_deletion(&ws, &ch_secret, &ts, None, None)
            .expect("record deletion");

        // 1. BEFORE re-indexing: stale semantic FileTranscript + Message docs must NOT leak.
        for raw_q in ["quantum lighthouse", "quantum lighthouse -in:#secret"] {
            let q = SearchQuery::parse(raw_q);
            for mode in [
                SearchMode::Keyword,
                SearchMode::Semantic,
                SearchMode::Hybrid,
            ] {
                let res = hybrid_search_stores(
                    &targets,
                    &index,
                    &emb,
                    &q,
                    mode,
                    SearchSort::Relevant,
                    10,
                )
                .expect("post-delete pre-reindex search");
                assert!(
                    res.hits.is_empty(),
                    "deleted carrier transcript leaked BEFORE re-index for {raw_q:?} in {mode:?}: {:?}",
                    res.hits
                );
            }
        }

        // 2. AFTER re-indexing: deleted-only FileTranscript is pruned and stays invisible.
        {
            let guard = shared_store.lock().expect("store lock");
            index_store_documents(&guard, &mut index, &emb, None, |_| {}).expect("reindex");
        }
        for raw_q in ["quantum lighthouse", "quantum lighthouse -in:#secret"] {
            let q = SearchQuery::parse(raw_q);
            for mode in [
                SearchMode::Keyword,
                SearchMode::Semantic,
                SearchMode::Hybrid,
            ] {
                let res = hybrid_search_stores(
                    &targets,
                    &index,
                    &emb,
                    &q,
                    mode,
                    SearchSort::Relevant,
                    10,
                )
                .expect("post-reindex search");
                assert!(
                    res.hits.is_empty(),
                    "deleted carrier transcript leaked AFTER re-index for {raw_q:?} in {mode:?}: {:?}",
                    res.hits
                );
            }
        }
    }

    #[test]
    fn semantic_file_transcript_hit_preserves_carrier_author_text_and_file_id() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_GEN");
        seed_ws(&mut store, "T1", "Acme", "C_GEN", "general", "U1", "Alice");

        let ts = Ts::from("1718452800.000100");
        let carrier = Message {
            ts: ts.clone(),
            user: Some(UserId::from("U1")),
            text: "Here is my architecture walkthrough clip".into(),
            files: vec![File {
                id: FileId::from("F_WALKTHROUGH"),
                name: Some("walkthrough.mp4".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .upsert_messages(&ws, &ch, &[carrier])
            .expect("upsert carrier");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_WALKTHROUGH"),
                "whisper",
                "aurora monolith shard rebalancing protocol",
            )
            .expect("upsert transcript");

        let mut index = SemanticIndex::open_in_memory().expect("in-memory semantic index");
        let emb = HashProjectionEmbedder::new(64);
        index_store_documents(&store, &mut index, &emb, None, |_| {}).expect("index");

        let shared_store = Arc::new(Mutex::new(store));
        let targets = vec![WorkspaceSearchTarget {
            workspace: ws,
            workspace_name: Some("Acme".into()),
            store: shared_store,
        }];

        // Query matches the spoken transcript verbatim so `FileTranscript` scores higher than
        // `Message` (whose indexed text also includes message body + filename).
        let res = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse("aurora monolith shard rebalancing protocol"),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("semantic transcript search");
        assert_eq!(res.hits.len(), 1, "carrier and transcript must deduplicate");
        let hit = &res.hits[0];
        assert_eq!(
            hit.user_name.as_deref(),
            Some("Alice"),
            "carrier author must be preserved instead of synthetic transcript source"
        );
        assert_eq!(hit.message.text, "Here is my architecture walkthrough clip");
        assert_eq!(
            hit.transcript_file_id.as_ref().map(FileId::as_str),
            Some("F_WALKTHROUGH")
        );
        assert!(hit.transcript_excerpt.is_some());

        // Channel and user filters must also work on carrier-backed FileTranscript hits.
        let scoped = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse(
                "aurora monolith shard rebalancing protocol in:#general from:Alice",
            ),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("scoped semantic transcript search");
        assert_eq!(scoped.hits.len(), 1);
        assert_eq!(scoped.hits[0].user_name.as_deref(), Some("Alice"));
    }

    #[test]
    fn semantic_date_filters_on_file_transcript_check_carrier_message_ts_not_transcription_time() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_GEN");
        seed_ws(&mut store, "T1", "Acme", "C_GEN", "general", "U1", "Alice");

        // 2024-06-15 clip transcribed now (2026+).
        let ts_2024 = Ts::from("1718452800.000100");
        let clip_2024 = Message {
            ts: ts_2024.clone(),
            user: Some(UserId::from("U1")),
            text: "recorded deployment walkthrough".into(),
            files: vec![File {
                id: FileId::from("F_2024_CLIP"),
                ..Default::default()
            }],
            ..Default::default()
        };
        store
            .upsert_messages(&ws, &ch, &[clip_2024])
            .expect("upsert 2024 clip");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_2024_CLIP"),
                "whisper",
                "zephyr migration runbook verification",
            )
            .expect("upsert 2024 transcript");

        // Also seed an unattached transcript to test the fallback branch of `hydrate_one_hit`.
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_UNATTACHED_2024"),
                "whisper",
                "zephyr standalone runbook",
            )
            .expect("upsert unattached transcript");

        let mut index = SemanticIndex::open_in_memory().expect("in-memory semantic index");
        let emb = HashProjectionEmbedder::new(64);
        index_store_documents(&store, &mut index, &emb, None, |_| {}).expect("index");

        // Direct check of the unattached fallback with a 2024 `sem.ts` and 2026+ `tr.updated_at`.
        let meta = load_hydrate_meta(&store, &ws, Some("Acme"));
        let unattached_sem = SemanticHit {
            workspace: ws.clone(),
            kind: SemanticDocKind::FileTranscript,
            doc_id: "F_UNATTACHED_2024".into(),
            channel_id: String::new(),
            ts: ts_2024.as_str().to_owned(),
            score: 0.95,
        };
        assert!(
            hydrate_one_hit(
                &store,
                &unattached_sem,
                &meta,
                &SearchQuery::parse("zephyr before:2025-01-01")
            )
            .is_some(),
            "unattached transcript with 2024 sem.ts must match before:2025-01-01"
        );
        assert!(
            hydrate_one_hit(
                &store,
                &unattached_sem,
                &meta,
                &SearchQuery::parse("zephyr after:2025-01-01")
            )
            .is_none(),
            "unattached transcript with 2024 sem.ts must NOT match after:2025-01-01"
        );

        let shared_store = Arc::new(Mutex::new(store));
        let targets = vec![WorkspaceSearchTarget {
            workspace: ws,
            workspace_name: Some("Acme".into()),
            store: shared_store,
        }];

        for mode in [
            SearchMode::Semantic,
            SearchMode::Hybrid,
            SearchMode::Keyword,
        ] {
            let before = hybrid_search_stores(
                &targets,
                &index,
                &emb,
                &SearchQuery::parse("zephyr migration runbook verification before:2025-01-01"),
                mode,
                SearchSort::Relevant,
                10,
            )
            .expect("before:2025-01-01 search");
            assert!(
                before
                    .hits
                    .iter()
                    .any(|h| h.transcript_file_id.as_ref().map(FileId::as_str)
                        == Some("F_2024_CLIP")),
                "2024 clip must match before:2025-01-01 in mode={mode:?}"
            );

            let after = hybrid_search_stores(
                &targets,
                &index,
                &emb,
                &SearchQuery::parse("zephyr migration runbook verification after:2025-01-01"),
                mode,
                SearchSort::Relevant,
                10,
            )
            .expect("after:2025-01-01 search");
            assert!(
                !after
                    .hits
                    .iter()
                    .any(|h| h.transcript_file_id.as_ref().map(FileId::as_str)
                        == Some("F_2024_CLIP")),
                "2024 clip transcribed in 2026+ must NOT match after:2025-01-01 in mode={mode:?}"
            );
        }
    }

    #[test]
    fn semantic_excluded_terms_filter_snippet_canvas_file_name_attachment_and_transcript() {
        use slackless_types::Attachment;

        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T1");
        let ch = ChannelId::from("C_GEN");
        seed_ws(&mut store, "T1", "Acme", "C_GEN", "general", "U1", "Alice");

        let clean_ts = Ts::from("1718452800.000100");
        let snippet_ts = Ts::from("1718452800.000200");
        let canvas_ts = Ts::from("1718452800.000300");
        let fname_ts = Ts::from("1718452800.000400");
        let transcript_ts = Ts::from("1718452800.000500");
        let attachment_ts = Ts::from("1718452800.000600");

        let mut canvas_extra = serde_json::Map::new();
        canvas_extra.insert(
            "canvas_markdown".into(),
            serde_json::Value::String("Q4 confidential roadmap details".into()),
        );

        let msgs = vec![
            Message {
                ts: clean_ts.clone(),
                user: Some(UserId::from("U1")),
                text: "Q4 quarterly planning review summary".into(),
                ..Default::default()
            },
            Message {
                ts: snippet_ts,
                user: Some(UserId::from("U1")),
                text: "Q4 quarterly planning review".into(),
                files: vec![File {
                    id: FileId::from("F_SNIP"),
                    mode: Some(FileMode::Snippet),
                    preview: Some("internal confidential projections".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Message {
                ts: canvas_ts,
                user: Some(UserId::from("U1")),
                text: "Q4 quarterly planning review".into(),
                files: vec![File {
                    id: FileId::from("F_CANVAS"),
                    filetype: Some("quip".into()),
                    extra: canvas_extra,
                    ..Default::default()
                }],
                ..Default::default()
            },
            Message {
                ts: fname_ts,
                user: Some(UserId::from("U1")),
                text: "Q4 quarterly planning review".into(),
                files: vec![File {
                    id: FileId::from("F_NAME"),
                    name: Some("q4-confidential-budget.pdf".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Message {
                ts: transcript_ts,
                user: Some(UserId::from("U1")),
                text: "Q4 quarterly planning review".into(),
                files: vec![File {
                    id: FileId::from("F_TR_CONF"),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Message {
                ts: attachment_ts,
                user: Some(UserId::from("U1")),
                text: "Q4 quarterly planning review".into(),
                attachments: vec![Attachment {
                    text: Some("marked confidential by legal".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ];
        store.upsert_messages(&ws, &ch, &msgs).expect("upsert msgs");
        store
            .upsert_file_transcript(
                &ws,
                &FileId::from("F_TR_CONF"),
                "whisper",
                "Q4 spoken confidential numbers",
            )
            .expect("upsert transcript");

        let mut index = SemanticIndex::open_in_memory().expect("in-memory semantic index");
        let emb = HashProjectionEmbedder::new(64);
        index_store_documents(&store, &mut index, &emb, None, |_| {}).expect("index");

        let shared_store = Arc::new(Mutex::new(store));
        let targets = vec![WorkspaceSearchTarget {
            workspace: ws,
            workspace_name: Some("Acme".into()),
            store: shared_store,
        }];

        let res = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse("Q4 quarterly planning review -confidential"),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("semantic exclusion search");
        let returned_ts: Vec<&str> = res.hits.iter().map(|h| h.message.ts.as_str()).collect();
        assert_eq!(
            returned_ts,
            vec![clean_ts.as_str()],
            "-confidential must exclude hits where confidential appears only in snippet, canvas, file name, attachment, or transcript"
        );
    }

    #[test]
    fn filtered_semantic_and_hybrid_search_do_not_starve_behind_high_similarity_distractors() {
        let mut store = Store::open_in_memory().expect("in-memory store");
        let ws = TeamId::from("T_STARVE");
        let ch_noise = ChannelId::from("C_NOISE");
        let ch_small = ChannelId::from("C_SMALL");
        let u_bob = UserId::from("U_BOB");
        let u_alice = UserId::from("U_ALICE");

        seed_ws(
            &mut store, "T_STARVE", "Acme", "C_NOISE", "noise", "U_BOB", "bob",
        );
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ch_small.clone(),
                    name: Some("small".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .expect("upsert #small");
        store
            .upsert_user(
                &ws,
                &User {
                    id: u_alice.clone(),
                    name: "alice".into(),
                    profile: Profile {
                        display_name: Some("alice".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .expect("upsert @alice");

        // 60 exact-query distractors in #noise from @bob (dated 2024-01-10), strictly exceeding
        // the initial `candidate_limit` (40 for `limit = 10`).
        let distractors: Vec<Message> = (0..60)
            .map(|i| Message {
                ts: Ts::from(format!("17048448{i:02}.000000")),
                user: Some(u_bob.clone()),
                text: "incident failover checklist".into(),
                ..Default::default()
            })
            .collect();
        store
            .upsert_messages(&ws, &ch_noise, &distractors)
            .expect("upsert distractors");

        // 1 target message in #small from @alice (dated 2025-06-15) with slightly lower cosine
        // similarity than the 60 exact distractors, so global top-40 would starve it completely.
        let target_ts = Ts::from("1749945600.000000");
        store
            .upsert_message(
                &ws,
                &ch_small,
                &Message {
                    ts: target_ts.clone(),
                    user: Some(u_alice.clone()),
                    text: "incident failover checklist quarterly review notes".into(),
                    ..Default::default()
                },
            )
            .expect("upsert target");

        // Also seed 60 English huddle transcript distractors + 1 Swedish target segment to verify
        // progressive widening on huddle `lang` post-filtering.
        for i in 0..60_i64 {
            store
                .insert_huddle_transcript_segment(
                    &ws,
                    &NewHuddleTranscriptSegment {
                        channel: &ch_noise,
                        call_id: "R_NOISE",
                        thread_root_ts: None,
                        speaker_id: Some(&u_bob),
                        lang: Some("en-US"),
                        source: "parakeet-v3",
                        text: "incident failover checklist",
                        at_ms: 1_704_844_800_000 + i * 1_000,
                    },
                )
                .expect("insert en huddle distractor");
        }
        store
            .insert_huddle_transcript_segment(
                &ws,
                &NewHuddleTranscriptSegment {
                    channel: &ch_small,
                    call_id: "R_SV_TARGET",
                    thread_root_ts: None,
                    speaker_id: Some(&u_alice),
                    lang: Some("sv-SE"),
                    source: "parakeet-v3",
                    text: "incident failover checklist svenska anteckningar",
                    at_ms: 1_749_945_600_000,
                },
            )
            .expect("insert sv huddle target");

        let emb = HashProjectionEmbedder::new(64);
        let mut index = SemanticIndex::open_in_memory().expect("in-memory index");
        index_store_documents(&store, &mut index, &emb, None, |_| {}).expect("index docs");

        let targets = vec![WorkspaceSearchTarget {
            workspace: ws,
            workspace_name: Some("Acme".into()),
            store: Arc::new(Mutex::new(store)),
        }];

        // Sanity check: unfiltered top-10 is 100% #noise / @bob distractors.
        let unfiltered = hybrid_search_stores(
            &targets,
            &index,
            &emb,
            &SearchQuery::parse("incident failover checklist"),
            SearchMode::Semantic,
            SearchSort::Relevant,
            10,
        )
        .expect("unfiltered semantic search");
        assert_eq!(unfiltered.hits.len(), 10);
        assert!(
            unfiltered.hits.iter().all(|h| h.channel == ch_noise),
            "distractors must dominate unfiltered top-10 to make this test meaningful"
        );

        // SQL-pushed filters (`in:#small`, `-in:#noise`, `after:2025-01-01`) AND progressive-widen
        // post-filters (`from:@alice`, `-from:@bob`) must ALL return the single target hit!
        for raw_q in [
            "incident failover checklist in:#small",
            "incident failover checklist -in:#noise",
            "incident failover checklist after:2025-01-01",
            "incident failover checklist from:@alice",
            "incident failover checklist -from:@bob",
        ] {
            for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
                let res = hybrid_search_stores(
                    &targets,
                    &index,
                    &emb,
                    &SearchQuery::parse(raw_q),
                    mode,
                    SearchSort::Relevant,
                    10,
                )
                .expect("filtered search");
                assert_eq!(
                    res.hits.len(),
                    1,
                    "query={raw_q:?} mode={mode:?} starved instead of returning target"
                );
                assert_eq!(res.hits[0].channel, ch_small, "query={raw_q:?}");
                assert_eq!(res.hits[0].message.ts, target_ts, "query={raw_q:?}");
            }
        }

        // Huddle transcript `lang` post-filter must also widen past the 60 English distractors.
        for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
            let sv_hits = hybrid_search_huddle_transcripts_across_stores(
                &targets,
                &index,
                &emb,
                "incident failover checklist",
                Some("sv"),
                mode,
                10,
            )
            .expect("huddle sv search");
            assert_eq!(
                sv_hits.len(),
                1,
                "huddle lang=sv mode={mode:?} starved behind 60 English distractors"
            );
            assert_eq!(sv_hits[0].segment.call_id, "R_SV_TARGET");
        }
    }
}
