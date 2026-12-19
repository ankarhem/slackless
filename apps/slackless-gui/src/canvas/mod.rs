//! Native Slack Canvas reader & section editor (`F-COLLAB-120`, `F-COLLAB-123..126`,
//! `F-COLLAB-128..129`, `F-COLLAB-132..136`, `F-COLLAB-139..141`, `F-COLLAB-143..145`,
//! `F-COLLAB-147..148`, `F-COLLAB-150`, `F-COLLAB-152`, `F-COLLAB-155..156`, `F-COLLAB-158`,
//! `F-COLLAB-160..174`, `F-COLLAB-182..185`, `F-COLLAB-194..201`, `F-COLLAB-204`,
//! `F-SHELL-261`, `F-SHELL-264`, `F-SHELL-266`, `F-SHELL-268`, `F-SHELL-277`).

mod blocks;
mod comments;
mod editor;
mod export;
mod format;
mod keyboard;
mod mentions;
mod model;
mod parse;
mod render;
mod share;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::gpui::{
    App, Entity, FocusHandle, Global, ListAlignment, ListOffset, ListState, Window, px,
};
use slackless_core::api::{CanvasAccessLevel, CanvasCommentThread, CanvasEditOp, CanvasMeta};
use slackless_core::types::{ChannelId, Ts, UserId};

pub use comments::{
    CanvasCommentFilter, CanvasCommentPostFn, CanvasCommentResolveAllFn, CanvasCommentResolveFn,
    CanvasCommentsLoadFn,
};
#[cfg(test)]
pub use comments::{comment_thread_counts, filter_comment_threads};
pub use export::trigger_canvas_print;
#[cfg(test)]
pub use export::{
    canvas_export_stem, canvas_print_allowed, canvas_to_printable_html, write_printable_html,
};
#[cfg(test)]
pub use keyboard::{
    CanvasActivation, activate_focused_block, step_block, toggle_section_actions_shortcut,
};
pub use keyboard::{CanvasFocusRegion, CanvasKeyboardState, cycle_region};
#[cfg(test)]
pub use mentions::{CanvasInlineSegment, parse_inline_canvas_segments};
#[cfg(test)]
pub use model::{CanvasBlock, resolve_profile_card};
pub use model::{CanvasDoc, CanvasEmbedKind, CanvasUserProfile, MediaKind};
pub use render::{canvas_view, live_canvas_view, read_only_badge, render_popout_canvas};
pub use share::{CanvasAccessDeleteFn, CanvasAccessSetFn, CanvasDeleteFn, ShareAccessRequest};
#[cfg(test)]
pub use share::{build_share_access_request, general_access_summary, parse_share_targets};

/// Callback invoked when the user clicks "Open in browser" to edit a live canvas.
pub type OpenBrowserFn = Rc<dyn Fn(&mut Window, &mut App)>;
/// Callback invoked when the user edits a live canvas (`canvases.edit`).
pub type CanvasEditFn = Rc<dyn Fn(CanvasEditOp, &mut Window, &mut App)>;
/// Callback invoked when the user pops a canvas out into its own window (`F-COLLAB-128`).
pub type CanvasPopOutFn = Rc<dyn Fn(CanvasDoc, &mut Window, &mut App)>;
/// Callback invoked when opening an inline audio or video embed (`F-COLLAB-141`).
pub type CanvasOpenMediaFn = Rc<dyn Fn(String, MediaKind, &mut Window, &mut App)>;
/// Resolver mapping a Slack `user_id` to display metadata for profile cards & mentions
/// (`F-COLLAB-147`, `F-COLLAB-150`).
pub type CanvasUserLookupFn = Rc<dyn Fn(&str) -> Option<CanvasUserProfile>>;
/// Resolver mapping a Slack `channel_id` to its display name for inline `#channel` mentions
/// (`F-COLLAB-150`).
pub type CanvasChannelLookupFn = Rc<dyn Fn(&str) -> Option<String>>;
/// Callback invoked when clicking a user profile card or `@user` mention inside a canvas
/// (`F-COLLAB-147`, `F-COLLAB-150`).
pub type CanvasOpenProfileFn = Rc<dyn Fn(UserId, &mut Window, &mut App)>;
/// Callback invoked when clicking an inline `#channel` mention inside a canvas (`F-COLLAB-150`).
pub type CanvasOpenChannelFn = Rc<dyn Fn(ChannelId, &mut Window, &mut App)>;
/// Callback invoked when opening an embedded canvas or list by `(kind, file_id, url)` (`F-COLLAB-148`).
pub type CanvasOpenEmbedFn = Rc<dyn Fn(CanvasEmbedKind, String, String, &mut Window, &mut App)>;
/// Callback invoked for Print or Save-as-PDF export (`F-COLLAB-182`, `F-COLLAB-183`).
pub type CanvasExportFn = Rc<dyn Fn(CanvasDoc, &mut Window, &mut App)>;

/// Result of uploading a file into a canvas (`F-COLLAB-140`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadedCanvasFile {
    pub filename: String,
    pub url: String,
}

/// Continuation called once a file has been selected/uploaded into a canvas (`F-COLLAB-140`).
pub type CanvasUploadCompleteFn = Rc<dyn Fn(UploadedCanvasFile, &mut Window, &mut App)>;

/// Callback invoked when the user clicks "Upload file" inside a canvas (`F-COLLAB-140`).
pub type CanvasUploadFileFn = Rc<dyn Fn(CanvasUploadCompleteFn, &mut Window, &mut App)>;

/// Build a [`CanvasUserLookupFn`] backed by the workspace's [`crate::fixtures::Fixtures`] cache
/// (`F-COLLAB-147`, `F-COLLAB-150`).
pub fn user_lookup_from_fixtures(fixtures: Arc<crate::fixtures::Fixtures>) -> CanvasUserLookupFn {
    Rc::new(move |user_id: &str| {
        let uid = UserId::from(user_id);
        let user = fixtures.user(&uid)?;
        let display_name = fixtures.name_of(user).to_owned();
        let title = user
            .profile
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let handle = (!user.name.is_empty()).then(|| user.name.clone());
        Some(CanvasUserProfile {
            user_id: user_id.to_owned(),
            display_name,
            title,
            handle,
        })
    })
}

/// Build a [`CanvasChannelLookupFn`] backed by the workspace's [`crate::fixtures::Fixtures`] cache
/// (`F-COLLAB-150`).
pub fn channel_lookup_from_fixtures(
    fixtures: Arc<crate::fixtures::Fixtures>,
) -> CanvasChannelLookupFn {
    Rc::new(move |channel_id: &str| {
        let cid = ChannelId::from(channel_id);
        let conv = fixtures.conversation(&cid)?;
        let name = conv.name.as_deref()?.trim();
        if name.is_empty() {
            None
        } else {
            Some(name.to_owned())
        }
    })
}

/// Optional interactive callbacks wired by the host window (`app/render.rs` or `popout/mod.rs`).
#[derive(Clone, Default)]
pub struct CanvasActions {
    pub open_browser: Option<OpenBrowserFn>,
    pub on_edit: Option<CanvasEditFn>,
    pub on_request_access: Option<OpenBrowserFn>,
    pub on_pop_out: Option<CanvasPopOutFn>,
    /// Pin this canvas as a conversation tab (`conversations.addTab`, `F-COLLAB-121`).
    pub on_pin_tab: Option<OpenBrowserFn>,
    /// Upload a local file/image into this canvas (`F-COLLAB-140`).
    pub on_upload_file: Option<CanvasUploadFileFn>,
    /// Canonical canvas URL used when copying heading anchor links and canvas permalink
    /// (`F-COLLAB-162`, `F-SHELL-267`).
    pub canvas_url: Option<String>,
    /// Open an inline audio/video embed (`F-COLLAB-141`).
    pub on_open_media: Option<CanvasOpenMediaFn>,
    /// Resolve `user_id` -> display metadata for profile cards & mentions (`F-COLLAB-147`, `F-COLLAB-150`).
    pub user_lookup: Option<CanvasUserLookupFn>,
    /// Resolve `channel_id` -> display name for inline `#channel` mentions (`F-COLLAB-150`).
    pub channel_lookup: Option<CanvasChannelLookupFn>,
    /// Open a user's profile pane when clicking a profile card or `@user` mention (`F-COLLAB-147`, `F-COLLAB-150`).
    pub on_open_profile: Option<CanvasOpenProfileFn>,
    /// Open a channel when clicking an inline `#channel` mention (`F-COLLAB-150`).
    pub on_open_channel: Option<CanvasOpenChannelFn>,
    /// Open an embedded canvas or list card (`F-COLLAB-148`).
    pub on_open_embed: Option<CanvasOpenEmbedFn>,
    /// Parsed `CanvasMeta` for live canvases (permissions, printing policy, owners/editors).
    pub meta: Option<CanvasMeta>,
    /// Live threaded comments for this canvas (`Event::CanvasCommentsLoaded`, `F-COLLAB-152`, `F-COLLAB-155`).
    pub comment_threads: Option<Vec<CanvasCommentThread>>,
    /// Trigger loading comments (`Command::LoadCanvasComments`).
    pub on_load_comments: Option<CanvasCommentsLoadFn>,
    /// Post a new root comment or reply (`Command::PostCanvasComment`, `F-COLLAB-152`).
    pub on_post_comment: Option<CanvasCommentPostFn>,
    /// Resolve or reopen one comment thread (`Command::ResolveCanvasComment`, `F-COLLAB-156`).
    pub on_resolve_comment: Option<CanvasCommentResolveFn>,
    /// Resolve all open comment threads (`Command::ResolveAllCanvasComments`, `F-COLLAB-156`).
    pub on_resolve_all_comments: Option<CanvasCommentResolveAllFn>,
    /// Grant or update canvas access (`Command::SetCanvasAccess`, `F-COLLAB-160..170`).
    pub on_set_access: Option<CanvasAccessSetFn>,
    /// Revoke canvas access (`Command::DeleteCanvasAccess`, `F-COLLAB-169`).
    pub on_delete_access: Option<CanvasAccessDeleteFn>,
    /// Permanently delete this canvas (`Command::DeleteCanvas`, `F-COLLAB-158`).
    pub on_delete_canvas: Option<CanvasDeleteFn>,
    /// Print this canvas; the print panel's PDF menu saves a PDF (`F-COLLAB-182`, `F-COLLAB-183`).
    pub on_print_canvas: Option<CanvasExportFn>,
    /// Reload this canvas from Slack (`F-COLLAB-185`).
    pub on_refresh_canvas: Option<OpenBrowserFn>,
    /// Optional inline `(is_error, message)` status banner; the message is already user-facing.
    pub status_banner: Option<(bool, String)>,
    /// Optional unobtrusive "Canvas updated" notice (`F-COLLAB-185`).
    pub updated_note: Option<String>,
    /// Dismiss the "Canvas updated" notice (`F-COLLAB-185`).
    pub on_dismiss_updated: Option<OpenBrowserFn>,
}

/// Overdraw past the virtualized canvas list's viewport edges (`px`).
pub(super) const CANVAS_LIST_OVERDRAW: f32 = 200.;

/// Structural slot kind for [`CanvasUiState::main_scroll`]'s virtualized `ListState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CanvasListItemKind {
    Header,
    DeleteConfirm,
    DraftBanner,
    UpdatedBanner,
    StatusBanner,
    FindBar,
    OutlineBar,
    FilesStrip,
    Editor,
    EmptyState,
    Block,
}

/// One virtualized item descriptor stored alongside [`CanvasUiState::main_scroll`] so surgical
/// `ListState::splice` diffs can update modified, inserted, or deleted items without resetting
/// the user's scroll position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CanvasListEntry {
    pub(super) kind: CanvasListItemKind,
    pub(super) fingerprint: u64,
}

/// Deferred scroll action re-applied right after `sync_canvas_list_state` splices so GPUI's
/// `ListState::splice` never drops a pending reveal or outline jump queued in the same frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CanvasPendingScroll {
    Top(usize),
    Reveal(usize),
}

#[derive(Clone)]
pub(super) struct CanvasUiState {
    pub(super) editing: bool,
    pub(super) editor: Option<Entity<TextareaState>>,
    /// Server/canonical canvas markdown snapshotted when entering edit mode, used to detect
    /// concurrent remote edits.
    pub(super) base_revision_md: Option<String>,
    /// Initial markdown loaded into `editor` when the edit session started (which may include
    /// an in-flight optimistic edit), used to check dirty state and reconcile our own optimistic
    /// edits without false conflicts.
    pub(super) editor_initial_md: Option<String>,
    /// True when the loaded live canvas markdown diverged from `base_revision_md` while editing
    /// (or while a dirty draft is preserved across Preview).
    pub(super) remote_changed_while_editing: bool,
    /// Inline two-step "Discard unsaved changes?" confirmation state on Cancel.
    pub(super) confirm_discard: bool,
    pub(super) undo_stack: Vec<String>,
    pub(super) redo_stack: Vec<String>,
    /// Last editor buffer value and timestamp observed by `sync_editor_change` for typing
    /// undo/redo checkpoints.
    pub(super) last_editor_text: Option<String>,
    pub(super) last_edit_at: Option<Instant>,
    /// Local copy for fixture mode or optimistic live edits.
    pub(super) local_doc: Option<CanvasDoc>,
    /// Server markdown revision when an optimistic live `local_doc` edit chain started.
    pub(super) optimistic_base_md: Option<String>,
    /// Intermediate `local_doc` markdown snapshots produced during rapid A->B block-edit chains
    /// so earlier server echoes do not prematurely revert newer optimistic edits.
    pub(super) optimistic_intermediates: Vec<String>,
    pub(super) access_requested: bool,
    /// Distraction-free Reader View (`F-COLLAB-198`): hides find bar & outline chrome.
    pub(super) reader_mode: bool,
    /// Docked Canvas Comments drawer (`F-COLLAB-152`, `F-COLLAB-155..156`, `F-COLLAB-197`, `F-COLLAB-199`).
    pub(super) comments_open: bool,
    pub(super) comments: Vec<CanvasCommentThread>,
    pub(super) comments_seeded: bool,
    pub(super) comment_filter: CanvasCommentFilter,
    pub(super) comment_input: Option<Entity<TextareaState>>,
    pub(super) replying_thread: Option<Ts>,
    pub(super) reply_input: Option<Entity<TextareaState>>,
    pub(super) confirm_resolve_all: bool,
    /// Docked Share & Access panel (`F-COLLAB-160..174`).
    pub(super) share_open: bool,
    pub(super) share_target_input: Option<Entity<TextareaState>>,
    pub(super) share_access_level: CanvasAccessLevel,
    pub(super) share_without_posting: bool,
    pub(super) share_general_access: String,
    pub(super) share_limit_sharing: bool,
    pub(super) share_local_editors: Vec<UserId>,
    pub(super) share_editors_seeded: bool,
    pub(super) share_status: Option<(bool, String)>,
    pub(super) link_copied: bool,
    /// Two-step inline Delete confirmation & fixture deleted state (`F-COLLAB-158`).
    pub(super) confirm_delete: bool,
    pub(super) deleted: bool,
    /// Collapsible "Files in this canvas" strip (`F-COLLAB-126`).
    pub(super) files_strip_open: bool,
    /// Inline accessible image description editor (`F-COLLAB-200`).
    pub(super) editing_image_block: Option<usize>,
    pub(super) image_alt_input: Option<Entity<TextareaState>>,
    /// Keyboard focus region & section actions shortcut state (`F-COLLAB-194..196`).
    pub(super) keyboard: CanvasKeyboardState,
    pub(super) focus_handle: Option<FocusHandle>,
    pub(super) main_scroll: ListState,
    pub(super) list_entries: Vec<CanvasListEntry>,
    pub(super) list_reader_mode: bool,
    pub(super) list_query: String,
    pub(super) pending_scroll: Option<CanvasPendingScroll>,
    pub(super) pinned_tab: bool,
    /// Editor emoji quick-insert popover visibility (`F-COLLAB-139`).
    pub(super) emoji_popover_open: bool,
    /// Editor `+ Insert` slash palette visibility (`F-COLLAB-143`).
    pub(super) slash_menu_open: bool,
    /// Start byte offset of a typed `/` slash query dismissed via `X` (or unavailable `/file`),
    /// matching `Composer::dismissed` so the palette stays closed until the slash query moves or
    /// disappears (`F-COLLAB-143`).
    pub(super) slash_dismissed_at: Option<usize>,
    /// Checklist block currently showing the inline "+ Add item" input (`F-COLLAB-135`).
    pub(super) adding_checklist_block: Option<usize>,
    pub(super) checklist_add_input: Option<Entity<InputState>>,
}

impl Default for CanvasUiState {
    fn default() -> Self {
        Self {
            editing: false,
            editor: None,
            base_revision_md: None,
            editor_initial_md: None,
            remote_changed_while_editing: false,
            confirm_discard: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_editor_text: None,
            last_edit_at: None,
            local_doc: None,
            optimistic_base_md: None,
            optimistic_intermediates: Vec::new(),
            access_requested: false,
            reader_mode: false,
            comments_open: false,
            comments: Vec::new(),
            comments_seeded: false,
            comment_filter: CanvasCommentFilter::All,
            comment_input: None,
            replying_thread: None,
            reply_input: None,
            confirm_resolve_all: false,
            share_open: false,
            share_target_input: None,
            share_access_level: CanvasAccessLevel::Read,
            share_without_posting: false,
            share_general_access: String::new(),
            share_limit_sharing: false,
            share_local_editors: Vec::new(),
            share_editors_seeded: false,
            share_status: None,
            link_copied: false,
            confirm_delete: false,
            deleted: false,
            files_strip_open: false,
            editing_image_block: None,
            image_alt_input: None,
            keyboard: CanvasKeyboardState::default(),
            focus_handle: None,
            main_scroll: ListState::new(0, ListAlignment::Top, px(CANVAS_LIST_OVERDRAW)),
            list_entries: Vec::new(),
            list_reader_mode: false,
            list_query: String::new(),
            pending_scroll: None,
            pinned_tab: false,
            emoji_popover_open: false,
            slash_menu_open: false,
            slash_dismissed_at: None,
            adding_checklist_block: None,
            checklist_add_input: None,
        }
    }
}

#[derive(Default)]
struct CanvasUiStore {
    panels: RefCell<HashMap<String, CanvasUiState>>,
}

impl Global for CanvasUiStore {}

/// Maximum undo/redo snapshots retained per canvas editor instance.
pub(super) const MAX_CANVAS_UNDO_DEPTH: usize = 100;

/// Pause duration between typing bursts that automatically pushes an undo checkpoint.
pub(super) const TYPING_UNDO_DEBOUNCE: Duration = Duration::from_millis(800);

/// Drop all cached per-canvas UI state (editor buffers, undo stacks, drawers) when switching
/// workspaces so state from one workspace never leaks into or accumulates behind another.
pub fn clear_ui_store(cx: &mut App) {
    cx.default_global::<CanvasUiStore>()
        .panels
        .borrow_mut()
        .clear();
}

/// Compute minimal `ListState::splice` ranges transforming `old` into `new` while preserving
/// unaffected items (and therefore the user's scroll anchor) across in-place block edits,
/// checkbox toggles, single-block insertions/deletions, and banner toggles.
pub(super) fn diff_canvas_list_splices(
    old: &[CanvasListEntry],
    new: &[CanvasListEntry],
) -> Vec<(Range<usize>, usize)> {
    if old == new {
        return Vec::new();
    }
    if old.len() == new.len() {
        let mut splices = Vec::new();
        let mut ix = 0;
        while ix < old.len() {
            if old[ix] == new[ix] {
                ix += 1;
                continue;
            }
            let start = ix;
            while ix < old.len() && old[ix] != new[ix] {
                ix += 1;
            }
            splices.push((start..ix, ix - start));
        }
        return splices;
    }

    let start = old
        .iter()
        .zip(new.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = (old.len() - start).min(new.len() - start);
    let suffix = old[old.len() - max_suffix..]
        .iter()
        .rev()
        .zip(new[new.len() - max_suffix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    if start < old_end || start < new_end {
        vec![(start..old_end, new_end - start)]
    } else {
        Vec::new()
    }
}

/// Scroll `list_state` minimally so item `item_ix` is visible inside the viewport.
///
/// Uses `scroll_to_reveal_item` when `item_ix` is at/above the scroll top or already measured
/// (visible or inside trailing overdraw), skips scrolling if `item_ix` is already completely
/// inside the viewport, and falls back to `scroll_to` when jumping past unmeasured items beyond
/// overdraw (whose SumTree height is `0`).
pub(super) fn reveal_canvas_list_item(list_state: &ListState, item_ix: usize) {
    if item_ix >= list_state.item_count() {
        return;
    }
    let top = list_state.logical_scroll_top();
    if item_ix <= top.item_ix {
        list_state.scroll_to_reveal_item(item_ix);
        return;
    }
    if let Some(bounds) = list_state.bounds_for_item(item_ix) {
        let vp = list_state.viewport_bounds();
        if vp.size.height > px(0.) && bounds.top() >= vp.top() && bounds.bottom() <= vp.bottom() {
            return;
        }
        list_state.scroll_to_reveal_item(item_ix);
    } else {
        list_state.scroll_to(ListOffset {
            item_ix,
            offset_in_item: px(0.),
        });
    }
}

/// Synchronize `panel.main_scroll` with `new_entries`, using `reset` on initial load or query
/// filter changes, `remeasure_items` on same-length in-place edits (preserving `offset_in_item`),
/// and surgical `splice` ranges on insertions/deletions so the user's scroll position stays stable.
pub(super) fn sync_canvas_list_state(
    panel: &mut CanvasUiState,
    new_entries: &[CanvasListEntry],
    reader_mode: bool,
    query: &str,
) {
    let query_changed = panel.list_query != query;
    let reader_changed = panel.list_reader_mode != reader_mode;
    let count_mismatch = panel.list_entries.len() != panel.main_scroll.item_count();
    let initial = panel.list_entries.is_empty();

    if initial || query_changed || count_mismatch {
        panel.main_scroll.reset(new_entries.len());
        if query_changed {
            panel.pending_scroll = None;
        }
    } else {
        let splices = diff_canvas_list_splices(&panel.list_entries, new_entries);
        for (range, count) in splices {
            if range.len() == count {
                panel.main_scroll.remeasure_items(range);
            } else {
                panel.main_scroll.splice(range, count);
            }
        }
        if reader_changed && !new_entries.is_empty() {
            panel.main_scroll.remeasure_items(0..new_entries.len());
        }
    }

    panel.list_entries.clear();
    panel.list_entries.extend_from_slice(new_entries);
    panel.list_reader_mode = reader_mode;
    if query_changed {
        panel.list_query.clear();
        panel.list_query.push_str(query);
    }

    if let Some(pending) = panel.pending_scroll.take() {
        let count = panel.main_scroll.item_count();
        match pending {
            CanvasPendingScroll::Top(item_ix) if item_ix < count => {
                panel.main_scroll.scroll_to(ListOffset {
                    item_ix,
                    offset_in_item: px(0.),
                });
            }
            CanvasPendingScroll::Reveal(item_ix) if item_ix < count => {
                reveal_canvas_list_item(&panel.main_scroll, item_ix);
            }
            _ => {}
        }
    }
}

/// Ensure a persistent [`CanvasUiStore`] entry exists for `key`, synchronize its virtualized
/// `main_scroll` [`ListState`] with `entries`, and return a shared handle to it.
pub(super) fn sync_canvas_list(
    key: &str,
    entries: &[CanvasListEntry],
    reader_mode: bool,
    query: &str,
    cx: &mut App,
) -> ListState {
    let store = cx.default_global::<CanvasUiStore>();
    let mut panels = store.panels.borrow_mut();
    let panel = panels.entry(key.to_owned()).or_default();
    sync_canvas_list_state(panel, entries, reader_mode, query);
    panel.main_scroll.clone()
}

/// Roll back pending optimistic live canvas edits (for example when `canvases.edit` fails),
/// leaving fixture-mode canvases untouched.
pub(crate) fn rollback_live_optimistic_edits(cx: &mut App) {
    let mut changed = false;
    if let Some(store) = cx.try_global::<CanvasUiStore>() {
        let mut panels = store.panels.borrow_mut();
        for (key, panel) in panels.iter_mut() {
            if key != "fixture"
                && (panel.optimistic_base_md.is_some()
                    || !panel.optimistic_intermediates.is_empty())
            {
                panel.local_doc = None;
                panel.optimistic_base_md = None;
                panel.optimistic_intermediates.clear();
                changed = true;
            }
        }
    }
    if changed {
        cx.refresh_windows();
    }
}

pub(super) fn ui_state(key: &str, cx: &App) -> CanvasUiState {
    cx.try_global::<CanvasUiStore>()
        .and_then(|s| s.panels.borrow().get(key).cloned())
        .unwrap_or_default()
}

pub(super) fn mutate_ui(
    key: &str,
    f: impl FnOnce(&mut CanvasUiState),
    window: &mut Window,
    cx: &mut App,
) {
    {
        let store = cx.default_global::<CanvasUiStore>();
        let mut panels = store.panels.borrow_mut();
        let entry = panels.entry(key.to_owned()).or_default();
        f(entry);
    }
    window.refresh();
}

/// Lazily create and store the canvas root's [`FocusHandle`] so keyboard navigation works
/// without callers manually pre-seeding `focus_handle`.
pub(super) fn ensure_focus_handle(key: &str, cx: &mut App) -> FocusHandle {
    if let Some(fh) = cx.try_global::<CanvasUiStore>().and_then(|s| {
        s.panels
            .borrow()
            .get(key)
            .and_then(|p| p.focus_handle.clone())
    }) {
        return fh;
    }
    let fh = cx.focus_handle();
    let store = cx.default_global::<CanvasUiStore>();
    store
        .panels
        .borrow_mut()
        .entry(key.to_owned())
        .or_default()
        .focus_handle = Some(fh.clone());
    fh
}

pub(super) fn push_undo_snapshot(undo_stack: &mut Vec<String>, snapshot: String) {
    if undo_stack.last().map(String::as_str) == Some(snapshot.as_str()) {
        return;
    }
    undo_stack.push(snapshot);
    if undo_stack.len() > MAX_CANVAS_UNDO_DEPTH {
        let overflow = undo_stack.len() - MAX_CANVAS_UNDO_DEPTH;
        undo_stack.drain(..overflow);
    }
}

/// Whether the canvas editor currently holds unsaved changes compared to `editor_initial_md`.
pub(super) fn editor_is_dirty(ui: &CanvasUiState, cx: &App) -> bool {
    let Some(ed) = ui.editor.as_ref() else {
        return false;
    };
    let current = ed.read(cx).value();
    ui.editor_initial_md
        .as_deref()
        .or(ui.base_revision_md.as_deref())
        .is_some_and(|initial| current.as_ref() != initial)
}

/// Reconcile live canvas panel state against an incoming loaded server revision:
/// 1. Preserves pending optimistic `local_doc` while earlier intermediate echoes from a rapid
///    A->B chain arrive, and clears it once the server matches `local_doc` or advances elsewhere.
/// 2. Marks `remote_changed_while_editing = true` if the server revision changed while an editor
///    session (or preserved dirty draft) is active, only suppressing the conflict when the editor
///    session was initialized from that exact optimistic doc.
pub(super) fn reconcile_live_panel_state(panel: &mut CanvasUiState, server_md: &str) {
    let mut own_optimistic_for_editor = false;
    if let Some(local) = panel.local_doc.as_ref() {
        let local_md = local.to_markdown();
        let editor_started_from_local = panel
            .editor_initial_md
            .as_deref()
            .is_some_and(|initial| initial == local_md.as_str());
        let matches_local = local_md == server_md;
        let intermediate_pos = panel
            .optimistic_intermediates
            .iter()
            .position(|md| md == server_md);
        let server_advanced = panel
            .optimistic_base_md
            .as_deref()
            .is_some_and(|base| base != server_md);
        if matches_local {
            own_optimistic_for_editor = editor_started_from_local;
            panel.local_doc = None;
            panel.optimistic_base_md = None;
            panel.optimistic_intermediates.clear();
        } else if let Some(pos) = intermediate_pos {
            own_optimistic_for_editor = editor_started_from_local;
            panel.optimistic_base_md = Some(server_md.to_owned());
            panel.optimistic_intermediates.drain(..=pos);
        } else if server_advanced {
            panel.local_doc = None;
            panel.optimistic_base_md = None;
            panel.optimistic_intermediates.clear();
        }
    }

    if (panel.editing || panel.editor.is_some())
        && let Some(base_md) = panel.base_revision_md.as_deref()
        && base_md != server_md
    {
        if own_optimistic_for_editor {
            panel.base_revision_md = Some(server_md.to_owned());
        } else {
            panel.remote_changed_while_editing = true;
        }
    }
}

/// Reconcile a live canvas panel in [`CanvasUiStore`] with `server_doc` and return its updated state.
pub(super) fn reconcile_live_doc(key: &str, server_doc: &CanvasDoc, cx: &App) -> CanvasUiState {
    let Some(store) = cx.try_global::<CanvasUiStore>() else {
        return CanvasUiState::default();
    };
    let mut panels = store.panels.borrow_mut();
    let Some(panel) = panels.get_mut(key) else {
        return CanvasUiState::default();
    };
    let server_md = server_doc.to_markdown();
    reconcile_live_panel_state(panel, &server_md);
    panel.clone()
}

/// Resolve the latest active `CanvasDoc` for a panel (preferring pending optimistic/fixture
/// `local_doc` so rapid consecutive block edits compose on top of each other).
pub(super) fn current_canvas_doc(key: &str, fallback: &CanvasDoc, cx: &App) -> CanvasDoc {
    ui_state(key, cx)
        .local_doc
        .unwrap_or_else(|| fallback.clone())
}

fn inserted_slice<'a>(prev: &str, curr: &'a str) -> Option<&'a str> {
    if curr.len() <= prev.len() {
        return None;
    }
    let prev_bytes = prev.as_bytes();
    let curr_bytes = curr.as_bytes();
    let min_len = prev_bytes.len().min(curr_bytes.len());
    let mut prefix = 0;
    while prefix < min_len && prev_bytes[prefix] == curr_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!curr.is_char_boundary(prefix) || !prev.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let mut suffix = 0;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix
        && prev_bytes[prev_bytes.len() - 1 - suffix] == curr_bytes[curr_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!curr.is_char_boundary(curr.len() - suffix)
            || !prev.is_char_boundary(prev.len() - suffix))
    {
        suffix -= 1;
    }
    let end = curr.len().saturating_sub(suffix);
    (prefix < end).then(|| &curr[prefix..end])
}

fn has_non_whitespace_diff(base: &str, curr: &str) -> bool {
    let base_bytes = base.as_bytes();
    let curr_bytes = curr.as_bytes();
    let min_len = base_bytes.len().min(curr_bytes.len());
    let mut prefix = 0;
    while prefix < min_len && base_bytes[prefix] == curr_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!curr.is_char_boundary(prefix) || !base.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    let mut suffix = 0;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix
        && base_bytes[base_bytes.len() - 1 - suffix] == curr_bytes[curr_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!curr.is_char_boundary(curr.len() - suffix)
            || !base.is_char_boundary(base.len() - suffix))
    {
        suffix -= 1;
    }
    let curr_mid = &curr[prefix..curr.len().saturating_sub(suffix)];
    let base_mid = &base[prefix..base.len().saturating_sub(suffix)];
    curr_mid.chars().any(|c| !c.is_whitespace()) || base_mid.chars().any(|c| !c.is_whitespace())
}

/// Record debounced, word-boundary, newline, or large-deletion typing checkpoints into
/// `panel.undo_stack` and clear `panel.redo_stack` on genuine user edits.
pub(super) fn record_typing_checkpoint(
    panel: &mut CanvasUiState,
    current_text: &str,
    now: Instant,
) {
    if panel.undo_stack.last().map(String::as_str) == Some(current_text) {
        panel.last_editor_text = Some(current_text.to_owned());
        return;
    }

    panel.redo_stack.clear();
    panel.confirm_discard = false;

    let prev_owned = panel
        .last_editor_text
        .clone()
        .or_else(|| panel.undo_stack.last().cloned())
        .unwrap_or_default();
    let prev = prev_owned.as_str();

    if panel
        .last_edit_at
        .is_some_and(|last| now.saturating_duration_since(last) >= TYPING_UNDO_DEBOUNCE)
        && prev != current_text
    {
        push_undo_snapshot(&mut panel.undo_stack, prev.to_owned());
    }

    let undo_top = panel.undo_stack.last().map(String::as_str).unwrap_or("");
    if let Some(inserted) = inserted_slice(prev, current_text) {
        let hit_newline = inserted.contains('\n');
        let finishes_word =
            inserted.ends_with([' ', '\t']) && has_non_whitespace_diff(undo_top, current_text);
        let starts_new_word = !finishes_word
            && inserted.starts_with([' ', '\t'])
            && has_non_whitespace_diff(undo_top, prev);
        if starts_new_word {
            push_undo_snapshot(&mut panel.undo_stack, prev.to_owned());
        }
        if hit_newline || finishes_word {
            push_undo_snapshot(&mut panel.undo_stack, current_text.to_owned());
        }
    } else if prev.len().saturating_sub(current_text.len()) >= 16
        || (prev.contains('\n') && prev.lines().count() != current_text.lines().count())
    {
        if prev != undo_top {
            push_undo_snapshot(&mut panel.undo_stack, prev.to_owned());
        }
        push_undo_snapshot(&mut panel.undo_stack, current_text.to_owned());
    }

    panel.last_editor_text = Some(current_text.to_owned());
    panel.last_edit_at = Some(now);
}

/// Sync editor state after a `TextareaState` text change: clear dismissed `/` positions once
/// the slash query moves or disappears, record typing undo checkpoints & invalidate redo history
/// on genuine user edits, and refresh windows so the slash palette and undo/redo controls update
/// immediately.
pub(super) fn sync_editor_change(
    key: &str,
    current_text: &str,
    slash_start: Option<usize>,
    cx: &mut App,
) {
    if let Some(store) = cx.try_global::<CanvasUiStore>() {
        let mut panels = store.panels.borrow_mut();
        if let Some(panel) = panels.get_mut(key) {
            if panel.slash_dismissed_at.is_some() && panel.slash_dismissed_at != slash_start {
                panel.slash_dismissed_at = None;
            }
            record_typing_checkpoint(panel, current_text, Instant::now());
        }
    }
    cx.refresh_windows();
}

/// Cycle the active canvas's keyboard focus region (`F6` / `Shift+F6`, `F-COLLAB-194`).
pub fn cycle_canvas_focus_region(
    key: &str,
    forward: bool,
    has_outline: bool,
    window: &mut Window,
    cx: &mut App,
) -> CanvasFocusRegion {
    let fh = ensure_focus_handle(key, cx);
    let mut next = CanvasFocusRegion::Header;
    mutate_ui(
        key,
        |s| {
            next = cycle_region(
                s.keyboard.region,
                forward,
                has_outline && !s.reader_mode,
                s.comments_open,
            );
            s.keyboard.region = next;
            if next == CanvasFocusRegion::Document && s.keyboard.focused_block.is_none() {
                s.keyboard.focused_block = Some(0);
            }
        },
        window,
        cx,
    );
    fh.focus(window, cx);
    next
}

/// Build the most targeted [`CanvasEditOp`] for replacing a single block.
pub(super) fn section_replace_op(
    section_id: Option<String>,
    block_markdown: String,
    full_markdown: String,
) -> CanvasEditOp {
    if let Some(sid) = section_id {
        CanvasEditOp::Replace {
            section_id: Some(sid),
            markdown: block_markdown,
        }
    } else {
        CanvasEditOp::Replace {
            section_id: None,
            markdown: full_markdown,
        }
    }
}

/// Build the most targeted [`CanvasEditOp`] for inserting markdown right after a block.
pub(super) fn section_insert_after_op(
    section_id: Option<String>,
    inserted_markdown: String,
    full_markdown: String,
) -> CanvasEditOp {
    if let Some(sid) = section_id {
        CanvasEditOp::InsertAfter {
            section_id: sid,
            markdown: inserted_markdown,
        }
    } else {
        CanvasEditOp::Replace {
            section_id: None,
            markdown: full_markdown,
        }
    }
}

/// Build the most targeted [`CanvasEditOp`] for deleting a block.
pub(super) fn section_delete_op(section_id: Option<String>, full_markdown: String) -> CanvasEditOp {
    if let Some(sid) = section_id {
        CanvasEditOp::Delete { section_id: sid }
    } else {
        CanvasEditOp::Replace {
            section_id: None,
            markdown: full_markdown,
        }
    }
}

pub(super) fn record_optimistic_doc(
    state: &mut CanvasUiState,
    updated: CanvasDoc,
    live_base_md: Option<String>,
) {
    if let Some(base_md) = live_base_md {
        if state.optimistic_base_md.as_deref() == Some(base_md.as_str()) {
            if let Some(prev_local) = state.local_doc.as_ref() {
                let prev_md = prev_local.to_markdown();
                if !state.optimistic_intermediates.iter().any(|m| m == &prev_md) {
                    state.optimistic_intermediates.push(prev_md);
                }
            }
        } else {
            state.optimistic_base_md = Some(base_md);
            state.optimistic_intermediates.clear();
        }
    } else {
        state.optimistic_base_md = None;
        state.optimistic_intermediates.clear();
    }
    state.local_doc = Some(updated);
}

pub(super) fn commit_block_edit(
    key: &str,
    updated: CanvasDoc,
    op: CanvasEditOp,
    live_base_md: Option<String>,
    on_edit: Option<&CanvasEditFn>,
    window: &mut Window,
    cx: &mut App,
) {
    mutate_ui(
        key,
        |s| record_optimistic_doc(s, updated, live_base_md),
        window,
        cx,
    );
    if let Some(cb) = on_edit {
        cb(op, window, cx);
    }
}

#[cfg(test)]
mod state_reconciliation_tests {
    use gpui_kit::gpui;

    use super::*;

    #[test]
    fn reconcile_live_panel_detects_remote_conflict_and_clears_optimistic_doc() {
        // 1. Concurrent remote change while editing sets remote_changed_while_editing.
        let mut panel = CanvasUiState {
            editing: true,
            base_revision_md: Some("# Spec\n\nOriginal".into()),
            ..Default::default()
        };
        reconcile_live_panel_state(&mut panel, "# Spec\n\nOriginal");
        assert!(!panel.remote_changed_while_editing);

        reconcile_live_panel_state(&mut panel, "# Spec\n\nTeammate edit");
        assert!(panel.remote_changed_while_editing);

        // 2. Optimistic local_doc persists while server is still on optimistic_base_md,
        //    and clears once server matches local_doc or advances to another revision.
        let opt_doc = CanvasDoc::from_markdown("T".into(), "Live".into(), "- [x] A\n- [ ] B");
        let mut opt_panel = CanvasUiState {
            local_doc: Some(opt_doc.clone()),
            optimistic_base_md: Some("- [ ] A\n- [ ] B".into()),
            ..Default::default()
        };
        // Server still on base revision -> keep optimistic local_doc.
        reconcile_live_panel_state(&mut opt_panel, "- [ ] A\n- [ ] B");
        assert!(opt_panel.local_doc.is_some());

        // Server matches optimistic doc -> clear local_doc & optimistic_base_md.
        reconcile_live_panel_state(&mut opt_panel, &opt_doc.to_markdown());
        assert!(opt_panel.local_doc.is_none());
        assert!(opt_panel.optimistic_base_md.is_none());

        // Server advances to a different revision -> clear stale optimistic doc.
        let mut stale_panel = CanvasUiState {
            local_doc: Some(opt_doc.clone()),
            optimistic_base_md: Some("- [ ] A\n- [ ] B".into()),
            ..Default::default()
        };
        reconcile_live_panel_state(&mut stale_panel, "- [ ] A\n- [x] Teammate");
        assert!(stale_panel.local_doc.is_none());
        assert!(stale_panel.optimistic_base_md.is_none());

        // 3. Entering edit mode while own optimistic edit is still in-flight does NOT trigger
        //    a false conflict when that exact optimistic edit lands on the server.
        let mut inflight = CanvasUiState {
            editing: true,
            base_revision_md: Some("- [ ] A\n- [ ] B".into()),
            editor_initial_md: Some(opt_doc.to_markdown()),
            local_doc: Some(opt_doc.clone()),
            optimistic_base_md: Some("- [ ] A\n- [ ] B".into()),
            ..Default::default()
        };
        reconcile_live_panel_state(&mut inflight, &opt_doc.to_markdown());
        assert!(!inflight.remote_changed_while_editing);
        assert_eq!(
            inflight.base_revision_md.as_deref(),
            Some(opt_doc.to_markdown().as_str())
        );
    }

    #[test]
    fn reconcile_live_panel_keeps_rapid_ab_optimistic_chain_until_final_echo() {
        let base_md = "- [ ] A\n- [ ] B";
        let doc_a = CanvasDoc::from_markdown("T".into(), "Live".into(), "- [x] A\n- [ ] B");
        let doc_b = CanvasDoc::from_markdown("T".into(), "Live".into(), "- [x] A\n- [x] B");
        let md_a = doc_a.to_markdown();
        let md_b = doc_b.to_markdown();

        let mut panel = CanvasUiState::default();
        record_optimistic_doc(&mut panel, doc_a, Some(base_md.into()));
        record_optimistic_doc(&mut panel, doc_b, Some(base_md.into()));
        assert_eq!(panel.optimistic_intermediates, vec![md_a.clone()]);

        // Enter Edit mode on top of the in-flight A->B optimistic chain.
        panel.editing = true;
        panel.base_revision_md = Some(base_md.into());
        panel.editor_initial_md = Some(md_b.clone());

        // Earlier server echo for A must NOT clear local_doc (B) or raise a false conflict.
        reconcile_live_panel_state(&mut panel, &md_a);
        assert_eq!(
            panel.local_doc.as_ref().map(CanvasDoc::to_markdown),
            Some(md_b.clone())
        );
        assert_eq!(panel.optimistic_base_md.as_deref(), Some(md_a.as_str()));
        assert!(panel.optimistic_intermediates.is_empty());
        assert!(!panel.remote_changed_while_editing);
        assert_eq!(panel.base_revision_md.as_deref(), Some(md_a.as_str()));

        // Re-reconciling while server is still on A keeps B intact.
        reconcile_live_panel_state(&mut panel, &md_a);
        assert_eq!(
            panel.local_doc.as_ref().map(CanvasDoc::to_markdown),
            Some(md_b.clone())
        );

        // Final server echo for B clears optimistic state cleanly without conflict.
        reconcile_live_panel_state(&mut panel, &md_b);
        assert!(panel.local_doc.is_none());
        assert!(panel.optimistic_base_md.is_none());
        assert!(panel.optimistic_intermediates.is_empty());
        assert!(!panel.remote_changed_while_editing);
        assert_eq!(panel.base_revision_md.as_deref(), Some(md_b.as_str()));
    }

    #[gpui::test]
    fn preview_block_edit_triggers_conflict_on_preserved_draft_and_rollback_preserves_fixture(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, IntoElement, Render, Styled as _};

        cx.update(|cx| {
            cx.set_global(crate::zoom::Zoom::default());
            gpui_kit::init(cx);
            crate::theme::init(cx);
            clear_ui_store(cx);
        });

        struct EmptyView;
        impl Render for EmptyView {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                gpui::div().size_full()
            }
        }

        let (_view, vcx) = cx.add_window_view(|_, _| EmptyView);

        let base_md = "- [ ] A\n- [ ] B";
        let toggled_doc = CanvasDoc::from_markdown("T".into(), "Live".into(), "- [x] A\n- [ ] B");
        let toggled_md = toggled_doc.to_markdown();

        vcx.update(|window, cx| {
            clear_ui_store(cx);

            // 1. Entering Edit while an optimistic edit is in flight is NOT dirty before typing.
            let inflight_editor =
                cx.new(|cx| TextareaState::new(window, cx).default_value(toggled_md.clone()));
            let inflight_state = CanvasUiState {
                editing: true,
                editor: Some(inflight_editor),
                base_revision_md: Some(base_md.into()),
                editor_initial_md: Some(toggled_md.clone()),
                local_doc: Some(toggled_doc.clone()),
                optimistic_base_md: Some(base_md.into()),
                ..Default::default()
            };
            assert!(
                !editor_is_dirty(&inflight_state, cx),
                "entering Edit on an in-flight optimistic doc must not falsely report dirty"
            );

            // 2. Preserved dirty draft in Preview mode + Preview-mode block edit landing on
            //    server MUST trigger remote_changed_while_editing so Save won't clobber it.
            let draft_editor = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .default_value("- [ ] A\n- [ ] Older draft".to_owned())
            });
            let mut preserved = CanvasUiState {
                editing: false,
                editor: Some(draft_editor),
                base_revision_md: Some(base_md.into()),
                editor_initial_md: Some(base_md.into()),
                ..Default::default()
            };
            assert!(editor_is_dirty(&preserved, cx));
            record_optimistic_doc(&mut preserved, toggled_doc.clone(), Some(base_md.into()));
            reconcile_live_panel_state(&mut preserved, &toggled_md);
            assert!(
                preserved.remote_changed_while_editing,
                "Preview-mode block edit landing behind an older preserved draft must flag conflict"
            );
            assert!(preserved.local_doc.is_none());

            // 3. rollback_live_optimistic_edits clears live panels but leaves fixture untouched.
            mutate_ui(
                "fixture",
                |s| record_optimistic_doc(s, toggled_doc.clone(), None),
                window,
                cx,
            );
            mutate_ui(
                "F0LIVE",
                |s| {
                    record_optimistic_doc(s, toggled_doc.clone(), Some(base_md.into()));
                    record_optimistic_doc(
                        s,
                        CanvasDoc::from_markdown("T".into(), "Live".into(), "- [x] A\n- [x] B"),
                        Some(base_md.into()),
                    );
                },
                window,
                cx,
            );
            rollback_live_optimistic_edits(cx);
            assert!(ui_state("fixture", cx).local_doc.is_some());
            let live_after = ui_state("F0LIVE", cx);
            assert!(live_after.local_doc.is_none());
            assert!(live_after.optimistic_base_md.is_none());
            assert!(live_after.optimistic_intermediates.is_empty());
            clear_ui_store(cx);
        });
    }

    #[test]
    fn record_typing_checkpoint_tracks_word_boundaries_newlines_debounce_and_depth_cap() {
        let t0 = Instant::now();
        let mut panel = CanvasUiState {
            undo_stack: vec!["Init".into()],
            redo_stack: vec!["Stale redo".into()],
            last_editor_text: Some("Init".into()),
            ..Default::default()
        };

        // Typing within a single word does not over-checkpoint, but clears redo_stack.
        record_typing_checkpoint(&mut panel, "Init a", t0);
        record_typing_checkpoint(&mut panel, "Init al", t0 + Duration::from_millis(20));
        record_typing_checkpoint(&mut panel, "Init alpha", t0 + Duration::from_millis(40));
        assert!(panel.redo_stack.is_empty());
        assert_eq!(panel.undo_stack, vec!["Init"]);

        // Completing the word with a space records a word-boundary checkpoint.
        record_typing_checkpoint(&mut panel, "Init alpha ", t0 + Duration::from_millis(60));
        assert_eq!(panel.undo_stack, vec!["Init", "Init alpha "]);

        // Typing a second word then a newline records a newline checkpoint.
        record_typing_checkpoint(
            &mut panel,
            "Init alpha beta",
            t0 + Duration::from_millis(80),
        );
        record_typing_checkpoint(
            &mut panel,
            "Init alpha beta\n",
            t0 + Duration::from_millis(100),
        );
        assert_eq!(
            panel.undo_stack,
            vec!["Init", "Init alpha ", "Init alpha beta\n"]
        );

        // Typing a word, pausing past debounce, then continuing checkpoints the pre-pause text.
        record_typing_checkpoint(
            &mut panel,
            "Init alpha beta\ngamma",
            t0 + Duration::from_millis(120),
        );
        record_typing_checkpoint(
            &mut panel,
            "Init alpha beta\ngammad",
            t0 + Duration::from_millis(120) + TYPING_UNDO_DEBOUNCE,
        );
        assert_eq!(
            panel.undo_stack,
            vec![
                "Init",
                "Init alpha ",
                "Init alpha beta\n",
                "Init alpha beta\ngamma",
            ]
        );

        // Depth cap never exceeds MAX_CANVAS_UNDO_DEPTH.
        for i in 0..(MAX_CANVAS_UNDO_DEPTH + 25) {
            push_undo_snapshot(&mut panel.undo_stack, format!("snap-{i}"));
        }
        assert_eq!(panel.undo_stack.len(), MAX_CANVAS_UNDO_DEPTH);
    }

    #[test]
    fn diff_and_sync_canvas_list_uses_surgical_splices_and_preserves_scroll() {
        let blk = |fp: u64| CanvasListEntry {
            kind: CanvasListItemKind::Block,
            fingerprint: fp,
        };
        let hdr = CanvasListEntry {
            kind: CanvasListItemKind::Header,
            fingerprint: 1,
        };
        let banner = CanvasListEntry {
            kind: CanvasListItemKind::UpdatedBanner,
            fingerprint: 2,
        };

        let base = vec![hdr, blk(10), blk(20), blk(30), blk(40)];

        // Unchanged entries emit zero splices.
        assert!(diff_canvas_list_splices(&base, &base).is_empty());

        // Single in-place block edit emits only `ix..ix+1 -> 1`.
        let mut edited = base.clone();
        edited[3] = blk(31);
        assert_eq!(diff_canvas_list_splices(&base, &edited), vec![(3..4, 1)]);

        // Two non-adjacent focus changes emit two surgical 1-item splices.
        let mut focused = base.clone();
        focused[1] = blk(11);
        focused[4] = blk(41);
        assert_eq!(
            diff_canvas_list_splices(&base, &focused),
            vec![(1..2, 1), (4..5, 1)]
        );

        // Single-block insert & banner insert emit 0-width splices.
        let inserted = vec![hdr, banner, blk(10), blk(20), blk(30), blk(40)];
        assert_eq!(diff_canvas_list_splices(&base, &inserted), vec![(1..1, 1)]);

        // Single-block delete emits a 1-to-0 splice.
        let deleted = vec![hdr, blk(10), blk(30), blk(40)];
        assert_eq!(diff_canvas_list_splices(&base, &deleted), vec![(2..3, 0)]);

        // Syncing an edit while scrolled down preserves the scroll anchor instead of resetting.
        let mut panel = CanvasUiState::default();
        sync_canvas_list_state(&mut panel, &base, false, "");
        assert_eq!(panel.main_scroll.item_count(), base.len());

        panel.main_scroll.scroll_to(ListOffset {
            item_ix: 2,
            offset_in_item: px(0.),
        });
        assert_eq!(panel.main_scroll.logical_scroll_top().item_ix, 2);

        // Editing block at index 3 leaves scroll anchor at index 2 untouched.
        sync_canvas_list_state(&mut panel, &edited, false, "");
        assert_eq!(panel.main_scroll.item_count(), edited.len());
        assert_eq!(panel.main_scroll.logical_scroll_top().item_ix, 2);

        // Inserting a banner above index 2 shifts scroll anchor to index 3 cleanly.
        let mut inserted_after_edit = edited.clone();
        inserted_after_edit.insert(1, banner);
        sync_canvas_list_state(&mut panel, &inserted_after_edit, false, "");
        assert_eq!(panel.main_scroll.item_count(), inserted_after_edit.len());
        assert_eq!(panel.main_scroll.logical_scroll_top().item_ix, 3);

        // Changing the search filter resets scroll back to top.
        let filtered = vec![hdr, blk(31)];
        sync_canvas_list_state(&mut panel, &filtered, false, "31");
        assert_eq!(panel.main_scroll.item_count(), filtered.len());
        assert_eq!(panel.main_scroll.logical_scroll_top().item_ix, 0);
    }

    #[test]
    fn sync_canvas_list_in_place_edit_preserves_offset_in_item() {
        let blk = |fp: u64| CanvasListEntry {
            kind: CanvasListItemKind::Block,
            fingerprint: fp,
        };
        let hdr = CanvasListEntry {
            kind: CanvasListItemKind::Header,
            fingerprint: 1,
        };
        let base = vec![hdr, blk(10), blk(20), blk(30)];

        let mut panel = CanvasUiState::default();
        sync_canvas_list_state(&mut panel, &base, false, "");

        // Scroll partway into item 2 (simulating a tall checklist/editor block).
        panel.main_scroll.scroll_to(ListOffset {
            item_ix: 2,
            offset_in_item: px(120.),
        });
        assert_eq!(
            panel.main_scroll.logical_scroll_top(),
            ListOffset {
                item_ix: 2,
                offset_in_item: px(120.),
            }
        );

        // Editing item 2 in place must call `remeasure_items` (not `splice`), keeping
        // `offset_in_item` intact instead of snapping back to `px(0.)`.
        let mut edited = base.clone();
        edited[2] = blk(21);
        sync_canvas_list_state(&mut panel, &edited, false, "");
        assert_eq!(
            panel.main_scroll.logical_scroll_top(),
            ListOffset {
                item_ix: 2,
                offset_in_item: px(120.),
            }
        );
    }

    #[test]
    fn reveal_canvas_list_item_falls_back_to_scroll_to_for_unmeasured_items() {
        let entries: Vec<CanvasListEntry> = (0..200_u64)
            .map(|fp| CanvasListEntry {
                kind: CanvasListItemKind::Block,
                fingerprint: fp,
            })
            .collect();

        let mut panel = CanvasUiState::default();
        sync_canvas_list_state(&mut panel, &entries, false, "");
        assert!(panel.main_scroll.bounds_for_item(180).is_none());

        // Pending reveal for an unmeasured off-screen item jumps directly to item 180.
        panel.pending_scroll = Some(CanvasPendingScroll::Reveal(180));
        sync_canvas_list_state(&mut panel, &entries, false, "");
        assert_eq!(
            panel.main_scroll.logical_scroll_top(),
            ListOffset {
                item_ix: 180,
                offset_in_item: px(0.),
            }
        );

        // Out-of-bounds reveal is a safe no-op.
        reveal_canvas_list_item(&panel.main_scroll, 999);
        assert_eq!(panel.main_scroll.logical_scroll_top().item_ix, 180);

        // Revealing an item above the current scroll top scrolls back up via scroll_to_reveal_item.
        reveal_canvas_list_item(&panel.main_scroll, 40);
        assert_eq!(panel.main_scroll.logical_scroll_top().item_ix, 40);
    }
}
