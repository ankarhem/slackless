//! Search view state, enums, events, and configuration / pagination setters.

use std::sync::{Arc, Mutex};

use gpui_kit::gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, ListAlignment, ListState, Point,
    ScrollStrategy, UniformListScrollHandle, px,
};
use slackless_core::SharedStore;
use slackless_core::api::{
    RemoteFilePage, RemoteMessageHit, RemoteMessagePage, SearchSort as ApiSearchSort,
};
use slackless_core::embeddings::{
    Embedder, EmbeddingModel, detect_embedding_model_setup, download_embedding_model,
};
use slackless_core::search::{UnifiedSearchHit, UnifiedTranscriptHit};
use slackless_core::store::{SearchFilters, SearchMode, SearchSort, SemanticIndex};
use slackless_core::types::{ChannelId, Conversation, File, TeamId, Ts, User, UserId};

use crate::fixtures::Fixtures;

/// Most local hits listed per query.
pub(super) const RESULT_LIMIT: usize = 50;

/// Overdraw px for `SearchView`'s virtualized GPUI `ListState` tabs.
pub(super) const LIST_OVERDRAW: f32 = 400.;

/// Snapshot of the last query/filter/tab/workspace state synced into `SearchView`'s virtualized
/// list handles so mutations from `query.rs` or direct test setups reconcile cleanly before render.
pub(super) struct ListSyncState {
    pub workspace: TeamId,
    pub query: String,
    pub filters: SearchFilters,
    pub tab: SearchTab,
    pub source: SearchSource,
    pub scope: SearchScope,
    pub mode: SearchMode,
    pub sort: SearchSort,
    pub local_gen: u64,
    pub local_has_footer: bool,
    pub remote_messages_loading: bool,
    pub remote_messages_has_error: bool,
    pub remote_files_loading: bool,
    pub remote_files_has_error: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SearchTab {
    Messages,
    Transcripts,
    Files,
    Channels,
    People,
    Dms,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SearchSource {
    Local,
    Remote,
}

/// Whether local FTS5 search targets only the active workspace or all stored workspaces.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SearchScope {
    #[default]
    CurrentWorkspace,
    AllWorkspaces,
}

/// One workspace store registered for cross-workspace local FTS5 search.
#[derive(Clone)]
pub struct SearchWorkspaceSource {
    pub team_id: TeamId,
    pub name: String,
    pub store: SharedStore,
}

pub enum SearchEvent {
    Close,
    Open {
        channel: ChannelId,
        thread_ts: Option<Ts>,
        ts: Ts,
    },
    /// Jump to a message in another workspace (switches workspace, selects channel, reveals `ts`).
    OpenInWorkspace {
        workspace: TeamId,
        channel: ChannelId,
        thread_ts: Option<Ts>,
        ts: Ts,
    },
    /// Open a channel or DM matched in the Channels / DMs search tabs.
    OpenChannel(ChannelId),
    /// Open a person's profile matched in the People search tab.
    OpenProfile(UserId),
    /// Open a locally archived huddle transcript matched in the Huddles search tab.
    OpenTranscript {
        call_id: String,
        channel: ChannelId,
        highlight_segment_id: Option<i64>,
        highlight_query: Option<String>,
    },
    /// Open a locally archived huddle transcript belonging to another workspace.
    OpenTranscriptInWorkspace {
        workspace: TeamId,
        call_id: String,
        channel: ChannelId,
        highlight_segment_id: Option<i64>,
        highlight_query: Option<String>,
    },
    /// User opted into remote Slack message search (`search.modules.messages`).
    RemoteMessages {
        query: String,
        sort: ApiSearchSort,
        page: usize,
    },
    /// User opened the Files tab or requested another remote files page (`search.modules.files`).
    RemoteFiles {
        query: String,
        sort: ApiSearchSort,
        page: usize,
    },
    /// User clicked an interactive button, select, reaction, or image inside a search hit row.
    MessageAction {
        channel: ChannelId,
        message: Box<slackless_core::types::Message>,
        action: crate::actions::MessageAction,
    },
}

pub struct SearchView {
    pub(super) fixtures: Arc<Fixtures>,
    pub(super) archive: Option<SharedStore>,
    pub(super) workspace: TeamId,
    /// All known workspace archives (active + parked live workspaces, or all fixture workspaces)
    /// searched when `scope == SearchScope::AllWorkspaces`.
    pub(super) workspace_sources: Vec<SearchWorkspaceSource>,
    pub(super) scope: SearchScope,
    pub(super) query: String,
    pub(super) filters: SearchFilters,
    pub(super) tab: SearchTab,
    pub(super) source: SearchSource,
    pub(super) mode: SearchMode,
    pub(super) sort: SearchSort,
    pub(super) remote_auto: bool,
    /// Instant local FTS5 / semantic / hybrid hits (single-workspace or cross-workspace).
    pub(super) local_results: Vec<UnifiedSearchHit>,
    pub(super) local_error: Option<String>,
    /// True while a background local search query is in flight for the current `local_gen`.
    pub(super) local_loading: bool,
    /// True when Hybrid/Semantic mode is active and the local ONNX embedding model is missing.
    pub(super) semantic_model_missing: bool,
    /// True when Hybrid/Semantic mode is active, the model is ready, but no docs are indexed yet.
    pub(super) semantic_index_empty: bool,
    pub(super) semantic_downloading: bool,
    pub(super) semantic_indexing: bool,
    pub(super) semantic_status_note: Option<String>,
    /// Optional injected embedder + sidecar index for deterministic offline tests.
    pub(super) semantic_embedder_override: Option<Arc<dyn Embedder>>,
    pub(super) semantic_index_override: Option<Arc<Mutex<SemanticIndex>>>,
    /// Monotonic counter so stale async local FTS5 queries are discarded when a newer query starts.
    pub(super) local_gen: u64,
    /// Instant local FTS5 huddle transcript hits (text-only; EN + SV diacritic-folding).
    pub(super) transcript_results: Vec<UnifiedTranscriptHit>,
    /// Opt-in remote Slack message hits (`search.modules.messages`).
    pub(super) remote_messages: Vec<RemoteMessageHit>,
    pub(super) remote_messages_total: usize,
    pub(super) remote_messages_page: usize,
    pub(super) remote_messages_pages: usize,
    pub(super) remote_messages_loading: bool,
    pub(super) remote_messages_error: Option<String>,
    /// Opt-in remote Slack file hits (`search.modules.files`).
    pub(super) remote_files: Vec<File>,
    pub(super) remote_files_total: usize,
    pub(super) remote_files_page: usize,
    pub(super) remote_files_pages: usize,
    pub(super) remote_files_loading: bool,
    pub(super) remote_files_error: Option<String>,
    /// Channel names excluded from default local search results (Preferences -> Advanced).
    pub(super) excluded_channels: Vec<String>,
    /// Include locally preserved deleted messages in local FTS5 search results.
    pub(super) include_deleted: bool,
    /// Cache key for `cached_*` tab match lists so `render()` does not rescan fixtures per frame.
    pub(super) cached_query: String,
    pub(super) cached_fixtures: Arc<Fixtures>,
    /// Lowercased free-text terms parsed from `query` (Slack modifiers stripped).
    pub(super) cached_free_terms: Vec<String>,
    pub(super) cached_channels: Vec<Conversation>,
    pub(super) cached_people: Vec<User>,
    pub(super) cached_dms: Vec<Conversation>,
    /// Virtualized GPUI `ListState`s for variable-height result tabs (top-aligned).
    pub(super) local_messages_list: ListState,
    pub(super) remote_messages_list: ListState,
    pub(super) transcripts_list: ListState,
    pub(super) files_list: ListState,
    /// Virtualized `UniformListScrollHandle`s for uniform-height fixture tabs.
    pub(super) channels_scroll: UniformListScrollHandle,
    pub(super) people_scroll: UniformListScrollHandle,
    pub(super) dms_scroll: UniformListScrollHandle,
    pub(super) list_sync: ListSyncState,
}

impl EventEmitter<SearchEvent> for SearchView {}

impl SearchView {
    pub fn new(
        fixtures: Arc<Fixtures>,
        archive: Option<SharedStore>,
        cx: &mut App,
    ) -> Entity<SearchView> {
        let workspace = fixtures
            .own_team()
            .map(|team| team.id.clone())
            .unwrap_or_default();
        cx.new(|_| {
            let cached_fixtures = Arc::clone(&fixtures);
            let mut view = SearchView {
                fixtures,
                archive,
                workspace,
                workspace_sources: Vec::new(),
                scope: SearchScope::CurrentWorkspace,
                query: String::new(),
                filters: SearchFilters::default(),
                tab: SearchTab::Messages,
                source: SearchSource::Local,
                mode: SearchMode::Keyword,
                // Slack's results open on "Most relevant".
                sort: SearchSort::Relevant,
                remote_auto: false,
                local_results: Vec::new(),
                local_error: None,
                local_loading: false,
                semantic_model_missing: false,
                semantic_index_empty: false,
                semantic_downloading: false,
                semantic_indexing: false,
                semantic_status_note: None,
                semantic_embedder_override: None,
                semantic_index_override: None,
                local_gen: 0,
                transcript_results: Vec::new(),
                remote_messages: Vec::new(),
                remote_messages_total: 0,
                remote_messages_page: 0,
                remote_messages_pages: 0,
                remote_messages_loading: false,
                remote_messages_error: None,
                remote_files: Vec::new(),
                remote_files_total: 0,
                remote_files_page: 0,
                remote_files_pages: 0,
                remote_files_loading: false,
                remote_files_error: None,
                excluded_channels: Vec::new(),
                include_deleted: false,
                cached_query: String::new(),
                cached_fixtures,
                cached_free_terms: Vec::new(),
                cached_channels: Vec::new(),
                cached_people: Vec::new(),
                cached_dms: Vec::new(),
                local_messages_list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                remote_messages_list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                transcripts_list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                files_list: ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW)),
                channels_scroll: UniformListScrollHandle::new(),
                people_scroll: UniformListScrollHandle::new(),
                dms_scroll: UniformListScrollHandle::new(),
                list_sync: ListSyncState {
                    workspace: TeamId::default(),
                    query: String::new(),
                    filters: SearchFilters::default(),
                    tab: SearchTab::Messages,
                    source: SearchSource::Local,
                    scope: SearchScope::CurrentWorkspace,
                    mode: SearchMode::Keyword,
                    sort: SearchSort::Relevant,
                    local_gen: 0,
                    local_has_footer: false,
                    remote_messages_loading: false,
                    remote_messages_has_error: false,
                    remote_files_loading: false,
                    remote_files_has_error: false,
                },
            };
            view.list_sync.workspace = view.workspace.clone();
            view.rebuild_tab_caches();
            view
        })
    }

    /// Register all available workspace stores (active + parked live stores or sample workspaces)
    /// for cross-workspace local FTS5 search without triggering an immediate re-query.
    pub fn set_workspace_sources_quiet(&mut self, sources: Vec<SearchWorkspaceSource>) {
        self.workspace_sources = sources;
    }

    /// Register all available workspace stores (active + parked live stores or sample workspaces)
    /// for cross-workspace local FTS5 search.
    pub fn set_workspace_sources(
        &mut self,
        sources: Vec<SearchWorkspaceSource>,
        cx: &mut Context<Self>,
    ) {
        self.workspace_sources = sources;
        if self.scope == SearchScope::AllWorkspaces && self.has_active_query() {
            self.run_local(cx);
        }
        cx.notify();
    }

    /// Switch local FTS5 search scope between the active workspace and all stored workspaces.
    pub fn set_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.scope == scope {
            return;
        }
        self.scope = scope;
        if scope == SearchScope::AllWorkspaces {
            self.source = SearchSource::Local;
            self.list_sync.source = SearchSource::Local;
        }
        if self.has_active_query() {
            self.run_local(cx);
        }
        self.reset_local_lists();
        self.list_sync.scope = scope;
        self.list_sync.local_gen = self.local_gen;
        self.list_sync.local_has_footer = self.has_local_messages_footer();
        cx.notify();
    }

    /// Honor Preferences → Advanced → Search exclusions (comma-separated channel names).
    pub fn set_excluded_channels(&mut self, csv: &str) {
        self.excluded_channels = csv
            .split(',')
            .map(|s| s.trim().trim_start_matches('#').to_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
    }

    /// Honor Preferences → Advanced → Privacy & archive ("Show deleted messages").
    pub fn set_include_deleted(&mut self, include: bool) {
        self.include_deleted = include;
    }

    /// Point this view at the active workspace's `TeamId` (especially when workspace index > 0).
    /// Drops any results or in-flight local queries from the previous workspace.
    pub fn set_workspace(&mut self, workspace: TeamId, cx: &mut Context<Self>) {
        if self.workspace != workspace {
            self.workspace = workspace;
            self.local_gen = self.local_gen.wrapping_add(1);
            self.local_results.clear();
            self.transcript_results.clear();
            self.local_error = None;
            self.local_loading = false;
            self.clear_remote();
            self.list_sync.local_gen = self.local_gen;
            self.list_sync.local_has_footer = self.has_local_messages_footer();
            cx.notify();
        }
    }

    /// Switch local search ranking mode between Keyword (FTS5), Hybrid (RRF), and Semantic (ONNX).
    pub fn set_mode(&mut self, mode: SearchMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        if mode.uses_embeddings() {
            self.source = SearchSource::Local;
            self.sort = SearchSort::Relevant;
            self.list_sync.source = SearchSource::Local;
            self.list_sync.sort = SearchSort::Relevant;
            if self.semantic_embedder_override.is_none() {
                let setup = detect_embedding_model_setup(EmbeddingModel::default());
                self.semantic_model_missing = !setup.model_ready;
            } else {
                self.semantic_model_missing = false;
            }
        } else {
            self.semantic_model_missing = false;
            self.semantic_index_empty = false;
        }
        if self.has_active_query() {
            self.run_local(cx);
        }
        self.reset_local_lists();
        self.list_sync.mode = mode;
        self.list_sync.local_gen = self.local_gen;
        self.list_sync.local_has_footer = self.has_local_messages_footer();
        cx.notify();
    }

    #[cfg(test)]
    pub fn mode(&self) -> SearchMode {
        self.mode
    }

    /// Download the default local ONNX embedding model in the background, then index and re-run search.
    pub(super) fn start_semantic_model_download(&mut self, cx: &mut Context<Self>) {
        if self.semantic_downloading {
            return;
        }
        let Some(task_guard) = super::try_begin_semantic_download() else {
            self.semantic_status_note = Some("Model download is already in progress…".to_owned());
            cx.notify();
            return;
        };
        let model = EmbeddingModel::default();
        self.semantic_downloading = true;
        self.semantic_status_note = Some("Downloading all-MiniLM-L6-v2 (~23 MB)…".to_owned());
        cx.notify();

        let progress_note: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let done_result: Arc<Mutex<Option<Result<std::path::PathBuf, String>>>> =
            Arc::new(Mutex::new(None));
        let prog_writer = Arc::clone(&progress_note);
        let done_writer = Arc::clone(&done_result);

        if let Err(err) = std::thread::Builder::new()
            .name("slackless-search-embed-dl".to_owned())
            .spawn(move || {
                let _guard = task_guard;
                let res = download_embedding_model(model, move |p| {
                    let pct = p
                        .total_bytes
                        .filter(|&t| t > 0)
                        .map(|t| format!(" · {}%", (p.downloaded_bytes * 100 / t).min(100)))
                        .unwrap_or_default();
                    let line = format!(
                        "[{}/{}] {} ({}{})",
                        p.file_index,
                        p.file_count,
                        p.file_name,
                        slackless_core::types::time::format_bytes(p.downloaded_bytes),
                        pct,
                    );
                    if let Ok(mut g) = prog_writer.lock() {
                        *g = Some(line);
                    }
                });
                if let Ok(mut g) = done_writer.lock() {
                    *g = Some(res);
                }
            })
        {
            self.semantic_downloading = false;
            self.semantic_status_note = Some(format!("Failed to start download thread: {err}"));
            cx.notify();
            return;
        }

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(180))
                    .await;
                let latest = progress_note.lock().ok().and_then(|g| g.clone());
                let finished = done_result.lock().ok().and_then(|mut g| g.take());
                let keep = this
                    .update(cx, |view, cx| {
                        let mut changed = false;
                        if let Some(line) = latest
                            && view.semantic_status_note.as_deref() != Some(line.as_str())
                        {
                            view.semantic_status_note = Some(line);
                            changed = true;
                        }
                        if let Some(res) = finished {
                            view.semantic_downloading = false;
                            match res {
                                Ok(_) => {
                                    view.semantic_model_missing = false;
                                    view.semantic_status_note =
                                        Some("Model ready — indexing local archive…".to_owned());
                                    view.start_semantic_indexing(cx);
                                }
                                Err(err) => {
                                    view.semantic_status_note =
                                        Some(format!("Download failed: {err}"));
                                }
                            }
                            cx.notify();
                            false
                        } else {
                            if changed {
                                cx.notify();
                            }
                            true
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    #[cfg(test)]
    pub fn set_semantic_backend_for_test(
        &mut self,
        embedder: Arc<dyn Embedder>,
        index: Arc<Mutex<SemanticIndex>>,
    ) {
        self.semantic_embedder_override = Some(embedder);
        self.semantic_index_override = Some(index);
        self.semantic_model_missing = false;
        self.semantic_index_empty = false;
    }

    #[cfg(test)]
    pub fn semantic_model_missing_for_test(&self) -> bool {
        self.semantic_model_missing
    }

    #[cfg(test)]
    pub fn active_workspace_for_test(&self) -> TeamId {
        self.workspace.clone()
    }

    #[cfg(test)]
    pub fn local_hits_for_test(&self) -> &[UnifiedSearchHit] {
        &self.local_results
    }

    #[cfg(test)]
    pub fn is_local_loading_for_test(&self) -> bool {
        self.local_loading
    }

    #[cfg(test)]
    pub fn remote_messages_len_for_test(&self) -> usize {
        self.remote_messages.len()
    }

    /// Live refresh: the query and its results stay; names come from `fixtures`.
    /// Preserves `self.workspace` once initialized so workspace index > 0 is never clobbered.
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        if self.workspace.as_str().is_empty()
            && let Some(team) = fixtures.own_team()
        {
            self.workspace = team.id.clone();
        }
        self.fixtures = fixtures;
        self.rebuild_tab_caches();
        cx.notify();
    }

    /// Honor Preferences → Advanced → Search ("Also search Slack remotely by default").
    pub fn set_remote_auto(&mut self, auto: bool) {
        self.remote_auto = auto;
    }

    pub(super) fn has_local_messages_footer(&self) -> bool {
        !self.local_results.is_empty() && !self.fixtures.sample && self.has_active_query()
    }

    pub(super) fn local_messages_item_count(&self) -> usize {
        if self.local_results.is_empty() {
            0
        } else {
            self.local_results.len() + usize::from(self.has_local_messages_footer())
        }
    }

    pub(super) fn has_remote_messages_footer(&self) -> bool {
        !self.remote_messages.is_empty()
            && (self.remote_messages_error.is_some()
                || self.remote_messages_page < self.remote_messages_pages)
    }

    pub(super) fn remote_messages_item_count(&self) -> usize {
        if self.remote_messages.is_empty() {
            0
        } else {
            self.remote_messages.len() + usize::from(self.has_remote_messages_footer())
        }
    }

    pub(super) fn transcripts_item_count(&self) -> usize {
        self.transcript_results.len()
    }

    pub(super) fn has_remote_files_footer(&self) -> bool {
        !self.remote_files.is_empty()
            && (self.remote_files_error.is_some()
                || self.remote_files_page < self.remote_files_pages)
    }

    pub(super) fn remote_files_item_count(&self) -> usize {
        if self.remote_files.is_empty() {
            0
        } else {
            self.remote_files.len() + usize::from(self.has_remote_files_footer())
        }
    }

    fn reset_uniform_scroll(handle: &UniformListScrollHandle) {
        handle.0.borrow().base_handle.set_offset(Point::default());
        handle.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(super) fn reset_local_lists(&self) {
        self.local_messages_list
            .reset(self.local_messages_item_count());
        self.transcripts_list.reset(self.transcripts_item_count());
    }

    pub(super) fn reset_all_scrolls(&self) {
        self.local_messages_list
            .reset(self.local_messages_item_count());
        self.remote_messages_list
            .reset(self.remote_messages_item_count());
        self.transcripts_list.reset(self.transcripts_item_count());
        self.files_list.reset(self.remote_files_item_count());
        Self::reset_uniform_scroll(&self.channels_scroll);
        Self::reset_uniform_scroll(&self.people_scroll);
        Self::reset_uniform_scroll(&self.dms_scroll);
    }

    pub(super) fn reset_tab_scroll(&self, tab: SearchTab) {
        match tab {
            SearchTab::Messages => match self.source {
                SearchSource::Local => {
                    self.local_messages_list
                        .reset(self.local_messages_item_count());
                }
                SearchSource::Remote => {
                    self.remote_messages_list
                        .reset(self.remote_messages_item_count());
                }
            },
            SearchTab::Transcripts => {
                self.transcripts_list.reset(self.transcripts_item_count());
            }
            SearchTab::Files => {
                self.files_list.reset(self.remote_files_item_count());
            }
            SearchTab::Channels => Self::reset_uniform_scroll(&self.channels_scroll),
            SearchTab::People => Self::reset_uniform_scroll(&self.people_scroll),
            SearchTab::Dms => Self::reset_uniform_scroll(&self.dms_scroll),
        }
    }

    /// Surgical splice helper for paginated `ListState`s (`remote_messages_list`, `files_list`)
    /// so "Load more" appends new rows (and updates/removes the trailing footer) while preserving
    /// the user's current scroll position.
    fn splice_paginated_list(
        list: &ListState,
        prev_hits: usize,
        new_hits: usize,
        new_has_footer: bool,
    ) {
        if new_hits == 0 {
            list.reset(0);
            return;
        }
        let old_count = list.item_count();
        let new_count = new_hits + usize::from(new_has_footer);
        if (old_count == prev_hits || old_count == prev_hits + 1) && new_hits >= prev_hits {
            let old_has_footer = old_count == prev_hits + 1;
            let added = new_hits - prev_hits;
            if added > 0 {
                match (old_has_footer, new_has_footer) {
                    (true, true) => {
                        list.splice(prev_hits..prev_hits, added);
                        list.remeasure_items(new_hits..new_hits + 1);
                    }
                    (true, false) => {
                        list.splice(prev_hits..old_count, added);
                    }
                    (false, true) => {
                        list.splice(prev_hits..prev_hits, added + 1);
                    }
                    (false, false) => {
                        list.splice(prev_hits..prev_hits, added);
                    }
                }
            } else if old_has_footer != new_has_footer {
                if new_has_footer {
                    list.splice(prev_hits..prev_hits, 1);
                } else {
                    list.splice(prev_hits..old_count, 0);
                }
            } else if new_has_footer {
                list.remeasure_items(new_hits..new_hits + 1);
            }
        } else {
            list.reset(new_count);
        }
    }

    /// Reconcile virtualized `ListState`s and `UniformListScrollHandle`s with any state changes
    /// made outside `state.rs` setters (e.g. `query.rs::run_with_filters`, async `run_local`
    /// completion, `request_remote_*`, or direct field mutations in tests).
    pub(super) fn sync_lists_for_render(&mut self) {
        let query_or_ws_changed = self.list_sync.workspace != self.workspace
            || self.list_sync.query != self.query
            || self.list_sync.filters != self.filters;
        let tab_or_source_changed =
            self.list_sync.tab != self.tab || self.list_sync.source != self.source;
        let local_query_changed = self.list_sync.local_gen != self.local_gen
            || self.list_sync.scope != self.scope
            || self.list_sync.mode != self.mode
            || self.list_sync.sort != self.sort;

        if query_or_ws_changed {
            self.reset_all_scrolls();
        } else {
            if tab_or_source_changed {
                self.reset_tab_scroll(self.tab);
            }
            if local_query_changed {
                self.reset_local_lists();
            }
        }

        let local_count = self.local_messages_item_count();
        let local_has_footer = self.has_local_messages_footer();
        if self.local_messages_list.item_count() != local_count
            || self.list_sync.local_has_footer != local_has_footer
        {
            self.local_messages_list.reset(local_count);
        }

        let transcript_count = self.transcripts_item_count();
        if self.transcripts_list.item_count() != transcript_count {
            self.transcripts_list.reset(transcript_count);
        }

        let remote_msg_loading_or_err_changed = self.list_sync.remote_messages_loading
            != self.remote_messages_loading
            || self.list_sync.remote_messages_has_error != self.remote_messages_error.is_some();
        let remote_msg_count = self.remote_messages_item_count();
        if self.remote_messages_list.item_count() != remote_msg_count {
            if remote_msg_loading_or_err_changed {
                Self::splice_paginated_list(
                    &self.remote_messages_list,
                    self.remote_messages.len(),
                    self.remote_messages.len(),
                    self.has_remote_messages_footer(),
                );
            } else {
                self.remote_messages_list.reset(remote_msg_count);
            }
        } else if remote_msg_loading_or_err_changed && self.has_remote_messages_footer() {
            let footer_ix = self.remote_messages.len();
            self.remote_messages_list
                .remeasure_items(footer_ix..footer_ix + 1);
        }

        let remote_files_loading_or_err_changed = self.list_sync.remote_files_loading
            != self.remote_files_loading
            || self.list_sync.remote_files_has_error != self.remote_files_error.is_some();
        let remote_files_count = self.remote_files_item_count();
        if self.files_list.item_count() != remote_files_count {
            if remote_files_loading_or_err_changed {
                Self::splice_paginated_list(
                    &self.files_list,
                    self.remote_files.len(),
                    self.remote_files.len(),
                    self.has_remote_files_footer(),
                );
            } else {
                self.files_list.reset(remote_files_count);
            }
        } else if remote_files_loading_or_err_changed && self.has_remote_files_footer() {
            let footer_ix = self.remote_files.len();
            self.files_list.remeasure_items(footer_ix..footer_ix + 1);
        }

        self.list_sync.workspace = self.workspace.clone();
        self.list_sync.query = self.query.clone();
        self.list_sync.filters = self.filters.clone();
        self.list_sync.tab = self.tab;
        self.list_sync.source = self.source;
        self.list_sync.scope = self.scope;
        self.list_sync.mode = self.mode;
        self.list_sync.sort = self.sort;
        self.list_sync.local_gen = self.local_gen;
        self.list_sync.local_has_footer = local_has_footer;
        self.list_sync.remote_messages_loading = self.remote_messages_loading;
        self.list_sync.remote_messages_has_error = self.remote_messages_error.is_some();
        self.list_sync.remote_files_loading = self.remote_files_loading;
        self.list_sync.remote_files_has_error = self.remote_files_error.is_some();
    }

    pub(super) fn clear_remote(&mut self) {
        self.remote_messages.clear();
        self.remote_messages_total = 0;
        self.remote_messages_page = 0;
        self.remote_messages_pages = 0;
        self.remote_messages_loading = false;
        self.remote_messages_error = None;
        self.remote_files.clear();
        self.remote_files_total = 0;
        self.remote_files_page = 0;
        self.remote_files_pages = 0;
        self.remote_files_loading = false;
        self.remote_files_error = None;
        self.reset_all_scrolls();
        self.list_sync.workspace = self.workspace.clone();
        self.list_sync.query = self.query.clone();
        self.list_sync.filters = self.filters.clone();
        self.list_sync.tab = self.tab;
        self.list_sync.source = self.source;
        self.list_sync.remote_messages_loading = false;
        self.list_sync.remote_messages_has_error = false;
        self.list_sync.remote_files_loading = false;
        self.list_sync.remote_files_has_error = false;
    }

    /// Receive a page from `search.modules.messages`.
    pub fn set_remote_messages(
        &mut self,
        query: &str,
        sort: ApiSearchSort,
        page: usize,
        result: Result<RemoteMessagePage, String>,
        cx: &mut Context<Self>,
    ) {
        if query != self.remote_query_string() || sort != self.api_sort() {
            return;
        }
        if page > 1 && page != self.remote_messages_page + 1 {
            return;
        }
        let prev_hits = self.remote_messages.len();
        self.remote_messages_loading = false;
        match result {
            Ok(data) => {
                if page <= 1 {
                    self.remote_messages = data.hits;
                } else {
                    self.remote_messages.extend(data.hits);
                }
                self.remote_messages_total = data.total;
                self.remote_messages_page = data.page;
                self.remote_messages_pages = data.page_count;
                self.remote_messages_error = None;
                if page <= 1 {
                    self.remote_messages_list
                        .reset(self.remote_messages_item_count());
                } else {
                    Self::splice_paginated_list(
                        &self.remote_messages_list,
                        prev_hits,
                        self.remote_messages.len(),
                        self.has_remote_messages_footer(),
                    );
                }
            }
            Err(err) => {
                self.remote_messages_error = Some(err);
                Self::splice_paginated_list(
                    &self.remote_messages_list,
                    prev_hits,
                    self.remote_messages.len(),
                    self.has_remote_messages_footer(),
                );
            }
        }
        self.list_sync.remote_messages_loading = false;
        self.list_sync.remote_messages_has_error = self.remote_messages_error.is_some();
        cx.notify();
    }

    /// Receive a page from `search.modules.files`.
    pub fn set_remote_files(
        &mut self,
        query: &str,
        sort: ApiSearchSort,
        page: usize,
        result: Result<RemoteFilePage, String>,
        cx: &mut Context<Self>,
    ) {
        if query != self.remote_query_string() || sort != self.api_sort() {
            return;
        }
        if page > 1 && page != self.remote_files_page + 1 {
            return;
        }
        let prev_files = self.remote_files.len();
        self.remote_files_loading = false;
        match result {
            Ok(data) => {
                if page <= 1 {
                    self.remote_files = data.files;
                } else {
                    self.remote_files.extend(data.files);
                }
                self.remote_files_total = data.total;
                self.remote_files_page = data.page;
                self.remote_files_pages = data.page_count;
                self.remote_files_error = None;
                if page <= 1 {
                    self.files_list.reset(self.remote_files_item_count());
                } else {
                    Self::splice_paginated_list(
                        &self.files_list,
                        prev_files,
                        self.remote_files.len(),
                        self.has_remote_files_footer(),
                    );
                }
            }
            Err(err) => {
                self.remote_files_error = Some(err);
                Self::splice_paginated_list(
                    &self.files_list,
                    prev_files,
                    self.remote_files.len(),
                    self.has_remote_files_footer(),
                );
            }
        }
        self.list_sync.remote_files_loading = false;
        self.list_sync.remote_files_has_error = self.remote_files_error.is_some();
        cx.notify();
    }

    pub(super) fn set_source(&mut self, source: SearchSource, cx: &mut Context<Self>) {
        if self.source == source {
            return;
        }
        self.source = source;
        self.reset_tab_scroll(self.tab);
        self.list_sync.source = source;
        if source == SearchSource::Remote
            && self.remote_messages.is_empty()
            && !self.remote_messages_loading
            && self.has_active_query()
        {
            self.request_remote_messages(1, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn set_sort(&mut self, sort: SearchSort, cx: &mut Context<Self>) {
        if self.sort == sort {
            return;
        }
        self.sort = sort;
        self.run_local(cx);
        self.clear_remote();
        self.list_sync.sort = sort;
        self.list_sync.local_gen = self.local_gen;
        self.list_sync.local_has_footer = self.has_local_messages_footer();
        if self.tab == SearchTab::Files {
            self.request_remote_files(1, cx);
        } else if self.tab == SearchTab::Messages && self.source == SearchSource::Remote {
            self.request_remote_messages(1, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn set_tab(&mut self, tab: SearchTab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.reset_tab_scroll(tab);
        self.list_sync.tab = tab;
        if tab == SearchTab::Files
            && self.remote_files.is_empty()
            && !self.remote_files_loading
            && self.has_active_query()
        {
            self.request_remote_files(1, cx);
        } else if tab == SearchTab::Messages
            && self.source == SearchSource::Remote
            && self.remote_messages.is_empty()
            && !self.remote_messages_loading
            && self.has_active_query()
        {
            self.request_remote_messages(1, cx);
        } else {
            cx.notify();
        }
    }
}
