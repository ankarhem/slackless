//! Editable Slack List view (`F-COLLAB-213`, `F-COLLAB-226..229`, `F-COLLAB-234..239`,
//! `F-COLLAB-248`): renders both the sample workspace's fixture list and live Slack Lists fetched
//! via `files.info` + `lists.records.list` / `slackLists.items.list` as a searchable, sortable
//! Table or Board with typed columns, inline checkbox toggling, "+ Add item", interactive detail
//! drawer editing (text, date, number, link, select, assignee, checkbox), delete item, and
//! CSV/JSON export (`docs/research/api-canvases-lists.md`).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, Size, h_flex, v_flex};
use gpui_kit::gpui::prelude::FluentBuilder as _;
use gpui_kit::gpui::{
    App, AppContext as _, Div, Entity, FocusHandle, Focusable as _, FontWeight, Global, Hsla,
    InteractiveElement as _, IntoElement as _, ListAlignment, ListOffset, ListState,
    ParentElement as _, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};
use slackless_core::api::{
    ListAccessLevel, ListCellInput, ListCellInputValue, ListMeta, SlackListCellValue,
    SlackListColumn, SlackListData, SlackListRow,
};
use slackless_core::types::{ChannelId, Message, Ts, UserId};

use crate::canvas::{OpenBrowserFn, read_only_badge};
use crate::fixtures::Fixtures;
use crate::sidebar::team_initials;
use crate::theme;

/// Layout mode for a Slack List view (`F-COLLAB-236`, `F-COLLAB-237`, `F-COLLAB-239`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ListLayout {
    #[default]
    Table,
    Board,
}

/// Single-line (`InputState`) or multi-line (`TextareaState`) backing control for an inline
/// list cell editor in the item detail drawer.
#[derive(Clone)]
enum CellEditorInput {
    SingleLine(Entity<InputState>),
    MultiLine(Entity<TextareaState>),
}

impl CellEditorInput {
    fn value(&self, cx: &App) -> String {
        match self {
            Self::SingleLine(input) => input.read(cx).value().to_string(),
            Self::MultiLine(ta) => ta.read(cx).value().to_string(),
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::SingleLine(input) => input.read(cx).focus_handle(cx).focus(window, cx),
            Self::MultiLine(ta) => ta.read(cx).focus_handle(cx).focus(window, cx),
        }
    }

    fn is_focused(&self, window: &Window, cx: &App) -> bool {
        match self {
            Self::SingleLine(input) => input.read(cx).focus_handle(cx).is_focused(window),
            Self::MultiLine(ta) => ta.read(cx).focus_handle(cx).is_focused(window),
        }
    }
}

/// Active inline cell editor state in the item detail drawer.
#[derive(Clone)]
struct EditingCell {
    row_id: String,
    col_id: String,
    input: CellEditorInput,
    error: Option<String>,
}

/// Open filterable assignee picker state inside the item detail drawer.
#[derive(Clone)]
struct AssigneePickerState {
    row_id: String,
    col_id: String,
    filter: Entity<InputState>,
    selected_ix: Option<usize>,
}

/// Optimistic in-flight cell mutation overlaid on top of the last loaded server [`SlackListData`]
/// so rapid toggles (checkbox, multi-select, assignee) compose cleanly before `Event::ListLoaded`
/// returns.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingCellEdit {
    /// Server value observed when the first in-flight edit started.
    base: Option<SlackListCellValue>,
    /// Earlier optimistic values submitted before a subsequent rapid edit, so a slightly delayed
    /// reload for click 1 does not revert click 2.
    intermediate: Vec<SlackListCellValue>,
    /// Latest expected cell value after optimistic edits.
    value: SlackListCellValue,
}

impl PendingCellEdit {
    fn is_active_for_server(&self, server_val: Option<&SlackListCellValue>) -> bool {
        if cells_equivalent(server_val, Some(&self.value)) {
            return false;
        }
        cells_equivalent(server_val, self.base.as_ref())
            || self
                .intermediate
                .iter()
                .any(|mid| cells_equivalent(server_val, Some(mid)))
    }
}

/// Overdraw in pixels for virtualized Table rows in `render_live_list`.
const LIST_TABLE_OVERDRAW: f32 = 240.;
/// Initial per-row height hint for Table `ListState` so scrollbar and scroll-reveal work before
/// off-screen rows are measured.
const LIST_TABLE_ROW_HEIGHT_HINT: f32 = 38.;
/// Overdraw in pixels for virtualized Board lane cards in `render_live_list`.
const LIST_BOARD_LANE_OVERDRAW: f32 = 240.;
/// Initial per-card height hint for Board lane `ListState`.
const LIST_BOARD_CARD_HEIGHT_HINT: f32 = 96.;

#[derive(Default, PartialEq, Eq)]
struct ListSyncMeta {
    row_ids: Vec<String>,
    query: String,
    sort: Option<(usize, bool)>,
    show_archived: bool,
}

/// Shared virtualized GPUI `ListState` + sync metadata cloned by `Rc` across renders and handlers.
#[derive(Clone)]
struct VirtualListCache {
    list_state: ListState,
    sync: Rc<std::cell::RefCell<ListSyncMeta>>,
    height_hint: f32,
}

impl VirtualListCache {
    fn new(overdraw: f32, height_hint: f32) -> Self {
        Self {
            list_state: ListState::new(0, ListAlignment::Top, px(overdraw)),
            sync: Rc::new(std::cell::RefCell::new(ListSyncMeta::default())),
            height_hint,
        }
    }

    fn sync(
        &self,
        new_ids: &[String],
        query: &str,
        sort: Option<(usize, bool)>,
        show_archived: bool,
    ) {
        let mut meta = self.sync.borrow_mut();
        let force_reset =
            meta.query != query || meta.sort != sort || meta.show_archived != show_archived;
        if !force_reset && meta.row_ids == new_ids && self.list_state.item_count() == new_ids.len()
        {
            return;
        }
        sync_list_state(
            &self.list_state,
            &meta.row_ids,
            new_ids,
            force_reset,
            self.height_hint,
        );
        meta.row_ids.clear();
        meta.row_ids.extend_from_slice(new_ids);
        if meta.query != query {
            meta.query.clear();
            meta.query.push_str(query);
        }
        meta.sort = sort;
        meta.show_archived = show_archived;
    }

    fn index_of(&self, row_id: &str) -> Option<usize> {
        self.sync
            .borrow()
            .row_ids
            .iter()
            .position(|id| id == row_id)
    }
}

/// Per-lane virtualized GPUI `ListState` cache for Board layout (shared by `Rc` across renders).
#[derive(Clone, Default)]
struct BoardLaneCache {
    lanes: Rc<std::cell::RefCell<HashMap<String, VirtualListCache>>>,
}

impl BoardLaneCache {
    fn sync_lane(
        &self,
        lane_key: &str,
        row_ids: &[String],
        query: &str,
        sort: Option<(usize, bool)>,
        show_archived: bool,
    ) -> ListState {
        let mut lanes = self.lanes.borrow_mut();
        let entry = lanes.entry(lane_key.to_owned()).or_insert_with(|| {
            VirtualListCache::new(LIST_BOARD_LANE_OVERDRAW, LIST_BOARD_CARD_HEIGHT_HINT)
        });
        entry.sync(row_ids, query, sort, show_archived);
        entry.list_state.clone()
    }

    fn retain_lanes(&self, active_keys: &HashSet<String>) {
        self.lanes
            .borrow_mut()
            .retain(|k, _| active_keys.contains(k));
    }

    fn reveal(&self, lane_key: &str, card_ix: usize) {
        if let Some(entry) = self.lanes.borrow().get(lane_key) {
            reveal_list_item(&entry.list_state, card_ix);
        }
    }
}

/// Synchronize a GPUI [`ListState`] against an updated visible row sequence without resetting
/// scroll position on unchanged renders or small row insertions/removals.
fn sync_list_state(
    list_state: &ListState,
    old_ids: &[String],
    new_ids: &[String],
    force_reset: bool,
    height_hint: f32,
) {
    if force_reset || old_ids.is_empty() || list_state.item_count() != old_ids.len() {
        list_state.reset_with_uniform_height(new_ids.len(), px(height_hint));
        return;
    }
    if old_ids == new_ids {
        return;
    }
    let prefix = old_ids
        .iter()
        .zip(new_ids.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let old_tail = &old_ids[prefix..];
    let new_tail = &new_ids[prefix..];
    let suffix = old_tail
        .iter()
        .rev()
        .zip(new_tail.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_end = old_ids.len() - suffix;
    let new_mid = new_ids.len() - prefix - suffix;
    list_state.splice(prefix..old_end, new_mid);
}

/// Scroll `list_state` minimally so item `ix` is visible inside the viewport.
///
/// Uses `scroll_to_reveal_item` when `ix` is at/above the scroll top or already measured (visible
/// or inside trailing overdraw), skips scrolling if `ix` is already completely inside the
/// viewport, and falls back to `scroll_to` when jumping past unmeasured items beyond overdraw.
fn reveal_list_item(list_state: &ListState, ix: usize) {
    let count = list_state.item_count();
    if ix >= count {
        return;
    }
    let scroll_top = list_state.logical_scroll_top();
    if ix <= scroll_top.item_ix {
        list_state.scroll_to_reveal_item(ix);
        return;
    }
    if let Some(item_bounds) = list_state.bounds_for_item(ix) {
        let vp = list_state.viewport_bounds();
        if vp.size.height > px(0.)
            && item_bounds.top() >= vp.top()
            && item_bounds.bottom() <= vp.bottom()
        {
            return;
        }
        list_state.scroll_to_reveal_item(ix);
    } else {
        list_state.scroll_to(ListOffset {
            item_ix: ix,
            offset_in_item: px(0.),
        });
    }
}

#[derive(Clone)]
struct ListPanelState {
    layout: ListLayout,
    hidden_cols: HashSet<String>,
    selected_record_id: Option<String>,
    /// Keyboard-focused row ID for `Up`/`Down`/`Enter` navigation in `render_live_list`.
    focused_row_id: Option<String>,
    /// Persistent root focus handle for keyboard navigation in `render_live_list`.
    focus_handle: Option<FocusHandle>,
    /// Virtualized GPUI `ListState` + sync metadata for Table layout rows.
    table_list: VirtualListCache,
    /// Per-lane virtualized GPUI `ListState` cache for Board layout cards.
    board_lanes: BoardLaneCache,
    /// Deferred record ID to scroll into view once the virtualized list finishes syncing
    /// (e.g. `select_list_record` called on an unopened List before its first render).
    pending_reveal_record: Rc<std::cell::RefCell<Option<String>>>,
    adding: bool,
    new_item_input: Option<Entity<InputState>>,
    /// Currently edited cell in the item detail drawer (with optional inline validation error).
    editing_cell: Option<EditingCell>,
    /// Open filterable assignee picker in the item detail drawer.
    assignee_picker: Option<AssigneePickerState>,
    /// Mutable local list data for fixture mode.
    fixture_data: Option<SlackListData>,
    /// Optimistically archived record IDs (`F-COLLAB-255`, `F-COLLAB-256`, `F-COLLAB-257`).
    archived_rows: HashSet<String>,
    /// View-level filter showing archived items alongside active rows (`F-COLLAB-257`).
    show_archived: bool,
    /// Inline item-comment composer input inside the detail drawer (`F-COLLAB-250`, `251`).
    comment_input: Option<Entity<TextareaState>>,
    /// Locally posted comments per `(list_id, record_id)` appended alongside server comments.
    local_comments: HashMap<String, Vec<(String, String)>>,
    /// Whether the List Share & Access dialog drawer is open (`F-COLLAB-274..278`).
    share_open: bool,
    /// Active tab in the List Share dialog (`F-COLLAB-275`).
    share_tab: share::ListShareTab,
    /// Share target input (`#C01ENG, @U01ALICE`).
    share_target_input: Option<Entity<TextareaState>>,
    /// Selected access level in the Share tab (`Read` / `Write` / `Owner`).
    share_access_level: ListAccessLevel,
    /// Grant access silently without posting a channel message (`F-COLLAB-274`).
    share_without_posting: bool,
    /// Restrict re-sharing to list owners (`F-COLLAB-278`).
    share_limit_sharing: bool,
    /// Local workspace general access override (`private` / `read` / `write`).
    share_general_access: String,
    /// Optional record ID when sharing from an item (`F-COLLAB-276`).
    share_item_id: Option<String>,
    /// Inline share status banner `(is_error, message)`.
    share_status: Option<(bool, String)>,
    /// Optimistic/fixture-mode editors and channels granted access.
    share_local_editors: Vec<UserId>,
    share_local_channels: Vec<ChannelId>,
    share_editors_seeded: bool,
    share_channels_seeded: bool,
    /// Confirmation flag after copying list permalink.
    link_copied: bool,
}

impl Default for ListPanelState {
    fn default() -> Self {
        Self {
            layout: ListLayout::Table,
            hidden_cols: HashSet::new(),
            selected_record_id: None,
            focused_row_id: None,
            focus_handle: None,
            table_list: VirtualListCache::new(LIST_TABLE_OVERDRAW, LIST_TABLE_ROW_HEIGHT_HINT),
            board_lanes: BoardLaneCache::default(),
            pending_reveal_record: Rc::new(std::cell::RefCell::new(None)),
            adding: false,
            new_item_input: None,
            editing_cell: None,
            assignee_picker: None,
            fixture_data: None,
            archived_rows: HashSet::new(),
            show_archived: false,
            comment_input: None,
            local_comments: HashMap::new(),
            share_open: false,
            share_tab: share::ListShareTab::Share,
            share_target_input: None,
            share_access_level: ListAccessLevel::Write,
            share_without_posting: false,
            share_limit_sharing: false,
            share_general_access: String::new(),
            share_item_id: None,
            share_status: None,
            share_local_editors: Vec::new(),
            share_local_channels: Vec::new(),
            share_editors_seeded: false,
            share_channels_seeded: false,
            link_copied: false,
        }
    }
}

/// Shared render context passed across list table/board, toolbar, and detail-drawer builders.
struct ListRenderCtx<'a> {
    /// Effective list data with any active optimistic cell edits overlaid.
    data: &'a SlackListData,
    /// Last server-loaded list data before optimistic overlays (used as `base` for new edits).
    raw_data: &'a SlackListData,
    fixtures: &'a Fixtures,
    list_key: &'a str,
    primary_ix: usize,
    state: &'a ListPanelState,
    actions: &'a ListActions,
}

/// Persistent per-list UI state (layout mode, hidden columns, open item detail drawer, inline edits).
#[derive(Default)]
struct ListUiStore {
    panels: HashMap<String, ListPanelState>,
    /// Optimistic pending cell overlay map keyed by `(list_id, row_id, col_id)`.
    pending_cells: HashMap<(String, String, String), PendingCellEdit>,
    /// Server-fetched record comment threads keyed by `(list_id, record_id)` (`F-COLLAB-250`).
    record_comments: HashMap<(String, String), Vec<(String, String)>>,
    /// Resolved `(channel, thread_ts)` reply target per `(list_id, record_id)` derived from
    /// loaded `Event::ListRecordComments` messages.
    record_comment_targets: HashMap<(String, String), (ChannelId, Ts)>,
    /// Server-fetched list access/sharing/limit metadata keyed by `file_id`.
    list_meta: HashMap<String, ListMeta>,
}

impl Global for ListUiStore {}

/// Clear cached per-list UI panels, pending cell overlays, comments, and metadata when switching
/// workspaces so one workspace's list state never leaks into another.
pub fn clear_ui_store(cx: &mut App) {
    if cx.has_global::<ListUiStore>() {
        let store = cx.global_mut::<ListUiStore>();
        store.panels.clear();
        store.pending_cells.clear();
        store.record_comments.clear();
        store.record_comment_targets.clear();
        store.list_meta.clear();
    }
}

/// Store loaded comment thread messages for a list record (`Event::ListRecordComments`),
/// pruning any optimistic local comments that have landed in the server reload.
pub fn set_record_comments(
    list_id: &str,
    record_id: &str,
    comments: Vec<(String, String)>,
    cx: &mut App,
) {
    let store = cx.default_global::<ListUiStore>();
    let key = (list_id.to_owned(), record_id.to_owned());
    let previous = store.record_comments.remove(&key).unwrap_or_default();
    if let Some(panel) = store.panels.get_mut(list_id)
        && let Some(local) = panel.local_comments.get_mut(record_id)
    {
        prune_confirmed_local_comments(local, &previous, &comments);
        if local.is_empty() {
            panel.local_comments.remove(record_id);
        }
    }
    store.record_comments.insert(key, comments);
}

/// Store or clear the resolved `(channel, thread_ts)` reply target for a list record's comment
/// thread (`Event::ListRecordComments`).
pub fn set_record_comment_target(
    list_id: &str,
    record_id: &str,
    target: Option<(ChannelId, Ts)>,
    cx: &mut App,
) {
    let store = cx.default_global::<ListUiStore>();
    let key = (list_id.to_owned(), record_id.to_owned());
    match target {
        Some(target) => {
            store.record_comment_targets.insert(key, target);
        }
        None => {
            store.record_comment_targets.remove(&key);
        }
    }
}

/// Resolve the `(channel, thread_ts)` target when posting a comment on `(list_id, record_id)`.
/// Prefers the real loaded thread root from `Event::ListRecordComments` and falls back to
/// `(list_comment_channel_id(list_id), "{list_id}-{record_id}")` when no thread has loaded yet.
pub fn resolve_record_comment_target(list_id: &str, record_id: &str, cx: &App) -> (ChannelId, Ts) {
    cx.try_global::<ListUiStore>()
        .and_then(|s| {
            s.record_comment_targets
                .get(&(list_id.to_owned(), record_id.to_owned()))
        })
        .cloned()
        .unwrap_or_else(|| {
            (
                slackless_core::api::list_comment_channel_id(list_id),
                Ts::from(format!("{list_id}-{record_id}")),
            )
        })
}

/// Store parsed list metadata loaded from `files.info` (`Event::ListMetaLoaded`).
pub fn set_list_meta(file_id: &str, meta: ListMeta, cx: &mut App) {
    cx.default_global::<ListUiStore>()
        .list_meta
        .insert(file_id.to_owned(), meta);
}

/// Store the latest sharing/access operation banner for `list_id` (`Event::ListAccessUpdated`).
/// Unified with [`ListPanelState::share_status`] so server responses and local validation/settings
/// feedback never shadow each other.
pub fn set_list_status(list_id: &str, is_err: bool, msg: String, cx: &mut App) {
    cx.default_global::<ListUiStore>()
        .panels
        .entry(list_id.to_owned())
        .or_default()
        .share_status = Some((is_err, msg));
}

/// Pre-select a list row by `record_id` (e.g., when navigating from a list item thread in
/// Threads view).
pub fn select_list_record(list_id: &str, record_id: &str, data: &SlackListData, cx: &mut App) {
    if data.rows.iter().any(|r| r.id == record_id) {
        let _ = ensure_focus_handle(list_id, cx);
        let entry = cx
            .default_global::<ListUiStore>()
            .panels
            .entry(list_id.to_owned())
            .or_default();
        entry.selected_record_id = Some(record_id.to_owned());
        entry.focused_row_id = Some(record_id.to_owned());
        if entry.layout == ListLayout::Table
            && let Some(ix) = entry.table_list.index_of(record_id)
        {
            *entry.pending_reveal_record.borrow_mut() = None;
            reveal_list_item(&entry.table_list.list_state, ix);
        } else {
            *entry.pending_reveal_record.borrow_mut() = Some(record_id.to_owned());
        }
    }
}

/// Reconcile optimistic list UI state (pending cell overlays, archived row IDs, and stale row
/// selection/focus) against a freshly loaded server [`SlackListData`] (`Event::ListLoaded`).
pub fn reconcile_list_loaded(list_id: &str, data: &SlackListData, cx: &mut App) {
    if !cx.has_global::<ListUiStore>() {
        return;
    }
    let store = cx.global_mut::<ListUiStore>();
    store
        .pending_cells
        .retain(|(lid, row_id, col_id), pending| {
            if lid != list_id {
                return true;
            }
            let Some(row) = data.rows.iter().find(|r| r.id == *row_id) else {
                return false;
            };
            let server_val = data
                .columns
                .iter()
                .find(|c| c.id == *col_id || c.key == *col_id)
                .and_then(|col| row_cell(row, col))
                .or_else(|| row.cells.get(col_id));
            pending.is_active_for_server(server_val)
        });
    if let Some(panel) = store.panels.get_mut(list_id) {
        reconcile_archived_rows_set(&mut panel.archived_rows, data);
        if panel
            .selected_record_id
            .as_deref()
            .is_some_and(|id| !data.rows.iter().any(|r| r.id == id))
        {
            panel.selected_record_id = None;
            panel.editing_cell = None;
            panel.comment_input = None;
            panel.assignee_picker = None;
        }
        if panel
            .focused_row_id
            .as_deref()
            .is_some_and(|id| !data.rows.iter().any(|r| r.id == id))
        {
            panel.focused_row_id = None;
        }
        if panel
            .pending_reveal_record
            .borrow()
            .as_deref()
            .is_some_and(|id| !data.rows.iter().any(|r| r.id == id))
        {
            *panel.pending_reveal_record.borrow_mut() = None;
        }
    }
}

/// Roll back optimistic in-flight cell edits after a failed `lists.cells.update` request so the
/// UI immediately reverts to the last confirmed server values.
pub(crate) fn rollback_pending_cells(cx: &mut App) {
    if cx.has_global::<ListUiStore>() {
        cx.global_mut::<ListUiStore>().pending_cells.clear();
    }
}

/// Roll back optimistic archived-row markers across all list panels after a failed
/// `lists.records.archive` request so rows reappear immediately.
pub(crate) fn rollback_optimistic_archives(cx: &mut App) {
    if cx.has_global::<ListUiStore>() {
        for panel in cx.global_mut::<ListUiStore>().panels.values_mut() {
            panel.archived_rows.clear();
        }
    }
}

#[cfg(test)]
pub(crate) fn seed_pending_cell_for_test(
    list_id: &str,
    row_id: &str,
    col_id: &str,
    base: Option<SlackListCellValue>,
    value: SlackListCellValue,
    cx: &mut App,
) {
    cx.default_global::<ListUiStore>().pending_cells.insert(
        (list_id.to_owned(), row_id.to_owned(), col_id.to_owned()),
        PendingCellEdit {
            base,
            intermediate: Vec::new(),
            value,
        },
    );
}

#[cfg(test)]
pub(crate) fn pending_cell_count_for_test(cx: &App) -> usize {
    cx.try_global::<ListUiStore>()
        .map(|s| s.pending_cells.len())
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn seed_archived_row_for_test(list_id: &str, row_id: &str, cx: &mut App) {
    cx.default_global::<ListUiStore>()
        .panels
        .entry(list_id.to_owned())
        .or_default()
        .archived_rows
        .insert(row_id.to_owned());
}

#[cfg(test)]
pub(crate) fn archived_row_count_for_test(list_id: &str, cx: &App) -> usize {
    cx.try_global::<ListUiStore>()
        .and_then(|s| s.panels.get(list_id))
        .map(|p| p.archived_rows.len())
        .unwrap_or(0)
}

/// Lazily create and store the live list root's [`FocusHandle`] so keyboard navigation
/// (`Up`/`Down`/`Enter`/`Escape`) works without callers manually pre-seeding it.
pub(super) fn ensure_focus_handle(key: &str, cx: &mut App) -> FocusHandle {
    if let Some(fh) = cx
        .try_global::<ListUiStore>()
        .and_then(|s| s.panels.get(key))
        .and_then(|p| p.focus_handle.clone())
    {
        return fh;
    }
    let fh = cx.focus_handle();
    cx.default_global::<ListUiStore>()
        .panels
        .entry(key.to_owned())
        .or_default()
        .focus_handle = Some(fh.clone());
    fh
}

/// Focus the live list root container so subsequent `Up`/`Down`/`Enter`/`Escape` keystrokes
/// route to `render_live_list`.
pub(super) fn focus_list_root(key: &str, window: &mut Window, cx: &mut App) {
    let fh = ensure_focus_handle(key, cx);
    fh.focus(window, cx);
}

/// Read the effective cell value for `(list_id, row_id, col_id)`, overlaying any active
/// optimistic pending edit on top of `server_val`.
pub(super) fn effective_cell_value_in_store(
    list_id: &str,
    row_id: &str,
    col_id: &str,
    server_val: Option<&SlackListCellValue>,
    cx: &App,
) -> Option<SlackListCellValue> {
    if let Some(store) = cx.try_global::<ListUiStore>()
        && !store.pending_cells.is_empty()
        && let Some(pending) =
            store
                .pending_cells
                .get(&(list_id.to_owned(), row_id.to_owned(), col_id.to_owned()))
        && pending.is_active_for_server(server_val)
    {
        return Some(pending.value.clone());
    }
    server_val.cloned()
}

/// Record an optimistic pending cell edit for `(list_id, row_id, col_id)` so rapid consecutive
/// mutations compose against the expected value before `Event::ListLoaded` returns.
pub(super) fn record_pending_cell_edit(
    list_id: &str,
    row_id: &str,
    col_id: &str,
    server_val: Option<&SlackListCellValue>,
    input_value: &ListCellInputValue,
    window: &mut Window,
    cx: &mut App,
) {
    let next_val = input_value_to_cell_value(input_value);
    let key = (list_id.to_owned(), row_id.to_owned(), col_id.to_owned());
    let store = cx.default_global::<ListUiStore>();
    match store.pending_cells.get_mut(&key) {
        Some(existing) if existing.is_active_for_server(server_val) => {
            if !cells_equivalent(Some(&existing.value), Some(&next_val))
                && !existing
                    .intermediate
                    .iter()
                    .any(|m| cells_equivalent(Some(m), Some(&existing.value)))
            {
                existing.intermediate.push(existing.value.clone());
            }
            existing.value = next_val;
        }
        _ => {
            store.pending_cells.insert(
                key,
                PendingCellEdit {
                    base: server_val.cloned(),
                    intermediate: Vec::new(),
                    value: next_val,
                },
            );
        }
    }
    window.refresh();
}

/// Return `data` with any active optimistic pending cell edits for `data.file_id` overlaid.
/// Borrows `data` with zero cloning when no pending edits apply to this list.
pub(super) fn overlay_list_data<'a>(data: &'a SlackListData, cx: &App) -> Cow<'a, SlackListData> {
    let Some(store) = cx.try_global::<ListUiStore>() else {
        return Cow::Borrowed(data);
    };
    if store.pending_cells.is_empty() {
        return Cow::Borrowed(data);
    }
    let active_edits: Vec<(&str, &str, &SlackListCellValue)> = store
        .pending_cells
        .iter()
        .filter_map(|((lid, row_id, col_id), pending)| {
            if lid != &data.file_id {
                return None;
            }
            let row = data.rows.iter().find(|r| r.id == *row_id)?;
            let server_val = data
                .columns
                .iter()
                .find(|c| c.id == *col_id || c.key == *col_id)
                .and_then(|col| row_cell(row, col))
                .or_else(|| row.cells.get(col_id));
            pending.is_active_for_server(server_val).then_some((
                row_id.as_str(),
                col_id.as_str(),
                &pending.value,
            ))
        })
        .collect();
    if active_edits.is_empty() {
        return Cow::Borrowed(data);
    }
    let mut cloned = data.clone();
    for (row_id, col_id, value) in active_edits {
        if let Some(row) = cloned.rows.iter_mut().find(|r| r.id == row_id) {
            // Update both `col.id` and `col.key` if the server stored the cell under `col.key`.
            if let Some(col) = cloned.columns.iter().find(|c| c.id == col_id)
                && !col.key.is_empty()
                && col.key != col.id
                && row.cells.contains_key(&col.key)
            {
                row.cells.insert(col.key.clone(), value.clone());
            }
            row.cells.insert(col_id.to_owned(), value.clone());
        }
    }
    Cow::Owned(cloned)
}

pub(super) fn list_meta(file_id: &str, cx: &App) -> Option<ListMeta> {
    cx.try_global::<ListUiStore>()
        .and_then(|s| s.list_meta.get(file_id))
        .cloned()
}

fn record_comments(list_id: &str, record_id: &str, cx: &App) -> Vec<(String, String)> {
    cx.try_global::<ListUiStore>()
        .and_then(|s| {
            s.record_comments
                .get(&(list_id.to_owned(), record_id.to_owned()))
        })
        .cloned()
        .unwrap_or_default()
}

fn panel_state_with_stored(key: &str, cx: &App) -> (ListPanelState, bool) {
    match cx
        .try_global::<ListUiStore>()
        .and_then(|store| store.panels.get(key))
    {
        Some(existing) => (existing.clone(), true),
        None => (ListPanelState::default(), false),
    }
}

fn panel_state(key: &str, cx: &App) -> ListPanelState {
    panel_state_with_stored(key, cx).0
}

fn mutate_panel(key: &str, f: impl FnOnce(&mut ListPanelState), window: &mut Window, cx: &mut App) {
    let entry = cx
        .default_global::<ListUiStore>()
        .panels
        .entry(key.to_owned())
        .or_default();
    f(entry);
    window.refresh();
}

/// Callback invoked when the user clicks a live list column header to sort by `col_idx`.
pub type SortColumnFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;
/// Callback invoked when adding a new item (`lists.records.create`).
pub type CreateListItemFn = Rc<dyn Fn(Vec<ListCellInput>, &mut Window, &mut App)>;
/// Callback invoked when updating a single cell (`lists.cells.update`).
pub type UpdateListCellFn = Rc<dyn Fn(String, ListCellInput, &mut Window, &mut App)>;
/// Callback invoked when deleting, archiving, or loading comments for a row.
pub type DeleteListItemFn = Rc<dyn Fn(String, &mut Window, &mut App)>;
/// Callback invoked when posting a comment on a list item (`(record_id, text)`).
pub type ListPostCommentFn = Rc<dyn Fn(String, String, &mut Window, &mut App)>;
/// Callback invoked when updating list sharing access (`slackLists.access.set`, `F-COLLAB-243`).
pub use share::{ListAccessDeleteFn, ListAccessSetFn};
/// Callback invoked for list-level actions (`F-COLLAB-259` delete list, `F-COLLAB-261` add tab).
pub type ListCommandFn = Rc<dyn Fn(&mut Window, &mut App)>;

/// Optional interactive callbacks for a live Slack List.
#[derive(Clone, Default)]
pub struct ListActions {
    pub on_sort: Option<SortColumnFn>,
    pub on_create_item: Option<CreateListItemFn>,
    pub on_update_cell: Option<UpdateListCellFn>,
    pub on_delete_item: Option<DeleteListItemFn>,
    pub on_archive_item: Option<DeleteListItemFn>,
    pub on_set_access: Option<ListAccessSetFn>,
    pub on_delete_access: Option<ListAccessDeleteFn>,
    pub on_load_comments: Option<DeleteListItemFn>,
    pub on_post_comment: Option<ListPostCommentFn>,
    pub on_open_in_threads: Option<DeleteListItemFn>,
    pub on_add_tab: Option<ListCommandFn>,
    pub on_delete_list: Option<ListCommandFn>,
    pub open_browser: Option<OpenBrowserFn>,
}

fn layout_switcher(list_key: &str, active: ListLayout, cx: &App) -> Div {
    let theme = cx.theme();
    let (border, muted, active_bg, active_fg) = (
        theme.border,
        theme.muted_foreground,
        theme.secondary,
        theme.foreground,
    );
    let mk = |layout: ListLayout, label: &'static str, icon: IconName| {
        let is_active = active == layout;
        let key = list_key.to_owned();
        h_flex()
            .id(SharedString::from(format!("list-layout-{key}-{label}")))
            .items_center()
            .gap_1()
            .px_2()
            .py(px(3.))
            .rounded_sm()
            .text_xs()
            .cursor_pointer()
            .when(is_active, |b| {
                b.bg(active_bg)
                    .text_color(active_fg)
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!is_active, |b| b.text_color(muted))
            .child(Icon::new(icon).size(px(12.)).text_color(if is_active {
                active_fg
            } else {
                muted
            }))
            .child(label)
            .on_click(move |_, window, cx| {
                mutate_panel(&key, |s| s.layout = layout, window, cx);
            })
    };
    h_flex()
        .items_center()
        .p(px(2.))
        .gap_0p5()
        .rounded_md()
        .border_1()
        .border_color(border)
        .child(mk(ListLayout::Table, "Table", IconName::Table2))
        .child(mk(ListLayout::Board, "Board", IconName::LayoutGrid))
}

fn fields_menu(
    list_key: &str,
    columns: Vec<(String, String)>,
    hidden: &HashSet<String>,
) -> impl gpui_kit::gpui::IntoElement {
    let key = list_key.to_owned();
    let hidden = hidden.clone();
    let hidden_count = hidden.len();
    let label = if hidden_count == 0 {
        "Fields".to_owned()
    } else {
        format!("Fields ({hidden_count} hidden)")
    };
    Button::new(SharedString::from(format!("list-fields-{key}")))
        .outline()
        .with_size(Size::XSmall)
        .icon(IconName::SlidersHorizontal)
        .label(label)
        .tooltip("Show or hide list columns")
        .dropdown_menu(move |mut menu, _, _| {
            for (col_key, col_name) in &columns {
                let list_key = key.clone();
                let col_key = col_key.clone();
                let visible = !hidden.contains(&col_key);
                menu = menu.item(
                    PopupMenuItem::new(col_name.clone())
                        .checked(visible)
                        .on_click(move |_, window, cx| {
                            mutate_panel(
                                &list_key,
                                |state| {
                                    if !state.hidden_cols.remove(&col_key) {
                                        state.hidden_cols.insert(col_key.clone());
                                    }
                                },
                                window,
                                cx,
                            );
                        }),
                );
            }
            menu
        })
}

mod detail;
mod fixture;
mod helpers;
mod live;
mod share;
#[cfg(test)]
mod tests;
mod toolbar;

pub use fixture::{list_view, select_fixture_record};
use helpers::*;
pub use helpers::{derive_record_comment_target, list_to_csv, list_to_json};
pub(crate) use helpers::{filter_and_sort_rows, parse_csv_rows};
#[cfg(test)]
pub(crate) use live::group_live_rows;
pub use live::live_list_view;
pub use share::ListShareAccessRequest;
#[cfg(test)]
pub(crate) use share::ListShareTab;
