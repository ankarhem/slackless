//! The rail's Files destination: Slack's Files view in the main area, beside the sidebar's
//! Files list column ([`crate::sidebar`]). One page per list-column row (All files,
//! Canvases, Lists): the title, a search field, Slack's All / Created by you / Shared with
//! you chips, and the file rows - type tile, bold name, owner and date - in one bordered
//! card; a row opens its file in the browser, as the Files & links tab does.
//!
//! Live mode fetches a page's rows when the view opens, or when a page whose rows are not
//! fresh is shown: one `files.list` page of at most [`MAX_ROWS`] files, newest first, cached
//! per [`Source`] while the view stays open. The chips and the search filter the loaded rows
//! client-side ([`visible_files`]), so neither ever refetches. The sample workspace derives
//! its rows from the fixture messages' files.
//!
//! Slack's rows read "Last viewed ..."; no mapped API carries view history, so these rows
//! say when the file was created. Slack's "+ New" button, Templates, the welcome banner, the
//! type and sort dropdowns, and each row's avatars, star and menu are left out: none has a
//! working path here.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, ScrollStrategy,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use slackless_core::api::{DeletedFile, FileCollection, FilesFilter};
use slackless_core::types::{File, UserId};

use crate::files::file_icon;
use crate::fixtures::Fixtures;
use crate::messages::file_day;

/// Rows a source keeps: one `files.list` page, newest first.
const MAX_ROWS: usize = 200;
/// Uniform height of one file or deleted-item row in the virtualized list.
const FILE_ROW_HEIGHT: f32 = 56.;
/// The page column's width cap; wider windows center it, as Slack does.
const COLUMN_WIDTH: f32 = 720.;
/// `files.list` `types` value for canvases (observed working, not in Slack's documented
/// list; docs/research/api-canvases-lists.md).
const CANVAS_TYPES: &str = "canvas";

/// The Files list column's rows, top to bottom: one page of the Files view each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesSection {
    All,
    Canvases,
    Lists,
    Starred,
    Deleted,
}

impl FilesSection {
    pub const ALL: [FilesSection; 5] = [
        Self::All,
        Self::Canvases,
        Self::Lists,
        Self::Starred,
        Self::Deleted,
    ];

    /// The list-column row's label and the page's title.
    pub fn title(self) -> &'static str {
        match self {
            Self::All => "All files",
            Self::Canvases => "Canvases",
            Self::Lists => "Lists",
            Self::Starred => "Starred",
            Self::Deleted => "Recently deleted",
        }
    }

    /// The list-column row's icon.
    pub fn icon(self) -> IconName {
        match self {
            Self::All => IconName::FileStack,
            Self::Canvases => IconName::StickyNote,
            Self::Lists => IconName::Table2,
            Self::Starred => IconName::Star,
            Self::Deleted => IconName::Trash,
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::All => "Search files",
            Self::Canvases => "Search canvases",
            Self::Lists => "Search lists",
            Self::Starred => "Search starred files",
            Self::Deleted => "Search deleted canvases & lists",
        }
    }

    /// Whether `file` belongs on this page: canvases are `quip` files, lists `list` files.
    fn holds(self, file: &File) -> bool {
        match self {
            Self::All | Self::Starred | Self::Deleted => true,
            Self::Canvases => file.filetype.as_deref() == Some("quip"),
            Self::Lists => file.filetype.as_deref() == Some("list"),
        }
    }

    fn source(self) -> Source {
        match self {
            Self::All | Self::Lists | Self::Starred | Self::Deleted => Source::Workspace,
            Self::Canvases => Source::Canvases,
        }
    }

    /// The empty page: Slack's title over a line on what the page lists.
    fn empty_state(self) -> (&'static str, &'static str) {
        match self {
            Self::All => (
                "No files yet",
                "Files you upload or that are shared with you will be shown here.",
            ),
            Self::Canvases => (
                "No canvases yet",
                "Canvases you create or that are shared with you will be shown here.",
            ),
            Self::Lists => (
                "No lists yet",
                "Lists you create or that are shared with you will be shown here.",
            ),
            Self::Starred => (
                "No starred files yet",
                "Click the star on any file, canvas, or list to keep it handy here.",
            ),
            Self::Deleted => (
                "Nothing in trash",
                "Canvases and lists deleted in the last 24 hours can be restored here.",
            ),
        }
    }
}

/// Slack's ownership chips over a page's rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilesChip {
    All,
    /// Files the signed-in user uploaded or created.
    CreatedByYou,
    /// Everyone else's files the signed-in user can see.
    SharedWithYou,
}

impl FilesChip {
    const ALL: [FilesChip; 3] = [Self::All, Self::CreatedByYou, Self::SharedWithYou];

    fn label(self, section: FilesSection) -> &'static str {
        match (self, section) {
            (Self::All, FilesSection::All) => "All",
            (Self::All, FilesSection::Canvases) => "All Canvases",
            (Self::All, FilesSection::Lists) => "All Lists",
            (Self::All, FilesSection::Starred) => "All Starred",
            (Self::All, FilesSection::Deleted) => "All Deleted",
            (Self::CreatedByYou, _) => "Created by you",
            (Self::SharedWithYou, _) => "Shared with you",
        }
    }
}

/// Where a page's rows come from: one `files.list` call each. All files and Lists share the
/// workspace-wide list (no `types` value for lists is verified, so Lists filters it);
/// Canvases asks Slack for canvases only, so newer uploads never crowd them out of the cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Workspace,
    Canvases,
}

impl Source {
    const ALL: [Source; 2] = [Source::Workspace, Source::Canvases];

    fn filter(self) -> FilesFilter {
        match self {
            Source::Workspace => FilesFilter::workspace(),
            Source::Canvases => FilesFilter {
                types: Some(CANVAS_TYPES.to_owned()),
                ..FilesFilter::workspace()
            },
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One source's loaded rows and how its last load went.
#[derive(Default)]
struct Rows {
    files: Vec<File>,
    /// Each file's "<owner> · Created <when>" line, resolved when the rows land (never per
    /// frame).
    meta: Vec<SharedString>,
    load: Load,
    /// Asked for since the view last opened; a stale source refetches when its page shows.
    fresh: bool,
}

#[derive(Default)]
enum Load {
    #[default]
    Idle,
    Loading,
    Failed(String),
}

pub enum FilesPageEvent {
    /// Fetch a page's rows (`files.list`); the answer lands through [`FilesPage::land`].
    Load(FilesFilter),
    /// Fetch starred file IDs, custom file collections, and recently deleted items (`F-CORE-133`).
    LoadExtras,
    /// Save a file for Later (`saved.add` with `item_type=file`, `F-CORE-157`).
    SaveFile { file_id: String, name: String },
    /// Remove a saved file from Later (`saved.delete`, `F-CORE-157`).
    UnsaveFile { file_id: String, name: String },
    /// Permanently delete a user-owned file/clip (`files.delete`, `F-CORE-130`).
    DeleteFile { file_id: String, name: String },
    /// Star/unstar a file or add/remove it from a collection (`files.favorites.*`, `F-CORE-133`).
    ToggleFavorite {
        file_id: String,
        collection_id: Option<String>,
        starred: bool,
    },
    /// Create a new custom file collection (`files.collections.create`, `F-CORE-133`).
    CreateCollection { name: String },
    /// Delete a custom file collection (`files.collections.delete`, `F-CORE-133`).
    DeleteCollection { collection_id: String },
    /// Restore a recently deleted canvas or list (`files.undelete`, `F-CORE-133`).
    RestoreFile { file_id: String, title: String },
    /// Preview a Slack canvas natively in the in-app Canvas reader (`F-COLLAB-125`).
    OpenCanvas { file_id: String },
    /// Preview a Slack List natively in the in-app editable Lists view.
    OpenList { file_id: String },
    /// Preview a Slack PDF natively in the in-app multi-page PDF viewer.
    OpenPdf { file: Box<File> },
    /// Create a standalone canvas (`canvases.create`, `F-COLLAB-119`).
    CreateCanvas { title: String },
    /// Create a new Slack List from scratch (`lists.create`, `F-COLLAB-213`).
    CreateList { name: String },
    /// Pop out the Files browser into its own window (`F-COLLAB-127`, `F-SHELL-150`).
    PopOut,
}

/// Client-side sort order over the loaded files page (`F-CORE-133`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilesSort {
    Newest,
    Oldest,
    Name,
    Largest,
}

impl FilesSort {
    const ALL: [FilesSort; 4] = [Self::Newest, Self::Oldest, Self::Name, Self::Largest];

    fn label(self) -> &'static str {
        match self {
            Self::Newest => "Newest first",
            Self::Oldest => "Oldest first",
            Self::Name => "Name A\u{2013}Z",
            Self::Largest => "Largest first",
        }
    }
}

pub struct FilesPage {
    fixtures: Arc<Fixtures>,
    section: FilesSection,
    chip: FilesChip,
    sort: FilesSort,
    search: Entity<InputState>,
    /// The search, trimmed and lowercased; empty lists every row.
    query: String,
    /// Per [`Source`], its rows.
    rows: [Rows; 2],
    /// `(Source, index)` pairs into `rows` that the page lists, recomputed when the rows,
    /// the page, the chip, the collection or the search change.
    shown: Vec<(Source, usize)>,
    /// Active saved-for-later file IDs synced from `LaterView`.
    saved_files: HashSet<String>,
    /// Starred file IDs (`files.favorites.list`, `F-CORE-133`).
    favorites: HashSet<String>,
    /// Custom file collections (`files.collections.list`, `F-CORE-133`).
    collections: Vec<FileCollection>,
    /// Active custom collection ID filter (`None` = all files in the section).
    active_collection: Option<String>,
    /// Recently deleted canvases & lists (`files.recentlyDeleted`, `F-CORE-133`).
    deleted: Vec<DeletedFile>,
    /// Indices into `deleted` matching `query`, recomputed in [`Self::refilter`].
    shown_deleted: Vec<usize>,
    /// Scroll state backing the virtualized `uniform_list`.
    scroll_handle: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FilesPageEvent> for FilesPage {}

impl FilesPage {
    pub fn new(fixtures: Arc<Fixtures>, window: &mut Window, cx: &mut App) -> Entity<FilesPage> {
        cx.new(|cx| {
            let search = cx
                .new(|cx| InputState::new(window, cx).placeholder(FilesSection::All.placeholder()));
            let subscriptions = vec![cx.subscribe(
                &search,
                |this: &mut FilesPage, search, event: &InputEvent, cx| {
                    if let InputEvent::Change = event {
                        this.query = search.read(cx).value().trim().to_lowercase();
                        this.refilter();
                        this.scroll_to_top();
                        cx.notify();
                    }
                },
            )];
            let mut page = FilesPage {
                fixtures,
                section: FilesSection::All,
                chip: FilesChip::All,
                sort: FilesSort::Newest,
                search,
                query: String::new(),
                rows: Default::default(),
                shown: Vec::new(),
                saved_files: HashSet::new(),
                favorites: HashSet::new(),
                collections: Vec::new(),
                active_collection: None,
                deleted: Vec::new(),
                shown_deleted: Vec::new(),
                scroll_handle: UniformListScrollHandle::new(),
                _subscriptions: subscriptions,
            };
            page.reload();
            page
        })
    }

    /// The rail opened the view: fresh owner names, and in live mode a refetch of the shown
    /// page (the other source refetches when its page is next shown).
    pub fn open(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.reload();
        for rows in &mut self.rows {
            rows.fresh = false;
        }
        self.fetch(cx);
        if !self.fixtures.sample {
            cx.emit(FilesPageEvent::LoadExtras);
        }
        self.scroll_to_top();
        cx.notify();
    }

    /// Land starred IDs, custom file collections, and recently deleted canvases/lists (`F-CORE-133`).
    /// `None` preserves cached state for endpoints whose fetch failed.
    pub fn set_extras(
        &mut self,
        favorites: Option<Vec<String>>,
        collections: Option<Vec<FileCollection>>,
        deleted: Option<Vec<DeletedFile>>,
        cx: &mut Context<Self>,
    ) {
        let mut collection_cleared = false;
        if let Some(favorites) = favorites {
            self.favorites = favorites.into_iter().collect();
        }
        if let Some(collections) = collections {
            self.collections = collections;
            if let Some(active) = &self.active_collection
                && !self.collections.iter().any(|c| &c.id == active)
            {
                self.active_collection = None;
                collection_cleared = true;
            }
        }
        if let Some(deleted) = deleted {
            self.deleted = deleted;
        }
        self.refilter();
        if collection_cleared {
            self.scroll_to_top();
        }
        cx.notify();
    }

    /// Replace the set of active saved-for-later file IDs (synced from `LaterView`).
    pub fn replace_saved_files(&mut self, saved: HashSet<String>, cx: &mut Context<Self>) {
        if self.saved_files != saved {
            self.saved_files = saved;
            cx.notify();
        }
    }

    /// Look up a cached `File` across all loaded sources by its ID.
    pub fn file_by_id(&self, file_id: &str) -> Option<File> {
        self.rows
            .iter()
            .flat_map(|r| r.files.iter())
            .find(|f| f.id.as_str() == file_id)
            .cloned()
    }

    /// Optimistically toggle a file's star state locally before `files.favorites.*` lands.
    pub fn toggle_favorite_local(&mut self, file_id: &str, cx: &mut Context<Self>) -> bool {
        let now_starred = if self.favorites.contains(file_id) {
            self.favorites.remove(file_id);
            false
        } else {
            self.favorites.insert(file_id.to_owned());
            true
        };
        self.refilter();
        cx.notify();
        now_starred
    }

    /// Remove a restored file from the Deleted list immediately (`Event::FileRestored`) and
    /// invalidate cached sources so switching back to All files / Canvases / Lists refetches it.
    pub fn mark_restored(&mut self, file_id: &str, cx: &mut Context<Self>) {
        self.deleted.retain(|d| d.id != file_id);
        for rows in &mut self.rows {
            rows.fresh = false;
        }
        self.refilter();
        cx.notify();
    }

    /// Snapshot refresh: re-resolve owner names (and re-derive the sample workspace's rows).
    pub fn set_fixtures(&mut self, fixtures: Arc<Fixtures>, cx: &mut Context<Self>) {
        self.fixtures = fixtures;
        self.reload();
        cx.notify();
    }

    /// Clear cached live files, favorites, collections, and deleted items when switching
    /// workspaces so the outgoing workspace's files and Lists never leak into the incoming one.
    pub fn clear_for_workspace(
        &mut self,
        fixtures: Arc<Fixtures>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fixtures = fixtures;
        self.section = FilesSection::All;
        self.chip = FilesChip::All;
        self.query.clear();
        self.search.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.set_placeholder(FilesSection::All.placeholder(), window, cx);
        });
        self.rows = [Rows::default(), Rows::default()];
        self.shown.clear();
        self.saved_files.clear();
        self.favorites.clear();
        self.collections.clear();
        self.active_collection = None;
        self.deleted.clear();
        self.shown_deleted.clear();
        self.reload();
        self.scroll_to_top();
        cx.notify();
    }

    /// Show `section`'s page with its chips and search reset, fetching it when stale.
    pub fn show_section(
        &mut self,
        section: FilesSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if section == self.section {
            return;
        }
        self.section = section;
        self.chip = FilesChip::All;
        self.active_collection = None;
        self.query.clear();
        self.search.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.set_placeholder(section.placeholder(), window, cx);
        });
        self.fetch(cx);
        self.refilter();
        self.scroll_to_top();
        cx.notify();
    }

    /// A workspace-wide `files.list` answer: the rows of the source that asked for it.
    pub fn land(
        &mut self,
        filter: &FilesFilter,
        files: &Result<Vec<File>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = Source::ALL
            .into_iter()
            .find(|source| source.filter() == *filter)
        else {
            return;
        };
        let rows = &mut self.rows[source.index()];
        match files {
            Ok(files) => {
                rows.files = files.iter().take(MAX_ROWS).cloned().collect();
                rows.meta = metas(&self.fixtures, &rows.files);
                rows.load = Load::Idle;
            }
            Err(error) => {
                rows.load = Load::Failed(error.clone());
                rows.fresh = false;
            }
        }
        if self.sources_for_view().contains(&source) {
            self.refilter();
        }
        cx.notify();
    }

    /// Remove a deleted file from all cached sources immediately (`Event::FileDeleted`).
    pub fn remove_file(&mut self, file_id: &str, cx: &mut Context<Self>) {
        for rows in &mut self.rows {
            rows.files.retain(|f| f.id.as_str() != file_id);
            rows.meta = metas(&self.fixtures, &rows.files);
        }
        self.favorites.remove(file_id);
        self.saved_files.remove(file_id);
        for collection in &mut self.collections {
            collection.file_ids.retain(|id| id != file_id);
        }
        self.refilter();
        cx.notify();
    }

    /// Which [`Source`] lists feed the currently displayed section/collection view.
    /// `Starred` and any active custom collection span both workspace files and canvases.
    fn sources_for_view(&self) -> &'static [Source] {
        const WORKSPACE_ONLY: [Source; 1] = [Source::Workspace];
        const CANVASES_ONLY: [Source; 1] = [Source::Canvases];
        if self.section == FilesSection::Starred || self.active_collection.is_some() {
            &Source::ALL
        } else {
            match self.section.source() {
                Source::Workspace => &WORKSPACE_ONLY,
                Source::Canvases => &CANVASES_ONLY,
            }
        }
    }

    /// The error row's retry: fetch the shown page's sources again.
    fn retry(&mut self, cx: &mut Context<Self>) {
        for &source in self.sources_for_view() {
            self.rows[source.index()].fresh = false;
        }
        self.fetch(cx);
        cx.notify();
    }

    /// Live mode: ask for the shown page's rows unless they are fresh (asked for since the
    /// view opened); rows already on screen stay while the refresh is in flight.
    fn fetch(&mut self, cx: &mut Context<Self>) {
        if self.fixtures.sample {
            return;
        }
        for &source in self.sources_for_view() {
            let rows = &mut self.rows[source.index()];
            if rows.fresh {
                continue;
            }
            rows.fresh = true;
            rows.load = if rows.files.is_empty() {
                Load::Loading
            } else {
                Load::Idle
            };
            cx.emit(FilesPageEvent::Load(source.filter()));
        }
    }

    /// Re-derive what depends on the snapshot: the sample workspace's rows and every row's
    /// owner line.
    fn reload(&mut self) {
        if self.fixtures.sample {
            let files = fixture_files(&self.fixtures);
            for rows in &mut self.rows {
                rows.files = files.clone();
            }
        }
        for rows in &mut self.rows {
            rows.meta = metas(&self.fixtures, &rows.files);
        }
        self.refilter();
    }

    fn refilter(&mut self) {
        let collection_ids: Option<HashSet<&str>> =
            self.active_collection.as_ref().and_then(|id| {
                self.collections
                    .iter()
                    .find(|c| &c.id == id)
                    .map(|c| c.file_ids.iter().map(String::as_str).collect())
            });
        let mut seen: HashSet<&str> = HashSet::new();
        let mut shown: Vec<(Source, usize)> = Vec::new();
        for &source in self.sources_for_view() {
            let rows = &self.rows[source.index()];
            for ix in visible_files(
                &rows.files,
                self.section,
                self.chip,
                &self.fixtures.self_user,
                &self.query,
            ) {
                let fid = rows.files[ix].id.as_str();
                if !seen.insert(fid) {
                    continue;
                }
                if self.section == FilesSection::Starred && !self.favorites.contains(fid) {
                    continue;
                }
                if let Some(ids) = &collection_ids
                    && !ids.contains(fid)
                {
                    continue;
                }
                shown.push((source, ix));
            }
        }
        sort_visible_entries(&self.rows, &mut shown, self.sort);
        self.shown = shown;
        self.shown_deleted = self
            .deleted
            .iter()
            .enumerate()
            .filter(|(_, d)| self.query.is_empty() || d.title.to_lowercase().contains(&self.query))
            .map(|(ix, _)| ix)
            .collect();
    }

    /// Reset the virtualized file list scroll position back to the top row.
    fn scroll_to_top(&self) {
        self.scroll_handle
            .0
            .borrow()
            .base_handle
            .set_offset(gpui_kit::gpui::Point::default());
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
    }

    /// Build only the visible slice of rows for the active section's virtualized `uniform_list`.
    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        if self.section == FilesSection::Deleted {
            self.render_deleted_rows(range, cx)
        } else {
            self.render_file_rows(range, cx)
        }
    }

    fn render_file_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<Stateful<Div>> {
        let row_ctx = FileRowCtx {
            self_user: &self.fixtures.self_user,
            favorites: &self.favorites,
            saved_files: &self.saved_files,
            has_collections: !self.collections.is_empty(),
            page: cx.weak_entity(),
        };
        range
            .filter_map(|position| {
                let &(source, index) = self.shown.get(position)?;
                let src_rows = &self.rows[source.index()];
                let file = src_rows.files.get(index)?;
                let meta = src_rows.meta.get(index)?;
                Some(file_row(file, meta, position > 0, &row_ctx, cx))
            })
            .collect()
    }

    fn render_deleted_rows(
        &self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<Stateful<Div>> {
        let (dim, border) = {
            let theme = cx.theme();
            (theme.muted_foreground, theme.border)
        };
        let this = cx.weak_entity();
        range
            .filter_map(|ix| {
                let &del_ix = self.shown_deleted.get(ix)?;
                let item = self.deleted.get(del_ix)?;
                let fid = item.id.clone();
                let title = item.title.clone();
                let page_restore = this.clone();
                let kind_label = match item.file_type.as_str() {
                    "quip" => "Canvas",
                    "list" => "List",
                    other if !other.is_empty() => other,
                    _ => "File",
                };
                let when = if item.date_delete > 0 {
                    format!("{kind_label} · Deleted {}", file_day(item.date_delete))
                } else {
                    kind_label.to_owned()
                };
                Some(
                    h_flex()
                        .id(("files-deleted-row", ix))
                        .debug_selector(move || format!("files-deleted-row-{ix}"))
                        .w_full()
                        .h(px(FILE_ROW_HEIGHT))
                        .items_center()
                        .gap_3()
                        .px_3()
                        .when(ix > 0, |r| r.border_t_1().border_color(border))
                        .child(
                            Icon::new(if item.file_type == "list" {
                                IconName::Table2
                            } else {
                                IconName::StickyNote
                            })
                            .size(px(18.))
                            .text_color(dim),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::BOLD)
                                        .child(item.title.clone()),
                                )
                                .child(div().truncate().text_xs().text_color(dim).child(when)),
                        )
                        .child(
                            Button::new(("files-restore", ix))
                                .outline()
                                .with_size(Size::XSmall)
                                .icon(IconName::RotateCcw)
                                .label("Restore")
                                .on_click(move |_, _, cx| {
                                    let _ = page_restore.update(cx, |_, cx| {
                                        cx.emit(FilesPageEvent::RestoreFile {
                                            file_id: fid.clone(),
                                            title: title.clone(),
                                        });
                                    });
                                }),
                        ),
                )
            })
            .collect()
    }

    /// Slack's search box: a full-width field led by the magnifier.
    fn search_field(&self, cx: &Context<Self>) -> Div {
        crate::ui::forms::single_line_search_box(&self.search, cx)
    }

    /// Slack's ownership chips; the chosen one is filled.
    fn chips(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let (fill, border, hover) = (theme.link, theme.border, theme.accent);
        let on_fill = crate::theme::avatar_foreground();
        h_flex().gap_1p5().children(FilesChip::ALL.map(|chip| {
            let active = chip == self.chip;
            div()
                .id(SharedString::from(format!("files-chip-{chip:?}")))
                .px_2()
                .py_1()
                .rounded_md()
                .border_1()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .when(active, |chip| {
                    chip.border_color(fill).bg(fill).text_color(on_fill)
                })
                .when(!active, |chip| {
                    chip.border_color(border).hover(move |chip| chip.bg(hover))
                })
                .child(chip.label(self.section))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.chip != chip {
                        this.chip = chip;
                        this.refilter();
                        this.scroll_to_top();
                        cx.notify();
                    }
                }))
        }))
    }

    /// A failed load: Slack's error text and a retry, above whatever rows are still shown.
    fn error_row(error: &str, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = cx.theme();
        let (dim, border) = (theme.muted_foreground, theme.border);
        h_flex()
            .id("files-error")
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(border)
            .text_color(dim)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(format!("Could not load files: {error}")),
            )
            .child(
                Button::new("files-retry")
                    .ghost()
                    .with_size(Size::XSmall)
                    .icon(IconName::RotateCw)
                    .tooltip("Try again")
                    .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
            )
    }
}

impl Render for FilesPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (fg, dim, border, fill, hover) = {
            let theme = cx.theme();
            (
                theme.foreground,
                theme.muted_foreground,
                theme.border,
                theme.link,
                theme.accent,
            )
        };
        let section = self.section;
        let this_hdr = cx.weak_entity();
        let this_pop = cx.weak_entity();
        let show_new_canvas = matches!(section, FilesSection::All | FilesSection::Canvases);
        let show_new_list = matches!(section, FilesSection::All | FilesSection::Lists);
        let header = v_flex()
            .gap_3()
            .pt_5()
            .pb_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .child(section.title()),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .when(show_new_canvas, |row| {
                                let page = this_hdr.clone();
                                row.child(
                                    Button::new("files-new-canvas")
                                        .outline()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::Plus)
                                        .label("New canvas")
                                        .on_click(move |_, window, cx| {
                                            open_new_canvas_dialog(page.clone(), window, cx);
                                        }),
                                )
                            })
                            .when(show_new_list, |row| {
                                let page = this_hdr.clone();
                                row.child(
                                    Button::new("files-new-list")
                                        .outline()
                                        .with_size(Size::XSmall)
                                        .icon(IconName::Plus)
                                        .label("New list")
                                        .on_click(move |_, window, cx| {
                                            open_new_list_dialog(page.clone(), window, cx);
                                        }),
                                )
                            })
                            .child(
                                Button::new("files-popout")
                                    .outline()
                                    .with_size(Size::XSmall)
                                    .icon(IconName::ExternalLink)
                                    .label("Pop out")
                                    .tooltip("Open Files in a new window")
                                    .on_click(move |_, _, cx| {
                                        let _ = this_pop.update(cx, |_, cx| {
                                            cx.emit(FilesPageEvent::PopOut);
                                        });
                                    }),
                            ),
                    ),
            )
            .child(self.search_field(cx));
        let chips = self.chips(cx);
        let current_sort = self.sort;
        let this = cx.weak_entity();
        let sort_menu = Button::new("files-sort-menu")
            .outline()
            .with_size(Size::XSmall)
            .icon(IconName::ArrowUpDown)
            .label(current_sort.label())
            .dropdown_menu(move |mut menu, _, _| {
                for choice in FilesSort::ALL {
                    let this = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new(choice.label())
                            .checked(choice == current_sort)
                            .on_click(move |_, _, cx| {
                                let _ = this.update(cx, |page, cx| {
                                    if page.sort != choice {
                                        page.sort = choice;
                                        page.refilter();
                                        page.scroll_to_top();
                                        cx.notify();
                                    }
                                });
                            }),
                    );
                }
                menu
            });
        let toolbar = h_flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(chips)
            .child(sort_menu);
        // Custom file collections strip (`files.collections.*`, `F-CORE-133`): lets users filter
        // by collection, delete a collection, or create a new one.
        let collections_bar = (section != FilesSection::Deleted
            && (!self.collections.is_empty() || !self.fixtures.sample))
            .then(|| {
                let on_fill = crate::theme::avatar_foreground();
                let active_col = self.active_collection.clone();
                let this_new = cx.weak_entity();
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(div().text_xs().text_color(dim).child("Collections:"))
                    .children(self.collections.iter().enumerate().map(|(ix, col)| {
                        let cid = col.id.clone();
                        let cid_del = col.id.clone();
                        let active = active_col.as_deref() == Some(col.id.as_str());
                        let label = format!("{} ({})", col.name, col.file_ids.len());
                        h_flex()
                            .id(("files-collection", ix))
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .border_1()
                            .text_xs()
                            .cursor_pointer()
                            .when(active, |c| {
                                c.border_color(fill).bg(fill).text_color(on_fill)
                            })
                            .when(!active, |c| {
                                c.border_color(border).hover(move |c| c.bg(hover))
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active_collection =
                                    if this.active_collection.as_deref() == Some(cid.as_str()) {
                                        None
                                    } else {
                                        Some(cid.clone())
                                    };
                                this.fetch(cx);
                                this.refilter();
                                this.scroll_to_top();
                                cx.notify();
                            }))
                            .when(active, |pill| {
                                pill.child(
                                    div()
                                        .id(("files-collection-del", ix))
                                        .debug_selector(move || {
                                            format!("files-collection-del-{ix}")
                                        })
                                        .pl_1()
                                        .cursor_pointer()
                                        .child("\u{2715}")
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.active_collection = None;
                                            cx.emit(FilesPageEvent::DeleteCollection {
                                                collection_id: cid_del.clone(),
                                            });
                                            this.refilter();
                                            this.scroll_to_top();
                                            cx.notify();
                                        })),
                                )
                            })
                    }))
                    .child(
                        Button::new("files-collection-new")
                            .ghost()
                            .with_size(Size::XSmall)
                            .icon(IconName::Plus)
                            .label("New collection")
                            .on_click(move |_, window, cx| {
                                open_new_collection_dialog(this_new.clone(), window, cx);
                            }),
                    )
            });
        let sources = self.sources_for_view();
        let failed_error =
            sources
                .iter()
                .find_map(|source| match &self.rows[source.index()].load {
                    Load::Failed(error) => Some(error.as_str()),
                    _ => None,
                });
        let any_loading = sources
            .iter()
            .any(|source| matches!(self.rows[source.index()].load, Load::Loading));
        let all_sources_empty = sources
            .iter()
            .all(|source| self.rows[source.index()].files.is_empty());
        let error = failed_error.map(|error| Self::error_row(error, cx));
        let has_controls =
            section != FilesSection::Deleted || collections_bar.is_some() || error.is_some();
        let controls = has_controls.then(|| {
            centered(
                v_flex()
                    .gap_3()
                    .pb_3()
                    .when(section != FilesSection::Deleted, |col| col.child(toolbar))
                    .children(collections_bar)
                    .children(error),
            )
        });
        let row_count = if section == FilesSection::Deleted {
            self.shown_deleted.len()
        } else {
            self.shown.len()
        };
        let body: AnyElement = if section == FilesSection::Deleted && row_count == 0 {
            let (title, line) = section.empty_state();
            state_block(Some(title), line, fg, dim).into_any_element()
        } else if section != FilesSection::Deleted && row_count == 0 {
            if any_loading {
                state_block(None, "Loading…", fg, dim).into_any_element()
            } else if failed_error.is_some() && all_sources_empty {
                // The error row stands in for a page that never loaded.
                div().into_any_element()
            } else if self.chip != FilesChip::All
                || !self.query.is_empty()
                || self.active_collection.is_some()
            {
                state_block(Some("No matches"), "Try another search or filter.", fg, dim)
                    .into_any_element()
            } else {
                let (title, line) = section.empty_state();
                state_block(Some(title), line, fg, dim).into_any_element()
            }
        } else {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .rounded_lg()
                .border_1()
                .border_color(border)
                .overflow_hidden()
                .child(
                    uniform_list(
                        "files-page-list",
                        row_count,
                        cx.processor(|this, range: Range<usize>, _, cx| {
                            this.render_rows(range, cx)
                        }),
                    )
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .track_scroll(&self.scroll_handle),
                )
                .into_any_element()
        };
        v_flex()
            .size_full()
            .text_sm()
            .text_color(fg)
            .child(centered(header))
            .children(controls)
            .child(centered_fill(body))
    }
}

/// `content` in the page's centered column.
fn centered(content: impl IntoElement) -> Div {
    h_flex()
        .flex_none()
        .w_full()
        .justify_center()
        .child(div().w_full().max_w(px(COLUMN_WIDTH)).px_6().child(content))
}

/// `content` in the page's centered column, filling the remaining viewport height for
/// virtualized scrolling.
fn centered_fill(content: impl IntoElement) -> Div {
    h_flex().flex_1().min_h_0().w_full().justify_center().child(
        v_flex()
            .h_full()
            .w_full()
            .max_w(px(COLUMN_WIDTH))
            .px_6()
            .pb_6()
            .child(content),
    )
}

/// A centered empty or loading state: an optional bold title over a muted line.
fn state_block(title: Option<&'static str>, line: &'static str, fg: Hsla, dim: Hsla) -> Div {
    v_flex()
        .items_center()
        .gap_1()
        .py_16()
        .children(title.map(|title| {
            div()
                .font_weight(FontWeight::BOLD)
                .text_color(fg)
                .child(title)
        }))
        .child(div().text_color(dim).child(line))
}

impl FilesPage {
    /// Snapshot visible files for a popped-out Files browser window (`F-COLLAB-127`, `F-SHELL-150`).
    pub fn snapshot_for_popout(&self) -> Vec<(String, String, Option<String>)> {
        if self.section == FilesSection::Deleted {
            return self
                .deleted
                .iter()
                .filter(|d| self.query.is_empty() || d.title.to_lowercase().contains(&self.query))
                .map(|item| {
                    let kind_label = match item.file_type.as_str() {
                        "quip" => "Canvas",
                        "list" => "List",
                        other if !other.is_empty() => other,
                        _ => "File",
                    };
                    let meta = if item.date_delete > 0 {
                        format!("{kind_label} · Deleted {}", file_day(item.date_delete))
                    } else {
                        kind_label.to_owned()
                    };
                    (item.title.clone(), meta, None)
                })
                .collect();
        }
        self.shown
            .iter()
            .filter_map(|&(source, ix)| {
                let rows = &self.rows[source.index()];
                let file = rows.files.get(ix)?;
                let meta = rows.meta.get(ix).map(|s| s.to_string()).unwrap_or_default();
                let url = file.permalink.clone().or_else(|| file.url_private.clone());
                Some((display_name(file).to_owned(), meta, url))
            })
            .collect()
    }

    /// Snapshot known Slack List `(file_id, title)` pairs for the "Add to list" message action (`F-COLLAB-231`).
    pub fn known_lists(&self) -> Vec<(String, String)> {
        self.rows[Source::Workspace.index()]
            .files
            .iter()
            .filter(|f| f.filetype.as_deref() == Some("list"))
            .map(|f| (f.id.to_string(), display_name(f).to_owned()))
            .collect()
    }
}

struct SingleInputDialog {
    title: &'static str,
    placeholder: &'static str,
    width: f32,
    cancel_id: &'static str,
    create_id: &'static str,
    empty_fallback: Option<&'static str>,
    templates: &'static [(&'static str, &'static str)],
}

fn open_single_input_dialog(
    page: gpui_kit::gpui::WeakEntity<FilesPage>,
    spec: SingleInputDialog,
    make_event: impl Fn(String) -> FilesPageEvent + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::gpui::Focusable as _;
    let input_state = cx.new(|cx| InputState::new(window, cx).placeholder(spec.placeholder));
    let initial_focus = input_state.read(cx).focus_handle(cx);
    let make_event = std::rc::Rc::new(make_event);
    crate::ui::open_dialog_focused(window, cx, initial_focus, move |dialog, _, cx| {
        let theme = cx.theme();
        let (bg, muted) = (theme.background, theme.muted_foreground);
        let input_c = input_state.clone();
        let page_c = page.clone();
        let make_event = make_event.clone();
        let template_strip = (!spec.templates.is_empty()).then(|| {
            v_flex()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("Start from a template"),
                )
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .children(spec.templates.iter().map(|&(label, preset)| {
                            let ns = input_state.clone();
                            Button::new(SharedString::from(format!("files-list-tpl-{label}")))
                                .outline()
                                .with_size(Size::XSmall)
                                .label(label)
                                .on_click(move |_, window, cx| {
                                    ns.update(cx, |st, cx| {
                                        st.set_value(preset.to_owned(), window, cx);
                                    });
                                })
                        })),
                )
        });
        dialog.title(spec.title).w(px(spec.width)).child(
            v_flex()
                .gap_3()
                .p_4()
                .children(template_strip)
                .child(
                    crate::ui::forms::single_line_input_box(&input_state, cx)
                        .debug_selector(|| "files-single-input".to_owned())
                        .bg(bg),
                )
                .child(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            crate::ui::forms::form_button(
                                Button::new(spec.cancel_id).outline().label("Cancel"),
                                cx,
                            )
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            crate::ui::forms::form_button(
                                Button::new(spec.create_id).primary().label("Create"),
                                cx,
                            )
                            .debug_selector(move || spec.create_id.to_owned())
                            .on_click(move |_, window, cx| {
                                let raw = input_c.read(cx).value().trim().to_owned();
                                let value = if raw.is_empty() {
                                    match spec.empty_fallback {
                                        Some(default) => default.to_owned(),
                                        None => return,
                                    }
                                } else {
                                    raw
                                };
                                window.close_dialog(cx);
                                let _ = page_c.update(cx, |_, cx| {
                                    cx.emit(make_event(value));
                                });
                            }),
                        ),
                ),
        )
    });
}

fn open_new_canvas_dialog(
    page: gpui_kit::gpui::WeakEntity<FilesPage>,
    window: &mut Window,
    cx: &mut App,
) {
    open_single_input_dialog(
        page,
        SingleInputDialog {
            title: "Create standalone canvas",
            placeholder: "Canvas title (e.g. Launch runbook)",
            width: 380.,
            cancel_id: "files-new-canvas-cancel",
            create_id: "files-new-canvas-create",
            empty_fallback: Some("Untitled canvas"),
            templates: &[],
        },
        |title| FilesPageEvent::CreateCanvas { title },
        window,
        cx,
    );
}

fn open_new_list_dialog(
    page: gpui_kit::gpui::WeakEntity<FilesPage>,
    window: &mut Window,
    cx: &mut App,
) {
    const TEMPLATES: [(&str, &str); 4] = [
        ("Project tracker", "Project tracker"),
        ("Bug triage", "Bug triage"),
        ("Launch checklist", "Launch checklist"),
        ("Feedback tracker", "Customer feedback"),
    ];
    open_single_input_dialog(
        page,
        SingleInputDialog {
            title: "Create list",
            placeholder: "List name (e.g. Q4 release checklist)",
            width: 420.,
            cancel_id: "files-new-list-cancel",
            create_id: "files-new-list-create",
            empty_fallback: None,
            templates: &TEMPLATES,
        },
        |name| FilesPageEvent::CreateList { name },
        window,
        cx,
    );
}

fn open_new_collection_dialog(
    page: gpui_kit::gpui::WeakEntity<FilesPage>,
    window: &mut Window,
    cx: &mut App,
) {
    open_single_input_dialog(
        page,
        SingleInputDialog {
            title: "Create file collection",
            placeholder: "Collection name (e.g. Design specs)",
            width: 380.,
            cancel_id: "files-col-cancel",
            create_id: "files-col-create",
            empty_fallback: None,
            templates: &[],
        },
        |name| FilesPageEvent::CreateCollection { name },
        window,
        cx,
    );
}

/// Shared page state passed to [`file_row`] for rendering each file row.
struct FileRowCtx<'a> {
    self_user: &'a UserId,
    favorites: &'a HashSet<String>,
    saved_files: &'a HashSet<String>,
    has_collections: bool,
    page: gpui_kit::gpui::WeakEntity<FilesPage>,
}

/// One file: type tile, bold name, and the "<owner> · Created <when>" line; opens canvases and
/// lists in their native readers (other files in the browser), offers star/collection toggles
/// (`F-CORE-133`), "Save for later" (`F-CORE-157`), and "Delete file" on user-owned files (`F-CORE-130`).
fn file_row(
    file: &File,
    meta: &SharedString,
    divided: bool,
    row_ctx: &FileRowCtx<'_>,
    cx: &App,
) -> Stateful<Div> {
    let self_user = row_ctx.self_user;
    let starred = row_ctx.favorites.contains(file.id.as_str());
    let is_saved = row_ctx.saved_files.contains(file.id.as_str());
    let has_collections = row_ctx.has_collections;
    let page = row_ctx.page.clone();
    let theme = cx.theme();
    let (icon, tile) = file_icon(file, cx);
    let file_id = file.id.to_string();
    let file_title = display_name(file).to_owned();
    let is_own = file.user.as_ref() == Some(self_user);
    let is_canvas = file.filetype.as_deref() == Some("quip");
    let is_list = file.filetype.as_deref() == Some("list");

    let page_star = page.clone();
    let fid_star = file_id.clone();
    let star_btn = Button::new(SharedString::from(format!("files-star-{file_id}")))
        .debug_selector(|| format!("files-star-{file_id}"))
        .ghost()
        .with_size(Size::XSmall)
        .icon(IconName::Star)
        .tooltip(if starred { "Unstar file" } else { "Star file" })
        .when(starred, |b| b.text_color(theme.warning))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = page_star.update(cx, |p, cx| {
                let now_starred = p.toggle_favorite_local(&fid_star, cx);
                cx.emit(FilesPageEvent::ToggleFavorite {
                    file_id: fid_star.clone(),
                    collection_id: None,
                    starred: now_starred,
                });
            });
        });

    let collection_btn = has_collections.then(|| {
        let page_col = page.clone();
        let fid_col = file_id.clone();
        Button::new(SharedString::from(format!("files-col-menu-{file_id}")))
            .debug_selector(|| format!("files-col-menu-{file_id}"))
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::FolderPlus)
            .tooltip("Add to collection")
            .dropdown_menu(move |mut menu, _, cx| {
                let cols: Vec<(String, String, bool)> = page_col
                    .upgrade()
                    .map(|p| {
                        p.read(cx)
                            .collections
                            .iter()
                            .map(|c| {
                                (
                                    c.id.clone(),
                                    c.name.clone(),
                                    c.file_ids.iter().any(|id| id == &fid_col),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for (cid, name, in_col) in cols {
                    let page_col = page_col.clone();
                    let fid_col = fid_col.clone();
                    menu = menu.item(PopupMenuItem::new(name).checked(in_col).on_click(
                        move |_, _, cx| {
                            let _ = page_col.update(cx, |_, cx| {
                                cx.emit(FilesPageEvent::ToggleFavorite {
                                    file_id: fid_col.clone(),
                                    collection_id: Some(cid.clone()),
                                    starred: !in_col,
                                });
                            });
                        },
                    ));
                }
                menu
            })
    });

    let page_save = page.clone();
    let fid_save = file_id.clone();
    let title_save = file_title.clone();
    let save_btn = Button::new(SharedString::from(format!("files-save-{file_id}")))
        .debug_selector(|| format!("files-save-{file_id}"))
        .ghost()
        .with_size(Size::XSmall)
        .icon(if is_saved {
            IconName::BookmarkCheck
        } else {
            IconName::Bookmark
        })
        .tooltip(if is_saved {
            "Remove from saved items"
        } else {
            "Save file for later"
        })
        .when(is_saved, |b| b.text_color(theme.link))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = page_save.update(cx, |p, cx| {
                if p.saved_files.remove(&fid_save) {
                    cx.emit(FilesPageEvent::UnsaveFile {
                        file_id: fid_save.clone(),
                        name: title_save.clone(),
                    });
                } else {
                    p.saved_files.insert(fid_save.clone());
                    cx.emit(FilesPageEvent::SaveFile {
                        file_id: fid_save.clone(),
                        name: title_save.clone(),
                    });
                }
                cx.notify();
            });
        });
    let delete_btn = is_own.then(|| {
        let page_del = page.clone();
        let fid_del = file_id.clone();
        let title_del = file_title.clone();
        Button::new(SharedString::from(format!("files-del-{file_id}")))
            .debug_selector(|| format!("files-del-{file_id}"))
            .ghost()
            .with_size(Size::XSmall)
            .icon(IconName::Trash)
            .tooltip("Delete file")
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = page_del.update(cx, |_, cx| {
                    cx.emit(FilesPageEvent::DeleteFile {
                        file_id: fid_del.clone(),
                        name: title_del.clone(),
                    });
                });
            })
    });
    let row = h_flex()
        .id(SharedString::from(format!("files-row-{}", file.id)))
        .debug_selector(|| format!("files-row-{}", file.id))
        .w_full()
        .h(px(FILE_ROW_HEIGHT))
        .items_center()
        .gap_3()
        .px_3()
        .when(divided, |row| row.border_t_1().border_color(theme.border))
        .child(
            div()
                .size(px(32.))
                .flex_none()
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .bg(tile)
                .child(
                    Icon::new(icon)
                        .text_color(crate::theme::avatar_foreground())
                        .size(px(18.)),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::BOLD)
                        .child(display_name(file).to_owned()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(meta.clone()),
                ),
        )
        .child(star_btn)
        .children(collection_btn)
        .child(save_btn)
        .children(delete_btn);
    if is_canvas {
        let hover = theme.accent;
        let fid_canvas = file_id.clone();
        return row
            .cursor_pointer()
            .hover(move |row| row.bg(hover))
            .on_click(move |_, _, cx| {
                let _ = page.update(cx, |_, cx| {
                    cx.emit(FilesPageEvent::OpenCanvas {
                        file_id: fid_canvas.clone(),
                    });
                });
            });
    }
    if is_list {
        let hover = theme.accent;
        let fid_list = file_id.clone();
        return row
            .cursor_pointer()
            .hover(move |row| row.bg(hover))
            .on_click(move |_, _, cx| {
                let _ = page.update(cx, |_, cx| {
                    cx.emit(FilesPageEvent::OpenList {
                        file_id: fid_list.clone(),
                    });
                });
            });
    }
    if crate::files::is_pdf(file) && crate::files::download_url(file).is_some() {
        let hover = theme.accent;
        let fid_pdf = file.id.clone();
        return row
            .cursor_pointer()
            .hover(move |row| row.bg(hover))
            .on_click(move |_, _, cx| {
                let _ = page.update(cx, |p, cx| {
                    let found = p.rows[p.section.source().index()]
                        .files
                        .iter()
                        .find(|f| f.id == fid_pdf)
                        .or_else(|| {
                            p.rows
                                .iter()
                                .flat_map(|r| r.files.iter())
                                .find(|f| f.id == fid_pdf)
                        })
                        .cloned();
                    if let Some(pdf_file) = found {
                        cx.emit(FilesPageEvent::OpenPdf {
                            file: Box::new(pdf_file),
                        });
                    }
                });
            });
    }
    match safe_file_external_url(file) {
        Some(link) => {
            let hover = theme.accent;
            row.cursor_pointer()
                .hover(move |row| row.bg(hover))
                .on_click(move |_, _, cx| cx.open_url(&link))
        }
        None => row,
    }
}

/// First external URL on `file` allowed by the default protocol allowlist, rejecting unsafe
/// schemes such as `file:`, `smb:`, or `javascript:` before calling `cx.open_url`.
fn safe_file_external_url(file: &File) -> Option<String> {
    [
        file.permalink.as_deref(),
        file.url_private_download.as_deref(),
        file.url_private.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find(|url| crate::zoom::is_protocol_allowed(url, crate::zoom::DEFAULT_PROTOCOL_ALLOWLIST))
    .map(str::to_owned)
}

/// The name Slack shows for a file: its title (a canvas's name, an upload's title), else its
/// file name, else its id.
fn display_name(file: &File) -> &str {
    [file.title.as_deref(), file.name.as_deref()]
        .into_iter()
        .flatten()
        .find(|name| !name.is_empty())
        .unwrap_or(file.id.as_str())
}

/// The rows a page lists, as indices into `files` (in order): the page's kind, then the
/// chip - Created by you is what `me` uploaded, Shared with you everyone else's - then the
/// search, `query` (already trimmed and lowercased) against the title or file name.
fn visible_files(
    files: &[File],
    section: FilesSection,
    chip: FilesChip,
    me: &UserId,
    query: &str,
) -> Vec<usize> {
    files
        .iter()
        .enumerate()
        .filter(|(_, file)| section.holds(file))
        .filter(|(_, file)| {
            let mine = file.user.as_ref() == Some(me);
            match chip {
                FilesChip::All => true,
                FilesChip::CreatedByYou => mine,
                FilesChip::SharedWithYou => !mine,
            }
        })
        .filter(|(_, file)| {
            query.is_empty()
                || [file.title.as_deref(), file.name.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|name| name.to_lowercase().contains(query))
        })
        .map(|(index, _)| index)
        .collect()
}

/// Sort filtered `(Source, index)` entries by `sort` (newest, oldest, name A-Z, or largest first).
fn sort_visible_entries(rows: &[Rows; 2], entries: &mut [(Source, usize)], sort: FilesSort) {
    let file = |&(src, ix): &(Source, usize)| &rows[src.index()].files[ix];
    match sort {
        FilesSort::Newest => entries.sort_by(|a, b| {
            let fa = file(a);
            let fb = file(b);
            let ta = fa.created.or(fa.timestamp).unwrap_or(0);
            let tb = fb.created.or(fb.timestamp).unwrap_or(0);
            tb.cmp(&ta)
        }),
        FilesSort::Oldest => entries.sort_by(|a, b| {
            let fa = file(a);
            let fb = file(b);
            let ta = fa.created.or(fa.timestamp).unwrap_or(0);
            let tb = fb.created.or(fb.timestamp).unwrap_or(0);
            ta.cmp(&tb)
        }),
        FilesSort::Name => entries.sort_by_cached_key(|entry| {
            let f = file(entry);
            f.title
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(f.name.as_deref())
                .unwrap_or(f.id.as_str())
                .to_lowercase()
        }),
        FilesSort::Largest => entries.sort_by_key(|a| std::cmp::Reverse(file(a).size.unwrap_or(0))),
    }
}

/// Each row's muted line: "<owner> · Created <when>", the owner marked "(you)" for the
/// signed-in user; either half is left out when unknown.
fn metas(fixtures: &Fixtures, files: &[File]) -> Vec<SharedString> {
    files
        .iter()
        .map(|file| {
            let owner = file.user.as_ref().map(|user| {
                let name = fixtures.user_name(user);
                if *user == fixtures.self_user {
                    format!("{name} (you)")
                } else {
                    name.to_owned()
                }
            });
            let created = file
                .created
                .or(file.timestamp)
                .map(|secs| format!("Created {}", file_day(secs)));
            owner
                .into_iter()
                .chain(created)
                .collect::<Vec<_>>()
                .join(" · ")
                .into()
        })
        .collect()
}

/// The sample workspace's rows: every file its messages carry, newest first, each once,
/// owned and dated by its message (the fixture files carry neither), capped like a live page.
fn fixture_files(fixtures: &Fixtures) -> Vec<File> {
    let mut files: Vec<File> = fixtures
        .messages
        .values()
        .flatten()
        .flat_map(|message| {
            message.files.iter().map(move |file| File {
                user: file.user.clone().or_else(|| message.user.clone()),
                created: file.created.or_else(|| message.ts.secs()),
                ..file.clone()
            })
        })
        .collect();
    files.sort_by(|a, b| {
        b.created
            .cmp(&a.created)
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });
    let mut seen = HashSet::new();
    files.retain(|file| seen.insert(file.id.clone()));
    files.truncate(MAX_ROWS);
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "U0ME";

    fn file(id: &str, name: &str, filetype: &str, user: &str) -> File {
        File {
            id: id.into(),
            name: Some(name.to_owned()),
            filetype: Some(filetype.to_owned()),
            user: Some(user.into()),
            ..Default::default()
        }
    }

    /// The ids `visible_files` lists from a mixed set: a PDF and a list of yours, a canvas
    /// and an image (titled apart from its file name) of other people's.
    fn shown(section: FilesSection, chip: FilesChip, query: &str) -> Vec<String> {
        let files = [
            file("F1", "Q4-plan.pdf", "pdf", ME),
            file("F2", "Roadmap", "quip", "U0ALICE"),
            file("F3", "Launch tasks", "list", ME),
            File {
                title: Some("Dashboard mockup".to_owned()),
                ..file("F4", "dashboard.png", "png", "U0CARA")
            },
        ];
        visible_files(&files, section, chip, &ME.into(), query)
            .into_iter()
            .map(|index| files[index].id.to_string())
            .collect()
    }

    #[test]
    fn chips_split_the_rows_into_yours_and_everyone_elses() {
        use FilesChip::*;
        assert_eq!(shown(FilesSection::All, All, ""), ["F1", "F2", "F3", "F4"]);
        assert_eq!(shown(FilesSection::All, CreatedByYou, ""), ["F1", "F3"]);
        assert_eq!(shown(FilesSection::All, SharedWithYou, ""), ["F2", "F4"]);
    }

    #[test]
    fn pages_keep_their_kind_under_every_chip() {
        assert_eq!(shown(FilesSection::Canvases, FilesChip::All, ""), ["F2"]);
        assert!(shown(FilesSection::Canvases, FilesChip::CreatedByYou, "").is_empty());
        assert_eq!(
            shown(FilesSection::Lists, FilesChip::CreatedByYou, ""),
            ["F3"]
        );
        assert!(shown(FilesSection::Lists, FilesChip::SharedWithYou, "").is_empty());
    }

    #[test]
    fn search_matches_the_title_or_file_name_ignoring_case() {
        assert_eq!(shown(FilesSection::All, FilesChip::All, "plan"), ["F1"]);
        assert_eq!(shown(FilesSection::All, FilesChip::All, "roadmap"), ["F2"]);
        assert_eq!(shown(FilesSection::All, FilesChip::All, "mockup"), ["F4"]);
        assert_eq!(
            shown(FilesSection::All, FilesChip::All, "dashboard.png"),
            ["F4"]
        );
        // The search narrows the chip's rows, never widens them.
        assert_eq!(
            shown(FilesSection::All, FilesChip::SharedWithYou, "a"),
            ["F2", "F4"]
        );
        assert!(shown(FilesSection::All, FilesChip::All, "budget").is_empty());
    }

    #[test]
    fn sorts_visible_files_by_date_name_and_size() {
        let mut a = file("F1", "zebra.txt", "text", ME);
        a.created = Some(100);
        a.size = Some(500);
        let mut b = file("F2", "alpha.pdf", "pdf", ME);
        b.created = Some(300);
        b.size = Some(100);
        let mut c = file("F3", "middle.png", "png", ME);
        c.created = Some(200);
        c.size = Some(900);
        let rows = [
            Rows {
                files: vec![a, b, c],
                ..Default::default()
            },
            Rows::default(),
        ];

        let run = |sort| {
            let mut ix = vec![
                (Source::Workspace, 0),
                (Source::Workspace, 1),
                (Source::Workspace, 2),
            ];
            sort_visible_entries(&rows, &mut ix, sort);
            ix.into_iter()
                .map(|(s, i)| rows[s.index()].files[i].id.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(run(FilesSort::Newest), ["F2", "F3", "F1"]);
        assert_eq!(run(FilesSort::Oldest), ["F1", "F3", "F2"]);
        assert_eq!(run(FilesSort::Name), ["F2", "F3", "F1"]);
        assert_eq!(run(FilesSort::Largest), ["F3", "F1", "F2"]);
    }

    #[gpui_kit::gpui::test]
    fn files_page_sections_extras_favorites_and_dialogs_emit_expected_events(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::component::WindowExt as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let me = fx.self_user.clone();
        let fx_arc = Arc::new(fx);

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let page_slot: Rc<RefCell<Option<Entity<FilesPage>>>> = Rc::new(RefCell::new(None));
        let page_slot_in = page_slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = FilesPage::new(fx_arc, window, cx);
            cx.subscribe(&page, move |_, _, ev: &FilesPageEvent, _| {
                let tag = match ev {
                    FilesPageEvent::Load(_) => "load",
                    FilesPageEvent::LoadExtras => "load_extras",
                    FilesPageEvent::SaveFile { .. } => "save",
                    FilesPageEvent::UnsaveFile { .. } => "unsave",
                    FilesPageEvent::DeleteFile { .. } => "delete",
                    FilesPageEvent::ToggleFavorite { .. } => "fav",
                    FilesPageEvent::CreateCollection { .. } => "create_col",
                    FilesPageEvent::DeleteCollection { .. } => "delete_col",
                    FilesPageEvent::RestoreFile { .. } => "restore",
                    FilesPageEvent::OpenCanvas { .. } => "open_canvas",
                    FilesPageEvent::OpenList { .. } => "open_list",
                    FilesPageEvent::OpenPdf { .. } => "open_pdf",
                    FilesPageEvent::CreateCanvas { .. } => "create_canvas",
                    FilesPageEvent::CreateList { .. } => "create_list",
                    FilesPageEvent::PopOut => "popout",
                };
                ev_sub.borrow_mut().push(tag);
            })
            .detach();
            *page_slot_in.borrow_mut() = Some(page.clone());
            gpui_kit::base::Root::new(page, window, cx)
        });
        let page = page_slot.borrow_mut().take().expect("mounted FilesPage");

        let mut f_pdf = file("F0PDF", "roadmap.pdf", "pdf", me.as_str());
        f_pdf.url_private_download =
            Some("https://files.slack.com/files-pri/T1/roadmap.pdf".into());
        let f_can = file("F0CAN", "Spec", "quip", me.as_str());
        let f_list = file("F0LIST", "Tasks", "list", me.as_str());

        // 1. Land files, error fallback, extras, favorites, remove & restore across sections.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.land(
                    &Source::Workspace.filter(),
                    &Err("network timeout".into()),
                    cx,
                );
            });
            let _ = window.draw(cx);
            page.update(cx, |p, cx| {
                p.land(
                    &Source::Workspace.filter(),
                    &Ok(vec![f_pdf.clone(), f_can.clone(), f_list.clone()]),
                    cx,
                );
                p.land(&Source::Canvases.filter(), &Ok(vec![f_can.clone()]), cx);
                p.set_extras(
                    Some(vec!["F0PDF".into()]),
                    Some(vec![FileCollection {
                        id: "Fc01".into(),
                        name: "Specs".into(),
                        file_ids: vec!["F0PDF".into()],
                        ..Default::default()
                    }]),
                    Some(vec![DeletedFile {
                        id: "F0DEL".into(),
                        title: "Archived Canvas".into(),
                        ..Default::default()
                    }]),
                    cx,
                );
                assert!(p.toggle_favorite_local("F0CAN", cx));
                assert!(!p.toggle_favorite_local("F0CAN", cx));
            });
            let _ = window.draw(cx);
        });

        let section_cases: &[(FilesSection, &[&str])] = &[
            (FilesSection::Canvases, &["F0CAN"]),
            (FilesSection::Lists, &["F0LIST"]),
            (FilesSection::Starred, &["F0PDF"]),
            (FilesSection::Deleted, &["F0PDF", "F0CAN", "F0LIST"]),
            (FilesSection::All, &["F0PDF", "F0CAN", "F0LIST"]),
        ];
        for &(section, expected_ids) in section_cases {
            vcx.update(|window, cx| {
                page.update(cx, |p, cx| p.show_section(section, window, cx));
                let _ = window.draw(cx);
                let p = page.read(cx);
                let visible_ids: Vec<&str> = p
                    .shown
                    .iter()
                    .map(|&(src, ix)| p.rows[src.index()].files[ix].id.as_str())
                    .collect();
                assert_eq!(
                    visible_ids, expected_ids,
                    "show_section({section:?}) must filter visible files"
                );
            });
        }
        assert!(
            events.borrow().contains(&"load"),
            "switching sections in live mode must emit FilesPageEvent::Load"
        );

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.collections = vec![FileCollection {
                    id: "COL1".into(),
                    name: "Specs".into(),
                    emoji: String::new(),
                    file_ids: vec!["F0CAN".into()],
                }];
                p.refilter();
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        events.borrow_mut().clear();
        let col_menu_pt = vcx
            .debug_bounds("files-col-menu-F0PDF")
            .expect("files-col-menu-F0PDF must render when collections exist")
            .center();
        vcx.simulate_click(col_menu_pt, gpui::Modifiers::default());
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();
        assert!(
            events.borrow().contains(&"fav"),
            "choosing collection from files-col-menu must emit ToggleFavorite; got {:?}",
            events.borrow()
        );

        events.borrow_mut().clear();
        for (sel, expected_ev) in [
            ("files-star-F0PDF", "fav"),
            ("files-save-F0PDF", "save"),
            ("files-del-F0PDF", "delete"),
            ("files-row-F0PDF", "open_pdf"),
            ("files-row-F0CAN", "open_canvas"),
            ("files-row-F0LIST", "open_list"),
        ] {
            let pt = vcx
                .debug_bounds(sel)
                .unwrap_or_else(|| panic!("FilesPage control {sel:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui::Modifiers::default());
            vcx.run_until_parked();
            assert!(
                events.borrow().contains(&expected_ev),
                "clicking {sel:?} must emit {expected_ev}, got {:?}",
                events.borrow()
            );
        }

        // 2. Popout snapshot, remove_file & mark_restored mutate visible rows.
        vcx.update(|window, cx| {
            let snap = page.read(cx).snapshot_for_popout();
            assert!(!snap.is_empty());
            page.update(cx, |p, cx| {
                p.remove_file("F0PDF", cx);
                p.mark_restored("F0DEL", cx);
            });
            let _ = window.draw(cx);
            assert!(page.read(cx).deleted.is_empty());
            assert!(
                !page.read(cx).rows[Source::Workspace.index()]
                    .files
                    .iter()
                    .any(|f| f.id.as_str() == "F0PDF")
            );
        });

        // 3. Single-input dialogs (New Canvas, New List, New Collection) mount, accept input,
        //    close on Create click, and emit the exact creation event.
        type DialogOpener = fn(gpui_kit::WeakEntity<FilesPage>, &mut Window, &mut App);
        let dlg_cases: &[(DialogOpener, &str, &str)] = &[
            (
                open_new_canvas_dialog,
                "files-new-canvas-create",
                "create_canvas",
            ),
            (open_new_list_dialog, "files-new-list-create", "create_list"),
            (open_new_collection_dialog, "files-col-create", "create_col"),
        ];
        for &(open_fn, btn_id, expected_ev) in dlg_cases {
            vcx.update(|window, cx| {
                events.borrow_mut().clear();
                open_fn(page.downgrade(), window, cx);
                let _ = window.draw(cx);
                assert!(
                    window.has_active_dialog(cx),
                    "dialog for {btn_id} must open"
                );
            });
            let input_pt = vcx
                .debug_bounds("files-single-input")
                .expect("dialog input must render")
                .center();
            vcx.simulate_click(input_pt, gpui_kit::Modifiers::default());
            vcx.simulate_input("Q4 Launch");
            vcx.run_until_parked();
            let pt = vcx
                .debug_bounds(btn_id)
                .unwrap_or_else(|| panic!("Create button {btn_id:?} must render"))
                .center();
            vcx.simulate_click(pt, gpui_kit::Modifiers::default());
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                assert!(
                    !window.has_active_dialog(cx),
                    "dialog for {btn_id} must close on submit"
                );
                assert!(
                    events.borrow().contains(&expected_ev),
                    "submitting {btn_id} must emit {expected_ev}, got {:?}",
                    events.borrow()
                );
            });
        }
    }

    #[gpui_kit::gpui::test]
    fn files_page_clear_for_workspace_and_show_section_reset_filters_and_search(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let fx = Arc::new(crate::fixtures::load());
        let fx_init = fx.clone();
        let page_slot: std::rc::Rc<std::cell::RefCell<Option<Entity<FilesPage>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let page_in = page_slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = FilesPage::new(fx_init, window, cx);
            *page_in.borrow_mut() = Some(page.clone());
            gpui_kit::base::Root::new(page, window, cx)
        });
        let page = page_slot.borrow_mut().take().expect("mounted FilesPage");

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.show_section(FilesSection::Canvases, window, cx);
                p.chip = FilesChip::CreatedByYou;
                p.active_collection = Some("COL1".into());
                p.query = "spec".into();
                p.search
                    .update(cx, |state, cx| state.set_value("spec", window, cx));

                // Switching section clears active_collection, chip, query, and search input.
                p.show_section(FilesSection::Lists, window, cx);
                assert_eq!(p.section, FilesSection::Lists);
                assert_eq!(p.chip, FilesChip::All);
                assert_eq!(p.active_collection, None);
                assert!(p.query.is_empty());
                assert!(p.search.read(cx).value().is_empty());

                // Dirty state again, then switch workspace: everything resets to All / empty.
                p.chip = FilesChip::SharedWithYou;
                p.active_collection = Some("COL2".into());
                p.query = "roadmap".into();
                p.search
                    .update(cx, |state, cx| state.set_value("roadmap", window, cx));
                p.clear_for_workspace(fx.clone(), window, cx);
                assert_eq!(p.section, FilesSection::All);
                assert_eq!(p.chip, FilesChip::All);
                assert_eq!(p.active_collection, None);
                assert!(p.query.is_empty());
                assert!(p.search.read(cx).value().is_empty());
            });
        });
    }

    #[gpui_kit::gpui::test]
    fn files_page_starred_and_collections_merge_canvases_deleted_popout_and_save_toggle(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let me = fx.self_user.clone();
        let fx_arc = Arc::new(fx);

        let events: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let ev_sub = events.clone();
        let page_slot: Rc<RefCell<Option<Entity<FilesPage>>>> = Rc::new(RefCell::new(None));
        let page_in = page_slot.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = FilesPage::new(fx_arc, window, cx);
            cx.subscribe(&page, move |_, _, ev: &FilesPageEvent, _| match ev {
                FilesPageEvent::Load(f) => ev_sub
                    .borrow_mut()
                    .push(format!("load:{}", f.types.as_deref().unwrap_or("all"))),
                FilesPageEvent::SaveFile { file_id, .. } => {
                    ev_sub.borrow_mut().push(format!("save:{file_id}"));
                }
                FilesPageEvent::UnsaveFile { file_id, .. } => {
                    ev_sub.borrow_mut().push(format!("unsave:{file_id}"));
                }
                _ => {}
            })
            .detach();
            *page_in.borrow_mut() = Some(page.clone());
            gpui_kit::base::Root::new(page, window, cx)
        });
        let page = page_slot.borrow_mut().take().expect("mounted FilesPage");

        let f_ws = file("F0WS", "Spec.pdf", "pdf", me.as_str());
        let f_shared = file("F0DUP", "Shared Canvas", "quip", me.as_str());
        let f_canvas_only = file("F0CAN", "Standalone Canvas", "quip", me.as_str());

        // P1-2 & P1-3: Partial extras preserve prior fields; Starred merges & deduplicates
        // Workspace + Canvases and fetches both sources when stale.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.land(
                    &Source::Workspace.filter(),
                    &Ok(vec![f_ws.clone(), f_shared.clone()]),
                    cx,
                );
                p.land(
                    &Source::Canvases.filter(),
                    &Ok(vec![f_shared.clone(), f_canvas_only.clone()]),
                    cx,
                );
                p.set_extras(
                    Some(vec!["F0WS".into(), "F0DUP".into(), "F0CAN".into()]),
                    Some(vec![FileCollection {
                        id: "COL1".into(),
                        name: "Mixed".into(),
                        file_ids: vec!["F0WS".into(), "F0CAN".into()],
                        ..Default::default()
                    }]),
                    Some(vec![
                        DeletedFile {
                            id: "FDEL1".into(),
                            title: "Old Runbook".into(),
                            file_type: "quip".into(),
                            date_delete: 1_700_000_000,
                        },
                        DeletedFile {
                            id: "FDEL2".into(),
                            title: "Old Checklist".into(),
                            file_type: "list".into(),
                            date_delete: 0,
                        },
                    ]),
                    cx,
                );
                // Partial failure update: None preserves favorites & deleted!
                p.set_extras(None, None, None, cx);
                assert_eq!(p.favorites.len(), 3);
                assert_eq!(p.collections.len(), 1);
                assert_eq!(p.deleted.len(), 2);

                events.borrow_mut().clear();
                p.show_section(FilesSection::Starred, window, cx);
            });
            let _ = window.draw(cx);
            let p = page.read(cx);
            let ids: Vec<&str> = p
                .shown
                .iter()
                .map(|&(src, ix)| p.rows[src.index()].files[ix].id.as_str())
                .collect();
            assert_eq!(
                ids,
                vec!["F0WS", "F0DUP", "F0CAN"],
                "Starred must include canvas-only rows and deduplicate shared rows"
            );
        });
        vcx.run_until_parked();
        let evs = events.borrow();
        assert!(
            evs.iter().any(|e| e == "load:all") && evs.iter().any(|e| e == "load:canvas"),
            "Starred must fetch both Workspace and Canvases when stale: {evs:?}"
        );
        drop(evs);

        // P1-4: Deleted section snapshot_for_popout returns filtered deleted rows, not active files.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.show_section(FilesSection::Deleted, window, cx);
                p.query = "runbook".into();
            });
            let snap = page.read(cx).snapshot_for_popout();
            assert_eq!(snap.len(), 1);
            assert_eq!(snap[0].0, "Old Runbook");
            assert!(snap[0].1.starts_with("Canvas · Deleted"));
            assert_eq!(snap[0].2, None);
        });

        // P1-5: Save button toggles between SaveFile and UnsaveFile and reflects `replace_saved_files`.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.show_section(FilesSection::All, window, cx);
                p.replace_saved_files(HashSet::from(["F0WS".to_owned()]), cx);
            });
            let _ = window.draw(cx);
        });
        events.borrow_mut().clear();
        let save_pt = vcx
            .debug_bounds("files-save-F0WS")
            .expect("files-save-F0WS button")
            .center();
        vcx.simulate_click(save_pt, ::gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            *events.borrow(),
            vec!["unsave:F0WS".to_owned()],
            "clicking save on an already-saved file must emit UnsaveFile"
        );
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        events.borrow_mut().clear();
        let save_pt2 = vcx
            .debug_bounds("files-save-F0WS")
            .expect("files-save-F0WS button after unsave")
            .center();
        vcx.simulate_click(save_pt2, ::gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            *events.borrow(),
            vec!["save:F0WS".to_owned()],
            "clicking save again must emit SaveFile"
        );
    }

    #[::gpui::test]
    fn files_page_mark_restored_invalidates_fresh_and_remove_file_prunes_extras(
        cx: &mut ::gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let fx = Arc::new(fx);

        let loads = std::rc::Rc::new(std::cell::RefCell::new(Vec::<FilesFilter>::new()));
        let loads_sub = loads.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = FilesPage::new(fx, window, cx);
            cx.subscribe(&page, move |_, _, event, _| {
                if let FilesPageEvent::Load(filter) = event {
                    loads_sub.borrow_mut().push(filter.clone());
                }
            })
            .detach();
            *slot.borrow_mut() = Some(page.clone());
            gpui_kit::component::Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().expect("FilesPage mounted");

        // 1. `mark_restored` removes the item from `deleted` and marks every cached source stale
        //    so switching back to All files / Canvases refetches it.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                for rows in &mut p.rows {
                    rows.fresh = true;
                }
                p.set_extras(
                    Some(vec!["F0DEL".into(), "F0KEEP".into()]),
                    Some(vec![FileCollection {
                        id: "COL1".into(),
                        name: "Docs".into(),
                        file_ids: vec!["F0DEL".into(), "F0KEEP".into()],
                        ..Default::default()
                    }]),
                    Some(vec![DeletedFile {
                        id: "F0RES".into(),
                        title: "Restored Doc".into(),
                        file_type: "quip".into(),
                        date_delete: 1_700_000_000,
                    }]),
                    cx,
                );
                p.replace_saved_files(HashSet::from(["F0DEL".to_owned(), "F0KEEP".to_owned()]), cx);
                p.show_section(FilesSection::Deleted, window, cx);
            });
        });
        vcx.run_until_parked();
        loads.borrow_mut().clear();

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.mark_restored("F0RES", cx);
                assert!(p.deleted.is_empty());
                assert!(
                    p.rows.iter().all(|r| !r.fresh),
                    "mark_restored must invalidate rows.fresh across all cached sources"
                );
                p.show_section(FilesSection::All, window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(
            loads.borrow().contains(&Source::Workspace.filter()),
            "switching back to All files after mark_restored must trigger refetch"
        );

        // 2. `remove_file` prunes `file_id` from favorites, saved_files, and every collection.
        vcx.update(|_, cx| {
            page.update(cx, |p, cx| {
                p.remove_file("F0DEL", cx);
                assert!(!p.favorites.contains("F0DEL"));
                assert!(p.favorites.contains("F0KEEP"));
                assert!(!p.saved_files.contains("F0DEL"));
                assert!(p.saved_files.contains("F0KEEP"));
                assert_eq!(p.collections[0].file_ids, vec!["F0KEEP".to_owned()]);
            });
        });
    }

    #[test]
    fn safe_file_external_url_rejects_dangerous_schemes_and_allows_https() {
        let mut bad_file = file("F_BAD1", "secret.txt", "text", ME);
        bad_file.permalink = Some("file:///etc/passwd".into());
        bad_file.url_private_download = Some("smb://attacker.invalid/share/payload".into());
        bad_file.url_private = Some("javascript:alert(1)".into());
        assert_eq!(
            safe_file_external_url(&bad_file),
            None,
            "file:, smb:, and javascript: URLs must all be rejected"
        );

        let mut mixed = file("F_MIXED", "spec.txt", "text", ME);
        mixed.permalink = Some("javascript:void(0)".into());
        mixed.url_private_download = Some("file:///Users/victim/.ssh/id_rsa".into());
        mixed.url_private = Some("https://files.slack.com/files-pri/T1-F_MIXED/spec.txt".into());
        assert_eq!(
            safe_file_external_url(&mixed).as_deref(),
            Some("https://files.slack.com/files-pri/T1-F_MIXED/spec.txt"),
            "must skip disallowed schemes and select the first safe https URL"
        );

        let mut ok = file("F_OK", "notes.md", "text", ME);
        ok.permalink = Some("https://acme.slack.com/files/U0ME/F_OK/notes.md".into());
        assert_eq!(
            safe_file_external_url(&ok).as_deref(),
            Some("https://acme.slack.com/files/U0ME/F_OK/notes.md")
        );
    }

    #[gpui_kit::gpui::test]
    fn collection_delete_click_does_not_propagate_to_parent_collection_pill(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let fx = Arc::new(fx);

        let deleted_cols = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let load_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let deleted_sub = deleted_cols.clone();
        let load_sub = load_count.clone();
        let mounted = std::rc::Rc::new(std::cell::RefCell::new(None));
        let slot = mounted.clone();
        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let page = FilesPage::new(fx, window, cx);
            cx.subscribe(&page, move |_, _, event, _| match event {
                FilesPageEvent::DeleteCollection { collection_id } => {
                    deleted_sub.borrow_mut().push(collection_id.clone());
                }
                FilesPageEvent::Load(_) => {
                    load_sub.set(load_sub.get() + 1);
                }
                _ => {}
            })
            .detach();
            *slot.borrow_mut() = Some(page.clone());
            gpui_kit::component::Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().expect("FilesPage mounted");

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                for rows in &mut p.rows {
                    rows.fresh = true;
                }
                p.set_extras(
                    None,
                    Some(vec![FileCollection {
                        id: "COL_DEL".into(),
                        name: "Specs".into(),
                        file_ids: vec!["F1".into()],
                        ..Default::default()
                    }]),
                    None,
                    cx,
                );
                p.active_collection = Some("COL_DEL".into());
                p.refilter();
                cx.notify();
            });
            let _ = window.draw(cx);
        });
        load_count.set(0);

        let del_bounds = vcx
            .debug_bounds("files-collection-del-0")
            .expect("delete icon bounds");
        vcx.simulate_click(del_bounds.center(), gpui::Modifiers::default());
        vcx.run_until_parked();

        assert_eq!(
            deleted_cols.borrow().as_slice(),
            ["COL_DEL"],
            "clicking delete icon must emit DeleteCollection"
        );
        assert_eq!(
            load_count.get(),
            0,
            "clicking delete icon must not trigger parent collection pill click"
        );
        vcx.update(|_, cx| {
            assert!(
                page.read(cx).active_collection.is_none(),
                "active_collection must stay cleared rather than being re-toggled by parent click"
            );
        });
    }

    #[gpui::test]
    fn files_page_virtualizes_200_plus_rows_and_resets_scroll_on_filter_and_workspace_change(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
        });
        let mut fx = crate::fixtures::load();
        fx.sample = false;
        let me = fx.self_user.clone();
        let fx_arc = Arc::new(fx);

        let mounted: Rc<RefCell<Option<Entity<FilesPage>>>> = Rc::new(RefCell::new(None));
        let slot = mounted.clone();
        let fx_in = fx_arc.clone();
        let win = cx.open_window(gpui::size(px(720.), px(480.)), move |window, cx| {
            let page = FilesPage::new(fx_in, window, cx);
            *slot.borrow_mut() = Some(page.clone());
            gpui_kit::base::Root::new(page, window, cx)
        });
        let page = mounted.borrow_mut().take().expect("FilesPage mounted");
        let mut vcx = gpui::VisualTestContext::from_window(win.into(), cx);

        // 200 workspace files (100 owned by `me`, 100 by U0ALICE) + 40 canvas-only files
        // (240 merged in Starred) + 220 deleted items.
        let workspace_files: Vec<File> = (0..200usize)
            .map(|i| {
                let owner = if i % 2 == 0 { me.as_str() } else { "U0ALICE" };
                let mut f = file(
                    &format!("F{i:03}"),
                    &format!("report-{i:03}.pdf"),
                    "pdf",
                    owner,
                );
                f.created = Some(2_000_000_000 - i as i64);
                f
            })
            .collect();
        let extra_canvases: Vec<File> = (200..240usize)
            .map(|i| {
                let mut f = file(
                    &format!("F{i:03}"),
                    &format!("canvas-{i:03}"),
                    "quip",
                    me.as_str(),
                );
                f.created = Some(2_000_000_000 - i as i64);
                f
            })
            .collect();
        let all_fav_ids: Vec<String> = (0..240usize).map(|i| format!("F{i:03}")).collect();
        let deleted_items: Vec<DeletedFile> = (0..220usize)
            .map(|i| DeletedFile {
                id: format!("FDEL{i:03}"),
                title: format!("Archived Canvas {i:03}"),
                file_type: "quip".into(),
                date_delete: 1_700_000_000 + i as i64,
            })
            .collect();

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.land(
                    &Source::Workspace.filter(),
                    &Ok(workspace_files.clone()),
                    cx,
                );
                p.land(&Source::Canvases.filter(), &Ok(extra_canvases), cx);
                p.set_extras(Some(all_fav_ids), None, Some(deleted_items), cx);
            });
            let _ = window.draw(cx);
        });

        // 1. All files (200 rows) virtualizes: top row renders, row 199 does not, total built << 200.
        assert!(
            vcx.debug_bounds("files-row-F000").is_some(),
            "first file row must render initially"
        );
        assert!(
            vcx.debug_bounds("files-row-F199").is_none(),
            "off-screen row 199 must be virtualized out"
        );
        let built_all = (0..200usize)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("files-row-F{i:03}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            built_all > 0 && built_all < 30,
            "expected far fewer than 200 rows built in All files, got {built_all}"
        );

        // 2. Scroll down to row 150, then filter via search query -> scroll resets to top.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.scroll_handle.scroll_to_item(150, ScrollStrategy::Top);
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("files-row-F150").is_some(),
            "scrolled-to row 150 must render"
        );
        assert!(
            vcx.debug_bounds("files-row-F000").is_none(),
            "row 0 must be virtualized out once scrolled to row 150"
        );

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.search.update(cx, |st, cx| st.focus(window, cx));
            });
        });
        vcx.simulate_keystrokes("report-");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("files-row-F000").is_some(),
            "search query change must reset scroll back to top row"
        );

        // 3. Scroll down again, then switch to Starred (240 merged rows) -> resets to top and virtualizes.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.scroll_handle.scroll_to_item(150, ScrollStrategy::Top);
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            page.update(cx, |p, cx| {
                p.show_section(FilesSection::Starred, window, cx)
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            assert_eq!(page.read(cx).shown.len(), 240);
        });
        assert!(
            vcx.debug_bounds("files-row-F000").is_some(),
            "switching to Starred must reset scroll to top"
        );
        assert!(
            vcx.debug_bounds("files-row-F239").is_none(),
            "off-screen Starred row 239 must be virtualized out"
        );

        // 4. Switch to Deleted (220 rows) -> virtualizes and scrolls cleanly, then clear_for_workspace resets to top.
        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.show_section(FilesSection::Deleted, window, cx)
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("files-deleted-row-0").is_some(),
            "first deleted row must render"
        );
        assert!(
            vcx.debug_bounds("files-deleted-row-219").is_none(),
            "off-screen deleted row 219 must be virtualized out"
        );
        let built_del = (0..220usize)
            .filter(|i| {
                vcx.debug_bounds(Box::leak(format!("files-deleted-row-{i}").into_boxed_str()))
                    .is_some()
            })
            .count();
        assert!(
            built_del > 0 && built_del < 30,
            "expected far fewer than 220 deleted rows built, got {built_del}"
        );

        vcx.update(|window, cx| {
            page.update(cx, |p, cx| {
                p.scroll_handle.scroll_to_item(150, ScrollStrategy::Top);
                cx.notify();
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
            page.update(cx, |p, cx| {
                p.clear_for_workspace(fx_arc.clone(), window, cx);
                p.land(&Source::Workspace.filter(), &Ok(workspace_files), cx);
            });
            let _ = window.draw(cx);
            let _ = window.draw(cx);
        });
        assert!(
            vcx.debug_bounds("files-row-F000").is_some(),
            "clear_for_workspace must reset scroll to top row"
        );
        assert!(
            vcx.debug_bounds("files-row-F199").is_none(),
            "off-screen row 199 must remain virtualized after workspace switch"
        );
    }
}
