//! Local FTS5 search execution, remote Slack query formatting, fixture archive seeding,
//! and client-side channel / people / DM matching.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gpui_kit::gpui::Context;
use slackless_core::SharedStore;
use slackless_core::api::SearchSort as ApiSearchSort;
use slackless_core::embeddings::{
    Embedder, EmbeddingModel, OnnxEmbedder, cached_onnx_embedder, detect_embedding_model_setup,
    unload_cached_embedder,
};
use slackless_core::search::{
    WorkspaceSearchTarget, discover_local_archives, search_across_stores, search_disk_archives,
    search_huddle_transcripts_across_stores, search_huddle_transcripts_in_disk_archives,
};
use slackless_core::semantic_index::{
    IndexPacing, hybrid_search_disk_archives, hybrid_search_huddle_transcripts_across_stores,
    hybrid_search_huddle_transcripts_in_disk_archives, hybrid_search_stores,
    index_disk_archives_paced, index_store_documents_paced, open_default_semantic_index,
    open_existing_semantic_index,
};
use slackless_core::store::{SearchFilters, SearchMode, SearchQuery, SearchSort, Store};
use slackless_core::types::{ChannelId, Conversation, ConversationKind, TeamId, User};

use super::state::{RESULT_LIMIT, SearchEvent, SearchScope, SearchSource, SearchTab, SearchView};
use crate::fixtures::Fixtures;

/// Load (or reuse) the default local ONNX embedder. Stays 0 MB idle until first semantic use and
/// is unloaded automatically after 5 minutes without semantic activity
/// ([`slackless_core::embeddings::EMBEDDER_IDLE_TTL`]).
pub(crate) fn load_or_get_onnx_embedder() -> Result<Arc<OnnxEmbedder>, String> {
    cached_onnx_embedder(EmbeddingModel::default())
}

/// Release the cached ONNX embedder (called when the user deletes the local embedding model).
pub(crate) fn clear_cached_onnx_embedder() {
    unload_cached_embedder();
}

static SEMANTIC_DOWNLOAD_BUSY: AtomicBool = AtomicBool::new(false);
static SEMANTIC_INDEX_BUSY: AtomicBool = AtomicBool::new(false);

/// RAII guard preventing concurrent model downloads or concurrent semantic index rebuilds across
/// Search, Preferences, and the Archive & Storage dialog.
pub(crate) struct SemanticTaskGuard(&'static AtomicBool);

impl Drop for SemanticTaskGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub(crate) fn semantic_download_in_flight() -> bool {
    SEMANTIC_DOWNLOAD_BUSY.load(Ordering::Acquire)
}

pub(crate) fn semantic_index_in_flight() -> bool {
    SEMANTIC_INDEX_BUSY.load(Ordering::Acquire)
}

pub(crate) fn try_begin_semantic_download() -> Option<SemanticTaskGuard> {
    SEMANTIC_DOWNLOAD_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| SemanticTaskGuard(&SEMANTIC_DOWNLOAD_BUSY))
}

pub(crate) fn try_begin_semantic_index() -> Option<SemanticTaskGuard> {
    SEMANTIC_INDEX_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| SemanticTaskGuard(&SEMANTIC_INDEX_BUSY))
}

enum ResolvedSemanticIndex {
    Shared(Arc<Mutex<slackless_core::store::SemanticIndex>>),
    Owned(slackless_core::store::SemanticIndex),
}

struct ResolvedSemanticBackend {
    embedder: Arc<dyn Embedder>,
    index: ResolvedSemanticIndex,
}

impl ResolvedSemanticBackend {
    fn with_index<T>(&self, f: impl FnOnce(&slackless_core::store::SemanticIndex) -> T) -> T {
        match &self.index {
            ResolvedSemanticIndex::Shared(shared) => {
                let guard = shared.lock().unwrap_or_else(PoisonError::into_inner);
                f(&guard)
            }
            ResolvedSemanticIndex::Owned(owned) => f(owned),
        }
    }
}

impl SearchView {
    /// Search messages for `query` (local FTS5 instant by default).
    pub fn run(&mut self, query: String, cx: &mut Context<Self>) {
        self.run_with_filters(query, SearchFilters::default(), cx);
    }

    /// Search for `query` with the search menu's filter chips layered over Slack modifiers.
    pub fn run_with_filters(
        &mut self,
        query: String,
        filters: SearchFilters,
        cx: &mut Context<Self>,
    ) {
        self.query = query.trim().to_owned();
        self.filters = filters;
        self.rebuild_tab_caches();
        self.tab = SearchTab::Messages;
        self.source = if self.remote_auto && !self.fixtures.sample {
            SearchSource::Remote
        } else {
            SearchSource::Local
        };
        self.clear_remote();
        self.run_local(cx);
        if self.source == SearchSource::Remote && self.has_active_query() {
            self.request_remote_messages(1, cx);
        }
        cx.notify();
    }

    /// Re-run the active local FTS5 search (for example after a file transcript finishes indexing).
    pub fn refresh_local(&mut self, cx: &mut Context<Self>) {
        if self.has_active_query() {
            self.run_local(cx);
            cx.notify();
        }
    }

    /// Human-readable label for the active search: raw query text when non-empty, or the
    /// formatted filter-chip summary when searching by structured filters alone.
    pub(super) fn display_query(&self) -> String {
        let trimmed = self.query.trim();
        if !trimmed.is_empty() {
            trimmed.to_owned()
        } else {
            self.remote_query_string()
        }
    }

    /// Free-text search terms with Slack modifiers (`in:`, `from:`, `has:`, etc.) stripped.
    pub(super) fn free_text_query(&self) -> String {
        SearchQuery::parse(&self.query).terms.join(" ")
    }

    /// Recompute cached client-side tab matches (Channels / People / DMs) and parsed free-text
    /// terms once per query or fixture update instead of on every `render()` frame.
    pub(super) fn rebuild_tab_caches(&mut self) {
        let parsed = SearchQuery::parse(&self.query);
        self.cached_free_terms = parsed
            .terms
            .iter()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        self.cached_channels = self.matching_channels().into_iter().cloned().collect();
        self.cached_people = self.matching_people().into_iter().cloned().collect();
        self.cached_dms = self.matching_dms().into_iter().cloned().collect();
        self.cached_query = self.query.clone();
        self.cached_fixtures = Arc::clone(&self.fixtures);
    }

    /// Refresh tab caches only if `query` or `fixtures` changed outside the public setters.
    pub(super) fn ensure_tab_caches(&mut self) {
        if self.cached_query != self.query || !Arc::ptr_eq(&self.cached_fixtures, &self.fixtures) {
            self.rebuild_tab_caches();
        }
    }

    /// Whether either free-text query or structured filter chips are active.
    pub(super) fn has_active_query(&self) -> bool {
        !self.query.trim().is_empty()
            || !self.filters.in_channels.is_empty()
            || !self.filters.exclude_channels.is_empty()
            || !self.filters.from_users.is_empty()
            || !self.filters.exclude_users.is_empty()
            || !self.filters.has.is_empty()
            || self.filters.includes_user.is_some()
            || self.filters.before.is_some()
            || self.filters.after.is_some()
            || self.filters.threads_only
    }

    pub(super) fn run_local(&mut self, cx: &mut Context<Self>) {
        self.local_gen = self.local_gen.wrapping_add(1);
        let generation = self.local_gen;
        self.local_results.clear();
        self.transcript_results.clear();
        self.local_error = None;
        self.local_loading = false;
        if !self.has_active_query() {
            return;
        }
        let mut parsed = SearchQuery::parse(&self.query);
        parsed
            .filters
            .in_channels
            .extend(self.filters.in_channels.iter().cloned());
        parsed
            .filters
            .exclude_channels
            .extend(self.filters.exclude_channels.iter().cloned());
        if parsed.filters.in_channels.is_empty() {
            parsed
                .filters
                .exclude_channels
                .extend(self.excluded_channels.iter().cloned());
        }
        parsed
            .filters
            .from_users
            .extend(self.filters.from_users.iter().cloned());
        parsed
            .filters
            .exclude_users
            .extend(self.filters.exclude_users.iter().cloned());
        parsed.filters.has.extend(self.filters.has.iter().copied());
        if parsed.filters.includes_user.is_none() {
            parsed.filters.includes_user = self.filters.includes_user.clone();
        }
        if parsed.filters.before.is_none() {
            parsed.filters.before = self.filters.before;
        }
        if parsed.filters.after.is_none() {
            parsed.filters.after = self.filters.after;
        }
        parsed.filters.threads_only |= self.filters.threads_only;
        parsed.filters.include_deleted |= self.filters.include_deleted || self.include_deleted;
        let workspace = self.workspace.clone();
        let workspace_name = self
            .fixtures
            .workspace_by_id(&workspace)
            .map(|t| t.name.clone())
            .filter(|n| !n.trim().is_empty());
        let scope = self.scope;
        let is_sample = self.fixtures.sample;
        let targets: Vec<WorkspaceSearchTarget> = match scope {
            SearchScope::CurrentWorkspace => self
                .archive
                .clone()
                .map(|store| WorkspaceSearchTarget {
                    workspace: workspace.clone(),
                    workspace_name,
                    store,
                })
                .into_iter()
                .collect(),
            SearchScope::AllWorkspaces => {
                if !self.workspace_sources.is_empty() {
                    self.workspace_sources
                        .iter()
                        .map(|src| WorkspaceSearchTarget {
                            workspace: src.team_id.clone(),
                            workspace_name: (!src.name.trim().is_empty()).then(|| src.name.clone()),
                            store: src.store.clone(),
                        })
                        .collect()
                } else {
                    self.archive
                        .clone()
                        .map(|store| WorkspaceSearchTarget {
                            workspace: workspace.clone(),
                            workspace_name,
                            store,
                        })
                        .into_iter()
                        .collect()
                }
            }
        };
        if targets.is_empty() && (scope == SearchScope::CurrentWorkspace || is_sample) {
            return;
        }
        self.local_loading = true;
        let sort = self.sort;
        let mode = self.mode;
        let transcript_query = parsed.terms.join(" ");
        let embedder_override = self.semantic_embedder_override.clone();
        let index_override = self.semantic_index_override.clone();
        cx.spawn(async move |this, cx| {
            let (found, transcripts, model_missing, index_empty) = cx
                .background_executor()
                .spawn(async move {
                    let mut model_missing = false;
                    let mut index_empty = false;

                    // Resolve semantic backend when Hybrid or Semantic mode is active.
                    let semantic_backend: Option<ResolvedSemanticBackend> = if mode
                        .uses_embeddings()
                    {
                        if let (Some(emb), Some(idx)) = (embedder_override, index_override) {
                            let is_empty = idx
                                .lock()
                                .ok()
                                .and_then(|g| g.stats().ok())
                                .is_some_and(|st| st.total_docs == 0);
                            index_empty = is_empty;
                            Some(ResolvedSemanticBackend {
                                embedder: emb,
                                index: ResolvedSemanticIndex::Shared(idx),
                            })
                        } else {
                            let setup = detect_embedding_model_setup(EmbeddingModel::default());
                            if !setup.model_ready {
                                model_missing = true;
                                None
                            } else {
                                match open_existing_semantic_index() {
                                    Ok(Some(idx)) => {
                                        let empty =
                                            idx.stats().map(|s| s.total_docs == 0).unwrap_or(true);
                                        if empty {
                                            index_empty = true;
                                            None
                                        } else {
                                            match load_or_get_onnx_embedder() {
                                                Ok(emb) => Some(ResolvedSemanticBackend {
                                                    embedder: emb as Arc<dyn Embedder>,
                                                    index: ResolvedSemanticIndex::Owned(idx),
                                                }),
                                                Err(_) => {
                                                    model_missing = true;
                                                    None
                                                }
                                            }
                                        }
                                    }
                                    Ok(None) | Err(_) => {
                                        index_empty = true;
                                        None
                                    }
                                }
                            }
                        }
                    } else {
                        None
                    };

                    // Effective search execution: full semantic/hybrid when ready, else instant
                    // FTS5 fallback for Keyword/Hybrid (and empty hits for pure Semantic when missing).
                    if mode == SearchMode::Semantic && semantic_backend.is_none() {
                        return (Ok(Vec::new()), Vec::new(), model_missing, index_empty);
                    }

                    let (mut msgs_res, mut trs) = if let Some(ref backend) = semantic_backend {
                        backend.with_index(|idx| {
                            let m = hybrid_search_stores(
                                &targets,
                                idx,
                                backend.embedder.as_ref(),
                                &parsed,
                                mode,
                                sort,
                                RESULT_LIMIT,
                            )
                            .map(|r| r.hits);
                            let t = hybrid_search_huddle_transcripts_across_stores(
                                &targets,
                                idx,
                                backend.embedder.as_ref(),
                                &transcript_query,
                                None,
                                mode,
                                RESULT_LIMIT,
                            )
                            .unwrap_or_default();
                            (m, t)
                        })
                    } else {
                        let m = search_across_stores(&targets, &parsed, sort, RESULT_LIMIT)
                            .map(|r| r.hits)
                            .map_err(|e| e.to_string());
                        let t = search_huddle_transcripts_across_stores(
                            &targets,
                            &transcript_query,
                            None,
                            RESULT_LIMIT,
                        );
                        (m, t)
                    };

                    // In live cross-workspace search, also pick up any additional stored `.sqlite`
                    // archives on disk that are not currently mounted as active/parked bridges.
                    if scope == SearchScope::AllWorkspaces && !is_sample {
                        let mounted: HashSet<_> =
                            targets.iter().map(|t| t.workspace.clone()).collect();
                        let extra: Vec<_> = discover_local_archives()
                            .into_iter()
                            .filter(|(ws, _)| !mounted.contains(ws))
                            .collect();
                        if !extra.is_empty() {
                            let (disk_msgs, disk_trs) = if let Some(ref backend) = semantic_backend
                            {
                                backend.with_index(|idx| {
                                    let dm = hybrid_search_disk_archives(
                                        &extra,
                                        idx,
                                        backend.embedder.as_ref(),
                                        &parsed,
                                        mode,
                                        sort,
                                        RESULT_LIMIT,
                                    )
                                    .ok()
                                    .map(|r| r.hits);
                                    let dt = hybrid_search_huddle_transcripts_in_disk_archives(
                                        &extra,
                                        idx,
                                        backend.embedder.as_ref(),
                                        &transcript_query,
                                        None,
                                        mode,
                                        RESULT_LIMIT,
                                    )
                                    .unwrap_or_default();
                                    (dm, dt)
                                })
                            } else {
                                (
                                    search_disk_archives(&extra, &parsed, sort, RESULT_LIMIT)
                                        .ok()
                                        .map(|r| r.hits),
                                    search_huddle_transcripts_in_disk_archives(
                                        &extra,
                                        &transcript_query,
                                        None,
                                        RESULT_LIMIT,
                                    ),
                                )
                            };

                            if let Ok(ref mut hits) = msgs_res
                                && let Some(extra_hits) = disk_msgs
                            {
                                hits.extend(extra_hits);
                                if sort == SearchSort::Relevant {
                                    hits.sort_by(|a, b| {
                                        let ra = a.rank.unwrap_or(f64::INFINITY);
                                        let rb = b.rank.unwrap_or(f64::INFINITY);
                                        ra.total_cmp(&rb)
                                            .then_with(|| b.message.ts.cmp(&a.message.ts))
                                    });
                                } else {
                                    hits.sort_by(|a, b| b.message.ts.cmp(&a.message.ts));
                                }
                                hits.truncate(RESULT_LIMIT);
                            }
                            if !disk_trs.is_empty() {
                                trs.extend(disk_trs);
                                trs.sort_by(|a, b| {
                                    b.segment
                                        .at_ms
                                        .cmp(&a.segment.at_ms)
                                        .then_with(|| b.segment.id.cmp(&a.segment.id))
                                });
                                trs.truncate(RESULT_LIMIT);
                            }
                        }
                    }
                    (msgs_res, trs, model_missing, index_empty)
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.local_gen != generation {
                    return;
                }
                view.local_loading = false;
                view.semantic_model_missing = model_missing;
                view.semantic_index_empty = index_empty;
                view.transcript_results = transcripts;
                match found {
                    Ok(results) => view.local_results = results,
                    Err(e) => view.local_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Incrementally index mounted stores and local disk archives into `semantic_index.sqlite`
    /// in the background, then re-run the active search query.
    pub(super) fn start_semantic_indexing(&mut self, cx: &mut Context<Self>) {
        if self.semantic_indexing {
            return;
        }
        let Some(task_guard) = try_begin_semantic_index() else {
            self.semantic_status_note = Some("Semantic indexing is already running…".to_owned());
            cx.notify();
            return;
        };
        self.semantic_indexing = true;
        self.semantic_status_note = Some("Indexing local archive for semantic search…".to_owned());
        cx.notify();

        let mounted_targets: Vec<(TeamId, SharedStore)> = if self.workspace_sources.is_empty() {
            self.archive
                .clone()
                .map(|s| vec![(self.workspace.clone(), s)])
                .unwrap_or_default()
        } else {
            self.workspace_sources
                .iter()
                .map(|src| (src.team_id.clone(), src.store.clone()))
                .collect()
        };
        let is_sample = self.fixtures.sample;
        let embedder_override = self.semantic_embedder_override.clone();
        let index_override = self.semantic_index_override.clone();

        cx.spawn(async move |this, cx| {
            let outcome: Result<String, String> = cx
                .background_executor()
                .spawn(async move {
                    let _guard = task_guard;
                    let embedder: Arc<dyn Embedder> = match embedder_override {
                        Some(emb) => emb,
                        None => load_or_get_onnx_embedder()? as Arc<dyn Embedder>,
                    };
                    let archives = if is_sample {
                        Vec::new()
                    } else {
                        discover_local_archives()
                    };
                    let (embedded_total, skipped_total) = match index_override {
                        Some(shared_idx) => {
                            let mut idx = shared_idx.lock().unwrap_or_else(PoisonError::into_inner);
                            index_semantic_workspaces(
                                &mounted_targets,
                                &archives,
                                &mut idx,
                                embedder.as_ref(),
                            )?
                        }
                        None => {
                            let mut idx = open_default_semantic_index()?;
                            index_semantic_workspaces(
                                &mounted_targets,
                                &archives,
                                &mut idx,
                                embedder.as_ref(),
                            )?
                        }
                    };
                    Ok(format!(
                        "Semantic index ready ({embedded_total} embedded, {skipped_total} unchanged)."
                    ))
                })
                .await;

            let _ = this.update(cx, |view, cx| {
                view.semantic_indexing = false;
                match outcome {
                    Ok(note) => {
                        view.semantic_index_empty = false;
                        view.semantic_status_note = Some(note);
                        if view.has_active_query() {
                            view.run_local(cx);
                        }
                    }
                    Err(err) => {
                        view.semantic_status_note = Some(format!("Indexing failed: {err}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn api_sort(&self) -> ApiSearchSort {
        match self.sort {
            SearchSort::Recent => ApiSearchSort::Timestamp,
            SearchSort::Relevant => ApiSearchSort::Score,
        }
    }

    /// Build the remote query string, appending any active filter-chip modifiers and default
    /// excluded channels (when no positive `in:` channel filter is active).
    pub(super) fn remote_query_string(&self) -> String {
        let is_slack_user_id = |s: &str| {
            s.len() >= 2
                && matches!(s.as_bytes().first(), Some(b'U' | b'W'))
                && s.bytes()
                    .skip(1)
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && s.bytes().skip(1).any(|b| b.is_ascii_digit())
        };
        let parsed = SearchQuery::parse(&self.query);
        let mut out = rewrite_remote_query(&self.fixtures, &self.query);
        let mut push_tok = |tok: String| {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&tok);
        };
        let mut seen_excluded: HashSet<String> = HashSet::new();
        for ch in &parsed.filters.exclude_channels {
            let modifier = if ch.starts_with("<@") && ch.ends_with('>') {
                format!("-in:{ch}")
            } else {
                remote_in_modifier(&self.fixtures, "-in:", ch)
            };
            seen_excluded.insert(modifier.to_ascii_lowercase());
        }
        for ch in &self.filters.in_channels {
            push_tok(remote_in_modifier(&self.fixtures, "in:", ch));
        }
        for ch in &self.filters.exclude_channels {
            let modifier = remote_in_modifier(&self.fixtures, "-in:", ch);
            seen_excluded.insert(modifier.to_ascii_lowercase());
            push_tok(modifier);
        }
        if self.has_active_query()
            && parsed.filters.in_channels.is_empty()
            && self.filters.in_channels.is_empty()
        {
            for ch in &self.excluded_channels {
                let normalized = normalize_excluded_channel(&self.fixtures, ch);
                if normalized.is_empty() {
                    continue;
                }
                let modifier = remote_in_modifier(&self.fixtures, "-in:", &normalized);
                if seen_excluded.insert(modifier.to_ascii_lowercase()) {
                    push_tok(modifier);
                }
            }
        }
        for u in &self.filters.from_users {
            if is_slack_user_id(u) {
                push_tok(format!("from:<@{u}>"));
            } else {
                push_tok(format!("from:@{u}"));
            }
        }
        for u in &self.filters.exclude_users {
            if is_slack_user_id(u) {
                push_tok(format!("-from:<@{u}>"));
            } else {
                push_tok(format!("-from:@{u}"));
            }
        }
        if let Some(u) = &self.filters.includes_user {
            if is_slack_user_id(u) {
                push_tok(format!("with:<@{u}>"));
            } else {
                push_tok(format!("with:@{u}"));
            }
        }
        for has in &self.filters.has {
            let label = match has {
                slackless_core::store::Has::Link => "has:link",
                slackless_core::store::Has::File => "has:file",
                slackless_core::store::Has::Reaction => "has:reaction",
                slackless_core::store::Has::Pin => "has:pin",
            };
            push_tok(label.to_owned());
        }
        if let Some(date) = self.filters.after {
            push_tok(format!(
                "after:{:04}-{:02}-{:02}",
                date.year, date.month, date.day
            ));
        }
        if let Some(date) = self.filters.before {
            push_tok(format!(
                "before:{:04}-{:02}-{:02}",
                date.year, date.month, date.day
            ));
        }
        if self.filters.threads_only {
            push_tok("is:thread".to_owned());
        }
        out
    }

    pub(super) fn request_remote_messages(&mut self, page: usize, cx: &mut Context<Self>) {
        if self.fixtures.sample || !self.has_active_query() {
            return;
        }
        let query = self.remote_query_string();
        if query.is_empty() {
            return;
        }
        self.remote_messages_loading = true;
        self.remote_messages_error = None;
        cx.emit(SearchEvent::RemoteMessages {
            query,
            sort: self.api_sort(),
            page,
        });
        cx.notify();
    }

    pub(super) fn request_remote_files(&mut self, page: usize, cx: &mut Context<Self>) {
        if self.fixtures.sample || !self.has_active_query() {
            return;
        }
        let query = self.remote_query_string();
        if query.is_empty() {
            return;
        }
        self.remote_files_loading = true;
        self.remote_files_error = None;
        cx.emit(SearchEvent::RemoteFiles {
            query,
            sort: self.api_sort(),
            page,
        });
        cx.notify();
    }

    pub(super) fn matching_channels(&self) -> Vec<&Conversation> {
        let needle = self.free_text_query().to_lowercase();
        let mut seen = std::collections::HashSet::new();
        self.fixtures
            .channels
            .iter()
            .chain(&self.fixtures.directory)
            .filter(|c| {
                matches!(
                    c.kind(),
                    ConversationKind::PublicChannel | ConversationKind::PrivateChannel
                )
            })
            .filter(|c| seen.insert(c.id.clone()))
            .filter(|c| {
                if needle.is_empty() {
                    return true;
                }
                let name = c.name.as_deref().unwrap_or("").to_lowercase();
                let topic = c
                    .topic
                    .as_ref()
                    .map(|t| t.value.to_lowercase())
                    .unwrap_or_default();
                let purpose = c
                    .purpose
                    .as_ref()
                    .map(|p| p.value.to_lowercase())
                    .unwrap_or_default();
                name.contains(&needle) || topic.contains(&needle) || purpose.contains(&needle)
            })
            .take(RESULT_LIMIT)
            .collect()
    }

    pub(super) fn matching_people(&self) -> Vec<&User> {
        let needle = self.free_text_query().to_lowercase();
        self.fixtures
            .people()
            .filter(|u| !u.deleted && !u.is_bot && u.id.as_str() != "USLACKBOT")
            .filter(|u| {
                if needle.is_empty() {
                    return true;
                }
                let name = self.fixtures.name_of(u).to_lowercase();
                let handle = u.name.to_lowercase();
                let title = u.profile.title.as_deref().unwrap_or("").to_lowercase();
                let email = u.profile.email.as_deref().unwrap_or("").to_lowercase();
                name.contains(&needle)
                    || handle.contains(&needle)
                    || title.contains(&needle)
                    || email.contains(&needle)
            })
            .take(RESULT_LIMIT)
            .collect()
    }

    pub(super) fn matching_dms(&self) -> Vec<&Conversation> {
        let needle = self.free_text_query().to_lowercase();
        self.fixtures
            .dms
            .iter()
            .filter(|c| {
                if needle.is_empty() {
                    return true;
                }
                self.fixtures
                    .conversation_label(c)
                    .to_lowercase()
                    .contains(&needle)
            })
            .take(RESULT_LIMIT)
            .collect()
    }
}

/// Index the `mounted` workspaces and every local archive file in `archives` into `index`,
/// returning the `(embedded, unchanged)` document counts.
///
/// Archive files are read through private read-only connections opened for this run: indexing
/// a large archive takes minutes, and a mounted workspace's store is the shared read handle the
/// UI thread locks for channel history. Only mounted stores without a file (sample/fixture
/// stores) are read through their shared handle.
pub(super) fn index_semantic_workspaces(
    mounted: &[(TeamId, SharedStore)],
    archives: &[(TeamId, PathBuf)],
    index: &mut slackless_core::store::SemanticIndex,
    embedder: &dyn Embedder,
) -> Result<(usize, usize), String> {
    let mut embedded = 0usize;
    let mut skipped = 0usize;
    let mut seen = HashSet::new();
    for (ws, shared) in mounted {
        if archives.iter().any(|(archived, _)| archived == ws) || !seen.insert(ws) {
            continue;
        }
        let store = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let report = index_store_documents_paced(
            &store,
            index,
            embedder,
            Some(ws),
            IndexPacing::BACKGROUND,
            |_| {},
        )?;
        embedded += report.embedded;
        skipped += report.skipped_unchanged;
    }
    let report =
        index_disk_archives_paced(archives, index, embedder, IndexPacing::BACKGROUND, |_| {})?;
    Ok((
        embedded + report.embedded,
        skipped + report.skipped_unchanged,
    ))
}

/// Fixture mode's archive: an in-memory store holding the first fixture workspace (users,
/// conversations, history and thread replies), searched exactly like a synced archive.
pub fn fixture_archive(fixtures: &Fixtures) -> Option<SharedStore> {
    let workspace = fixtures.own_team_id()?.clone();
    fixture_archive_for(fixtures, &workspace)
}

/// Fixture mode's archive seeded explicitly under `workspace` (used for workspace index > 0 and
/// cross-workspace sample search so each workspace's messages live under its own `TeamId`).
pub fn fixture_archive_for(fixtures: &Fixtures, workspace: &TeamId) -> Option<SharedStore> {
    let seed = || -> slackless_core::store::Result<Store> {
        let mut store = Store::open_in_memory()?;
        if let Some(team) = fixtures.workspace_by_id(workspace) {
            store.upsert_team(workspace, team)?;
        }
        for user in fixtures.people() {
            store.upsert_user(workspace, user)?;
        }
        for conversation in fixtures
            .channels
            .iter()
            .chain(&fixtures.dms)
            .chain(&fixtures.directory)
        {
            store.upsert_conversation(workspace, conversation)?;
        }
        let replies = fixtures
            .threads
            .iter()
            .map(|((channel, _), replies)| (channel, replies));
        for (channel, history) in fixtures.messages.iter().chain(replies) {
            for message in history {
                store.upsert_message(workspace, channel, message)?;
            }
        }
        for (file_id, text) in fixtures.all_file_transcripts() {
            store.upsert_file_transcript(workspace, &file_id, "local", &text)?;
        }
        Ok(store)
    };
    match seed() {
        Ok(store) => Some(Arc::new(Mutex::new(store))),
        Err(e) => {
            tracing::warn!(error = %e, "could not build the fixture search archive");
            None
        }
    }
}

/// Find the first case-insensitive match for any search term in `query` inside `transcript` and
/// return a ~120-char word-boundary context snippet around it.
#[cfg(test)]
pub(crate) fn transcript_match_excerpt(transcript: &str, query: &str) -> Option<String> {
    let parsed = SearchQuery::parse(query);
    let terms: Vec<String> = parsed
        .terms
        .into_iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    transcript_match_excerpt_for_terms(transcript, &terms)
}

/// Variant of [`transcript_match_excerpt`] that reuses pre-parsed, lowercased free-text terms so
/// `render()` does not re-parse the query for every attached file on every frame.
pub(super) fn transcript_match_excerpt_for_terms(
    transcript: &str,
    terms: &[String],
) -> Option<String> {
    const WINDOW_CHARS: usize = 120;
    const LEAD_CHARS: usize = 40;
    const WORD_SNAP_LIMIT: usize = 20;

    if terms.is_empty() {
        return None;
    }

    let collapsed = transcript.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }

    let chars: Vec<char> = collapsed.chars().collect();
    // Build a lowercase string paired with each lowercase char's source index in `chars` so
    // Unicode case-folding that expands a char never causes mid-character slicing panics.
    let mut lowered = String::with_capacity(collapsed.len());
    let mut byte_to_char_ix: Vec<usize> = Vec::with_capacity(collapsed.len());
    for (ci, ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lowered.push(lc);
            byte_to_char_ix.resize(lowered.len(), ci);
        }
    }

    let mut best: Option<(usize, usize)> = None;
    for term in terms {
        if let Some(byte_pos) = lowered.find(term.as_str()) {
            let end_byte = (byte_pos + term.len()).min(lowered.len());
            let start_char = byte_to_char_ix[byte_pos];
            let end_char = if end_byte == 0 {
                start_char
            } else {
                (byte_to_char_ix[end_byte - 1] + 1).min(chars.len())
            };
            if best.is_none_or(|(prev_start, _)| start_char < prev_start) {
                best = Some((start_char, end_char));
            }
        }
    }

    let (match_start, match_end) = best?;
    let total = chars.len();
    if total <= WINDOW_CHARS {
        return Some(collapsed);
    }

    let mut win_start = match_start.saturating_sub(LEAD_CHARS);
    let mut win_end = (win_start + WINDOW_CHARS).min(total);
    if win_end == total {
        win_start = total.saturating_sub(WINDOW_CHARS);
    }

    if win_start > 0 {
        let search_limit = (win_start + WORD_SNAP_LIMIT).min(match_start);
        if search_limit > win_start
            && let Some(offset) = chars[win_start..search_limit]
                .iter()
                .position(|c| *c == ' ')
        {
            win_start += offset + 1;
        }
    }
    if win_end < total {
        let search_floor = win_end.saturating_sub(WORD_SNAP_LIMIT).max(match_end);
        if search_floor < win_end
            && let Some(offset) = chars[search_floor..win_end].iter().rposition(|c| *c == ' ')
        {
            win_end = search_floor + offset;
        }
    }

    let slice: String = chars[win_start..win_end].iter().collect();
    let trimmed = slice.trim();
    let mut out = String::with_capacity(trimmed.len() + 6);
    if win_start > 0 {
        out.push('\u{2026}');
    }
    out.push_str(trimmed);
    if win_end < total {
        out.push('\u{2026}');
    }
    Some(out)
}

fn is_slack_channel_id(s: &str) -> bool {
    s.len() >= 2
        && matches!(s.as_bytes().first(), Some(b'C' | b'G' | b'D'))
        && s.bytes()
            .skip(1)
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && s.bytes().skip(1).any(|b| b.is_ascii_digit())
}

/// Resolve a 1:1 DM channel ID (`D...`) to its peer user ID (`U...`) for Slack's remote search
/// API, which rejects `in:<#D...>` and requires `in:<@U...>` for `ConversationKind::Im`.
fn dm_peer_user_id<'a>(fixtures: &'a Fixtures, channel_id: &str) -> Option<&'a str> {
    if !is_slack_channel_id(channel_id) {
        return None;
    }
    fixtures
        .conversation(&ChannelId::from(channel_id))
        .filter(|c| c.is_im)
        .and_then(|c| c.user.as_ref())
        .map(|u| u.as_str())
        .filter(|uid| !uid.is_empty())
}

/// Format an `in:` or `-in:` filter modifier for Slack's remote search API, rewriting 1:1 DM IDs
/// to `<@peer_user_id>` while leaving public, private, and MPIM channel IDs untouched.
fn remote_in_modifier(fixtures: &Fixtures, prefix: &str, ch: &str) -> String {
    if let Some(peer) = dm_peer_user_id(fixtures, ch) {
        format!("{prefix}<@{peer}>")
    } else if is_slack_channel_id(ch) {
        format!("{prefix}<#{ch}>")
    } else {
        format!("{prefix}#{ch}")
    }
}

/// Normalize a configured excluded-channel entry (trimming whitespace, `#`, or `<#ID|name>`) and
/// restore uppercase Slack ID casing when `set_excluded_channels` lowercased a known conversation
/// ID so `remote_in_modifier` formats it as `<#ID>` or `<@peer_user_id>`.
fn normalize_excluded_channel<'a>(fixtures: &Fixtures, raw: &'a str) -> Cow<'a, str> {
    let trimmed = raw.trim();
    let unwrapped =
        if let Some(inner) = trimmed.strip_prefix("<#").and_then(|s| s.strip_suffix('>')) {
            inner.split_once('|').map_or(inner, |(id, _)| id)
        } else {
            trimmed.trim_start_matches('#')
        };
    if !is_slack_channel_id(unwrapped) {
        let upper = unwrapped.to_ascii_uppercase();
        if is_slack_channel_id(&upper)
            && fixtures
                .conversation(&ChannelId::from(upper.as_str()))
                .is_some()
        {
            return Cow::Owned(upper);
        }
    }
    Cow::Borrowed(unwrapped)
}

/// Rewrite a single unquoted `in:<#D...>` / `in:<#D...|name>` / `in:#D...` / `in:D...`
/// (or `-in:...`) token to `in:<@peer_user_id>` when the channel resolves to a 1:1 DM with a
/// known peer.
fn rewrite_remote_in_token(fixtures: &Fixtures, token: &str) -> Option<String> {
    let (prefix, rest) = if let Some(after_dash) = token.strip_prefix('-')
        && after_dash.len() >= 3
        && after_dash.as_bytes()[..3].eq_ignore_ascii_case(b"in:")
    {
        ("-in:", &after_dash[3..])
    } else if token.len() >= 3 && token.as_bytes()[..3].eq_ignore_ascii_case(b"in:") {
        ("in:", &token[3..])
    } else {
        return None;
    };
    let channel_id = if let Some(inner) = rest.strip_prefix("<#").and_then(|s| s.strip_suffix('>'))
    {
        inner.split_once('|').map_or(inner, |(id, _)| id)
    } else {
        rest.strip_prefix('#').unwrap_or(rest)
    };
    let peer = dm_peer_user_id(fixtures, channel_id)?;
    Some(format!("{prefix}<@{peer}>"))
}

/// Rewrite explicit 1:1 DM `in:` modifiers inside `query` for Slack's remote search API while
/// preserving whitespace and leaving quoted literal phrases untouched.
fn rewrite_remote_query(fixtures: &Fixtures, query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut rest = trimmed;
    let mut in_quotes = false;
    while !rest.is_empty() {
        if in_quotes {
            if let Some(pos) = rest.find('"') {
                out.push_str(&rest[..=pos]);
                rest = &rest[pos + 1..];
                in_quotes = false;
            } else {
                out.push_str(rest);
                break;
            }
            continue;
        }
        let ws_len = rest
            .char_indices()
            .find(|&(_, c)| !c.is_whitespace())
            .map_or(rest.len(), |(i, _)| i);
        if ws_len > 0 {
            out.push_str(&rest[..ws_len]);
            rest = &rest[ws_len..];
            continue;
        }
        if let Some(after_quote) = rest.strip_prefix('"') {
            out.push('"');
            rest = after_quote;
            in_quotes = true;
            continue;
        }
        let tok_len = rest
            .char_indices()
            .find(|&(_, c)| c.is_whitespace() || c == '"')
            .map_or(rest.len(), |(i, _)| i);
        let token = &rest[..tok_len];
        if let Some(rewritten) = rewrite_remote_in_token(fixtures, token) {
            out.push_str(&rewritten);
        } else {
            out.push_str(token);
        }
        rest = &rest[tok_len..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::gpui;
    use slackless_core::types::UserId;

    #[gpui::test]
    fn remote_query_string_rewrites_dm_in_modifiers_to_peer_user_id(cx: &mut gpui::TestAppContext) {
        let mut fx = crate::fixtures::load();
        fx.channels = vec![
            Conversation {
                id: ChannelId::from("C0ENG"),
                name: Some("engineering".into()),
                is_channel: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("G0PRIV"),
                name: Some("secret-ops".into()),
                is_private: true,
                is_group: true,
                ..Default::default()
            },
        ];
        fx.dms = vec![
            Conversation {
                id: ChannelId::from("D0ALICE"),
                is_im: true,
                user: Some(UserId::from("U0ALICE")),
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("D0NOPEER"),
                is_im: true,
                user: None,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("G0MPIM"),
                name: Some("mpdm-alice--bob-1".into()),
                is_mpim: true,
                is_group: true,
                ..Default::default()
            },
        ];
        fx.directory.clear();
        fx.hidden_dms.clear();
        fx.archived.clear();

        let view = cx.update(|cx| SearchView::new(Arc::new(fx), None, cx));

        view.update(cx, |v, cx| {
            // Explicit query `in:<#D...>` and `in:<#D...|name>` rewrite to `in:<@U...>`.
            v.run("in:<#D0ALICE> deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "in:<@U0ALICE> deploy");

            v.run("in:<#D0ALICE|alice> deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "in:<@U0ALICE> deploy");

            v.run("-in:<#D0ALICE> deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "-in:<@U0ALICE> deploy");

            // Quoted literal phrases are never rewritten.
            v.run(r#""in:<#D0ALICE>" deploy"#.into(), cx);
            assert_eq!(v.remote_query_string(), r#""in:<#D0ALICE>" deploy"#);

            // Public, private, MPIM, and peerless DM channel IDs stay untouched.
            v.run(
                "in:<#C0ENG> in:<#C0ENG|engineering> in:<#G0PRIV> in:<#G0MPIM> in:<#D0NOPEER> deploy"
                    .into(),
                cx,
            );
            assert_eq!(
                v.remote_query_string(),
                "in:<#C0ENG> in:<#C0ENG|engineering> in:<#G0PRIV> in:<#G0MPIM> in:<#D0NOPEER> deploy"
            );

            // Structured `filters.in_channels` and `filters.exclude_channels` rewrite 1:1 DMs
            // while keeping regular/MPIM IDs and channel names intact.
            let filters = SearchFilters {
                in_channels: vec![
                    "D0ALICE".into(),
                    "C0ENG".into(),
                    "G0MPIM".into(),
                    "general".into(),
                ],
                exclude_channels: vec!["D0ALICE".into(), "C0ENG".into()],
                ..Default::default()
            };
            v.run_with_filters("deploy".into(), filters, cx);
            assert_eq!(
                v.remote_query_string(),
                "deploy in:<@U0ALICE> in:<#C0ENG> in:<#G0MPIM> in:#general -in:<@U0ALICE> -in:<#C0ENG>"
            );

            // Combined query text + filter chips both resolve cleanly.
            let combined_filters = SearchFilters {
                in_channels: vec!["C0ENG".into()],
                ..Default::default()
            };
            v.run_with_filters("in:<#D0ALICE|alice> deploy".into(), combined_filters, cx);
            assert_eq!(
                v.remote_query_string(),
                "in:<@U0ALICE> deploy in:<#C0ENG>"
            );

            // Bare DM IDs without `#` (`in:D0ALICE`, `-in:D0ALICE`, mixed-case `IN:`) rewrite
            // identically to `<#D0ALICE>` and `#D0ALICE`, while quoted or non-1:1 IDs stay intact.
            v.run("in:D0ALICE deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "in:<@U0ALICE> deploy");

            v.run("-in:D0ALICE deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "-in:<@U0ALICE> deploy");

            v.run("IN:D0ALICE -IN:D0ALICE in:#D0ALICE -in:#D0ALICE deploy".into(), cx);
            assert_eq!(
                v.remote_query_string(),
                "in:<@U0ALICE> -in:<@U0ALICE> in:<@U0ALICE> -in:<@U0ALICE> deploy"
            );

            v.run(r#""in:D0ALICE" in:C0ENG in:G0PRIV in:G0MPIM in:D0NOPEER in:general"#.into(), cx);
            assert_eq!(
                v.remote_query_string(),
                r#""in:D0ALICE" in:C0ENG in:G0PRIV in:G0MPIM in:D0NOPEER in:general"#
            );
        });
    }

    #[gpui::test]
    fn remote_query_string_applies_and_deduplicates_excluded_channels_like_local_search(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut fx = crate::fixtures::load();
        fx.channels = vec![
            Conversation {
                id: ChannelId::from("C0ENG"),
                name: Some("engineering".into()),
                is_channel: true,
                ..Default::default()
            },
            Conversation {
                id: ChannelId::from("C0NOISE"),
                name: Some("alerts-bot".into()),
                is_channel: true,
                ..Default::default()
            },
        ];
        fx.dms = vec![Conversation {
            id: ChannelId::from("D0ALICE"),
            is_im: true,
            user: Some(UserId::from("U0ALICE")),
            ..Default::default()
        }];
        fx.directory.clear();
        fx.hidden_dms.clear();
        fx.archived.clear();

        let view = cx.update(|cx| SearchView::new(Arc::new(fx), None, cx));

        view.update(cx, |v, cx| {
            // Configure exclusions containing channel name, channel ID, DM ID, and duplicates.
            v.set_excluded_channels("#alerts-bot, C0NOISE, D0ALICE, alerts-bot");

            // Inactive empty search must not emit orphan `-in:` modifiers.
            assert_eq!(v.remote_query_string(), "");

            // Normal text query with no positive `in:` emits deduplicated `-in:` modifiers and
            // rewrites the 1:1 DM ID to `<@peer>` and known channel ID to `<#C...>`.
            v.run("deploy".into(), cx);
            assert_eq!(
                v.remote_query_string(),
                "deploy -in:#alerts-bot -in:<#C0NOISE> -in:<@U0ALICE>"
            );

            // Filter-only query with no positive `in:` still emits default exclusions.
            v.run_with_filters(
                String::new(),
                SearchFilters {
                    from_users: vec!["U0ALICE".into()],
                    ..Default::default()
                },
                cx,
            );
            assert_eq!(
                v.remote_query_string(),
                "-in:#alerts-bot -in:<#C0NOISE> -in:<@U0ALICE> from:<@U0ALICE>"
            );

            // Deduplicates against `filters.exclude_channels` (case-insensitively and across DM
            // ID rewriting) as well as `-in:` tokens already present in the query text.
            v.run_with_filters(
                "-in:#alerts-bot deploy".into(),
                SearchFilters {
                    exclude_channels: vec!["D0ALICE".into(), "spam".into()],
                    ..Default::default()
                },
                cx,
            );
            assert_eq!(
                v.remote_query_string(),
                "-in:#alerts-bot deploy -in:<@U0ALICE> -in:#spam -in:<#C0NOISE>"
            );

            // Also deduplicates against explicit `-in:D0ALICE` / `-in:<@U0ALICE>` in query text.
            v.run("-in:D0ALICE deploy".into(), cx);
            assert_eq!(
                v.remote_query_string(),
                "-in:<@U0ALICE> deploy -in:#alerts-bot -in:<#C0NOISE>"
            );
            v.run("-in:<@U0ALICE> deploy".into(), cx);
            assert_eq!(
                v.remote_query_string(),
                "-in:<@U0ALICE> deploy -in:#alerts-bot -in:<#C0NOISE>"
            );

            // Any positive `in:` in the query text suppresses `excluded_channels` (matching
            // `run_local`), including bare IDs and DM IDs.
            v.run("in:#engineering deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "in:#engineering deploy");

            v.run("in:C0ENG deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "in:C0ENG deploy");

            v.run("in:D0ALICE deploy".into(), cx);
            assert_eq!(v.remote_query_string(), "in:<@U0ALICE> deploy");

            // Any positive `filters.in_channels` suppresses `excluded_channels`.
            v.run_with_filters(
                "deploy".into(),
                SearchFilters {
                    in_channels: vec!["C0ENG".into()],
                    ..Default::default()
                },
                cx,
            );
            assert_eq!(v.remote_query_string(), "deploy in:<#C0ENG>");

            // Quoted `"in:C0ENG"` is literal text, not an active `in:` filter, so exclusions apply.
            v.run(r#""in:C0ENG" deploy"#.into(), cx);
            assert_eq!(
                v.remote_query_string(),
                r#""in:C0ENG" deploy -in:#alerts-bot -in:<#C0NOISE> -in:<@U0ALICE>"#
            );
        });
    }
}
